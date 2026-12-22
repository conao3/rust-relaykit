use crate::{
    backend::BackendClient,
    protocol::RelayReply,
    telegram::{TelegramClient, TelegramError, TelegramResult, TelegramUpdate},
};
use anyhow::{Context, Result};
use serde_json::Value;
use std::{
    collections::{HashSet, VecDeque},
    future::Future,
    pin::Pin,
};
use tokio::time::{Duration, Instant, sleep};
use tracing::{debug, error, info, warn};

const INITIAL_POLL_BACKOFF: Duration = Duration::from_secs(2);
const MAX_POLL_BACKOFF: Duration = Duration::from_secs(30);
const MAX_POLL_RETRY_AFTER_SECONDS: u64 = 300;
const MAX_REPLY_RETRIES: usize = 2;
const MAX_REPLY_RETRY_AFTER_SECONDS: u64 = 30;
const DEFAULT_REPLY_RETRY_DELAY: Duration = Duration::from_secs(2);
const MAX_WARNED_DISALLOWED_CHATS: usize = 1024;

#[derive(Default)]
struct DisallowedChatTracker {
    seen: HashSet<String>,
    order: VecDeque<String>,
}

impl DisallowedChatTracker {
    fn is_first_seen(&mut self, chat_id: &str) -> bool {
        if self.seen.contains(chat_id) {
            return false;
        }
        if self.order.len() >= MAX_WARNED_DISALLOWED_CHATS
            && let Some(evicted) = self.order.pop_front()
        {
            self.seen.remove(&evicted);
        }
        let owned = chat_id.to_owned();
        self.seen.insert(owned.clone());
        self.order.push_back(owned);
        true
    }
}

pub async fn run(telegram: TelegramClient, backend: BackendClient) -> Result<()> {
    #[cfg(unix)]
    {
        let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
            .context("failed to listen for SIGINT")?;
        run_until(telegram, backend, async move {
            let _ = sigint.recv().await;
            info!("shutdown signal received");
        })
        .await
    }
    #[cfg(not(unix))]
    {
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let watcher = tokio::spawn(async move {
            let result = tokio::signal::ctrl_c()
                .await
                .context("failed to listen for SIGINT");
            if result.is_ok() {
                info!("shutdown signal received");
            }
            let _ = tx.send(result);
        });
        let mut signal_error = None;
        let run_result = run_until(telegram, backend, async {
            if let Ok(Err(err)) = (&mut rx).await {
                signal_error = Some(err);
            }
        })
        .await;
        watcher.abort();
        if let Some(err) = signal_error {
            return Err(err);
        }
        run_result
    }
}

pub async fn run_until<F>(
    telegram: TelegramClient,
    backend: BackendClient,
    shutdown: F,
) -> Result<()>
where
    F: Future<Output = ()>,
{
    tokio::pin!(shutdown);
    run_gateway(&telegram, &backend, shutdown.as_mut()).await
}

async fn poll_shutdown_now<F: Future<Output = ()>>(
    shutdown: &mut Pin<&mut F>,
    shutting_down: &mut bool,
) {
    if !*shutting_down {
        tokio::select! {
            biased;
            () = shutdown.as_mut() => {
                *shutting_down = true;
            }
            () = std::future::ready(()) => {}
        }
    }
}

async fn sleep_or_shutdown<F: Future<Output = ()>>(
    duration: Duration,
    shutdown: &mut Pin<&mut F>,
    shutting_down: &mut bool,
) -> bool {
    if *shutting_down {
        return true;
    }
    tokio::select! {
        biased;
        () = shutdown.as_mut() => {
            *shutting_down = true;
            true
        }
        () = sleep(duration) => false,
    }
}

pub(crate) fn next_poll_backoff(current: Duration) -> Duration {
    (current * 2).min(MAX_POLL_BACKOFF)
}

pub(crate) fn poll_rate_limit_delay(backoff: Duration, retry_after: Option<u64>) -> Duration {
    retry_after.map_or(backoff, |seconds| {
        backoff.max(Duration::from_secs(
            seconds.min(MAX_POLL_RETRY_AFTER_SECONDS),
        ))
    })
}

async fn run_gateway<F: Future<Output = ()>>(
    telegram: &TelegramClient,
    backend: &BackendClient,
    mut shutdown: Pin<&mut F>,
) -> Result<()> {
    let mut offset = None;
    let mut backoff = INITIAL_POLL_BACKOFF;
    let mut disallowed_chats = DisallowedChatTracker::default();
    let mut shutting_down = false;

    if telegram.allows_all_chats() {
        warn!("telegram.allowed_chats is empty; accepting updates from all chats");
    }
    info!("relaykit gateway started");

    // Arm the shutdown future immediately before entering the polling loop.
    poll_shutdown_now(&mut shutdown, &mut shutting_down).await;

    while !shutting_down {
        let poll_result = tokio::select! {
            biased;
            () = shutdown.as_mut() => break,
            result = telegram.get_updates(offset) => result,
        };

        match poll_result {
            Ok(updates) => {
                backoff = INITIAL_POLL_BACKOFF;
                debug!(
                    update_count = updates.len(),
                    offset = ?offset,
                    "polled Telegram updates"
                );
                let had_updates = !updates.is_empty();
                process_updates(
                    telegram,
                    backend,
                    updates,
                    &mut offset,
                    &mut disallowed_chats,
                    &mut shutdown,
                    &mut shutting_down,
                )
                .await;
                if shutting_down {
                    break;
                }
                if !had_updates
                    && telegram.poll_timeout_seconds() == 0
                    && sleep_or_shutdown(
                        Duration::from_millis(250),
                        &mut shutdown,
                        &mut shutting_down,
                    )
                    .await
                {
                    break;
                }
            }
            Err(err @ TelegramError::Unauthorized { .. }) => {
                error!(error = %err, "Telegram authentication failed; stopping gateway");
                return Err(err.into());
            }
            Err(err @ TelegramError::Conflict { .. }) => {
                warn!(
                    error = %err,
                    retry_in_seconds = backoff.as_secs(),
                    "Telegram getUpdates conflict; ensure no other consumer uses this bot token"
                );
                if sleep_or_shutdown(backoff, &mut shutdown, &mut shutting_down).await {
                    break;
                }
                backoff = next_poll_backoff(backoff);
            }
            Err(ref err @ TelegramError::RateLimited { retry_after, .. }) => {
                let wait = poll_rate_limit_delay(backoff, retry_after);
                warn!(
                    error = %err,
                    retry_in_seconds = wait.as_secs(),
                    "Telegram poll rate limited"
                );
                if sleep_or_shutdown(wait, &mut shutdown, &mut shutting_down).await {
                    break;
                }
                backoff = next_poll_backoff(backoff);
            }
            Err(err) => {
                error!(
                    error = %err,
                    retry_in_seconds = backoff.as_secs(),
                    "Telegram poll failed"
                );
                if sleep_or_shutdown(backoff, &mut shutdown, &mut shutting_down).await {
                    break;
                }
                backoff = next_poll_backoff(backoff);
            }
        }
    }

    if let Some(next_offset) = offset {
        match telegram.acknowledge_offset(next_offset).await {
            Ok(()) => debug!(offset = next_offset, "acknowledged final Telegram offset"),
            Err(error) => warn!(
                %error,
                offset = next_offset,
                "failed to acknowledge final Telegram offset during shutdown"
            ),
        }
    }

    Ok(())
}

#[cfg(test)]
async fn poll_once(
    telegram: &TelegramClient,
    backend: &BackendClient,
    offset: &mut Option<i64>,
) -> Result<bool> {
    let updates = telegram.get_updates(*offset).await?;
    let had_updates = !updates.is_empty();
    let mut disallowed = DisallowedChatTracker::default();
    let mut shutting_down = false;
    let pending = std::future::pending::<()>();
    tokio::pin!(pending);
    process_updates(
        telegram,
        backend,
        updates,
        offset,
        &mut disallowed,
        &mut pending,
        &mut shutting_down,
    )
    .await;
    Ok(had_updates)
}

pub(crate) fn claim_next_offset(offset: &mut Option<i64>, update_id: i64) -> Option<i64> {
    if offset.is_some_and(|minimum| update_id < minimum) {
        return None;
    }
    let Some(next_offset) = update_id.checked_add(1) else {
        warn!("ignoring Telegram update with an unsupported ID");
        return None;
    };
    *offset = Some(next_offset);
    Some(next_offset)
}

async fn process_updates<F: Future<Output = ()>>(
    telegram: &TelegramClient,
    backend: &BackendClient,
    mut updates: Vec<TelegramUpdate>,
    offset: &mut Option<i64>,
    disallowed_chats: &mut DisallowedChatTracker,
    shutdown: &mut Pin<&mut F>,
    shutting_down: &mut bool,
) {
    updates.sort_unstable_by_key(|update| update.update_id);

    for update in updates {
        poll_shutdown_now(shutdown, shutting_down).await;
        if *shutting_down {
            break;
        }

        // A failed dispatch or send may already have produced side effects. Move
        // on rather than replaying that update or blocking the rest of the batch.
        if offset.is_some_and(|minimum| update.update_id < minimum) {
            continue;
        }
        if claim_next_offset(offset, update.update_id).is_none() {
            continue;
        }
        let Some(event) = update.into_relay_event() else {
            continue;
        };

        if !telegram.is_allowed_chat(&event.chat.id) {
            if disallowed_chats.is_first_seen(&event.chat.id) {
                warn!(chat_id = %event.chat.id, "dropping event from disallowed chat");
            } else {
                debug!(chat_id = %event.chat.id, "dropping event from disallowed chat");
            }
            continue;
        }

        info!(
            event_id = %event.id,
            chat_id = %event.chat.id,
            "received relay event"
        );
        let event_started = Instant::now();
        let replies = match backend.dispatch(&event).await {
            Ok(replies) => {
                debug!(
                    event_id = %event.id,
                    reply_count = replies.messages.len(),
                    elapsed_ms = event_started.elapsed().as_millis() as u64,
                    "backend dispatch completed"
                );
                replies
            }
            Err(error) => {
                error!(event_id = %event.id, %error, "backend dispatch failed");
                continue;
            }
        };

        let mut delivered_replies = 0usize;
        let mut delivery_failed = false;
        for reply in replies.messages {
            match send_reply(
                telegram,
                &event.chat.id,
                event.chat.thread_id.as_deref(),
                &reply,
            )
            .await
            {
                Ok(()) => delivered_replies += 1,
                Err(error) => {
                    error!(
                        event_id = %event.id,
                        %error,
                        "Telegram reply delivery failed; skipping remaining replies for this event"
                    );
                    delivery_failed = true;
                    break;
                }
            }
        }
        if !delivery_failed {
            info!(
                event_id = %event.id,
                chat_id = %event.chat.id,
                delivered_replies,
                elapsed_ms = event_started.elapsed().as_millis() as u64,
                "completed relay event"
            );
        }
    }
}

pub(crate) fn reply_destination<'a>(
    default_chat_id: &'a str,
    default_thread_id: Option<&'a str>,
    reply: &'a RelayReply,
) -> (&'a str, Option<&'a str>) {
    let chat_id = reply.chat_id.as_deref().unwrap_or(default_chat_id);
    let thread_id = reply
        .thread_id
        .as_deref()
        .or(if chat_id == default_chat_id {
            default_thread_id
        } else {
            None
        });
    (chat_id, thread_id)
}

async fn send_reply_with<S, Fut>(mut send_once: S) -> Result<()>
where
    S: FnMut() -> Fut,
    Fut: Future<Output = TelegramResult<Value>>,
{
    for attempt in 0..=MAX_REPLY_RETRIES {
        match send_once().await {
            Ok(_) => return Ok(()),
            Err(err @ TelegramError::RateLimited { retry_after, .. })
                if attempt < MAX_REPLY_RETRIES =>
            {
                if retry_after.is_some_and(|seconds| seconds > MAX_REPLY_RETRY_AFTER_SECONDS) {
                    return Err(err.into());
                }
                let wait = retry_after.map_or(DEFAULT_REPLY_RETRY_DELAY, |seconds| {
                    Duration::from_secs(seconds.max(1))
                });
                warn!(
                    attempt = attempt + 1,
                    retry_in_seconds = wait.as_secs(),
                    "Telegram sendMessage rate limited; retrying"
                );
                sleep(wait).await;
            }
            Err(error) => return Err(error.into()),
        }
    }
    unreachable!("reply loop returns within MAX_REPLY_RETRIES")
}

async fn send_reply(
    telegram: &TelegramClient,
    default_chat_id: &str,
    default_thread_id: Option<&str>,
    reply: &RelayReply,
) -> Result<()> {
    let (chat_id, thread_id) = reply_destination(default_chat_id, default_thread_id, reply);
    send_reply_with(|| {
        telegram.send_message(
            chat_id,
            thread_id,
            &reply.text,
            reply.reply_to_message_id.as_deref(),
        )
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::{
        config::BackendConfig,
        test_support::{capture_logs, http_server, response},
    };
    use serde_json::json;

    fn update(id: i64, chat: i64) -> Value {
        json!({
            "update_id": id,
            "message": {
                "message_id": id,
                "message_thread_id": 20,
                "date": 1,
                "chat": {"id": chat, "type": "supergroup"},
                "text": "hello"
            }
        })
    }

    #[tokio::test]
    async fn acknowledges_failed_and_filtered_updates_without_replaying_the_batch() {
        let telegram_updates = json!({"ok": true, "result": [
            update(12, -1), update(11, -1), update(10, -1), update(11, -1), update(13, -2),
            {"update_id": 14}
        ]});
        let (url, server) = http_server(vec![
            response("200 OK", &telegram_updates.to_string()),
            response("200 OK", r#"{"ok":true,"result":{"message_id":20}}"#),
            response("400 Bad Request", r#"{"ok":false,"error_code":400}"#),
            response("200 OK", r#"{"ok":true,"result":[]}"#),
        ]);
        let telegram = TelegramClient::local_fixture(&url, vec!["-1".into()]);
        let backend = BackendClient::new(BackendConfig {
            url: None,
            command: Some(vec![
                "sh".into(),
                "-c".into(),
                r#"IFS= read -r event; case "$event" in
                    *telegram:10*) printf '{"messages":[{"text":"first"}]}' ;;
                    *telegram:11*) exit 3 ;;
                    *telegram:12*) printf '{"messages":[{"text":"rejected"},{"text":"not attempted"}]}' ;;
                    *) exit 4 ;;
                esac"#
                    .into(),
            ]),
        })
        .unwrap();

        let mut offset = None;
        assert!(poll_once(&telegram, &backend, &mut offset).await.unwrap());
        assert_eq!(offset, Some(15));
        assert!(!poll_once(&telegram, &backend, &mut offset).await.unwrap());
        let requests = server.join().unwrap();
        assert_eq!(requests[0].0, "/getUpdates");
        assert_eq!(
            requests[1],
            (
                "/sendMessage".into(),
                json!({
                    "chat_id": "-1", "text": "first", "message_thread_id": 20
                })
            )
        );
        assert_eq!(requests[2].0, "/sendMessage");
        assert_eq!(requests[2].1["text"], "rejected");
        assert_eq!(requests[3].0, "/getUpdates");
        assert_eq!(requests[3].1["offset"], 15);
    }

    #[tokio::test]
    async fn finishes_active_event_and_acknowledges_final_offset_on_shutdown() {
        let first_poll = json!({"ok": true, "result": [update(10, -1)]});
        let (tg_url, tg_server) = http_server(vec![
            response("200 OK", &first_poll.to_string()),
            response("200 OK", r#"{"ok":true,"result":{"message_id":99}}"#),
            response("200 OK", r#"{"ok":true,"result":[]}"#),
        ]);
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);

        let (be_url, be_server) = http_server(vec![response(
            "200 OK",
            r#"{"messages":[{"text":"completed before stop"}]}"#,
        )]);
        let telegram = TelegramClient::local_fixture(&tg_url, vec!["-1".into()]);
        let backend = BackendClient::new(BackendConfig {
            url: Some(be_url),
            command: None,
        })
        .unwrap();
        let trigger = tokio::task::spawn_blocking(move || {
            let requests = be_server.join().unwrap();
            let _ = shutdown_tx.send(true);
            requests
        });

        let (res, log_text) = capture_logs(run_until(telegram, backend, async move {
            let _ = shutdown_rx.wait_for(|&flag| flag).await;
        }))
        .await;
        res.unwrap();
        let be_requests = trigger.await.unwrap();

        assert_eq!(be_requests.len(), 1);
        let tg_requests = tg_server.join().unwrap();
        assert_eq!(tg_requests.len(), 3);
        assert_eq!(tg_requests[0].0, "/getUpdates");
        assert!(tg_requests[0].1.get("offset").is_none());
        assert_eq!(tg_requests[1].0, "/sendMessage");
        assert_eq!(tg_requests[1].1["text"], "completed before stop");
        assert_eq!(tg_requests[2].0, "/getUpdates");
        assert_eq!(tg_requests[2].1["offset"], 11);
        assert_eq!(tg_requests[2].1["timeout"], 0);
        assert_eq!(tg_requests[2].1["limit"], 1);

        assert!(log_text.contains("received relay event"), "{log_text}");
        assert!(
            log_text.contains("backend dispatch completed"),
            "{log_text}"
        );
        assert!(log_text.contains("completed relay event"), "{log_text}");
        assert!(
            log_text.contains("acknowledged final Telegram offset"),
            "{log_text}"
        );
        assert!(!log_text.contains("completed before stop"), "{log_text}");
        assert!(!log_text.contains("hello"), "{log_text}");
    }

    #[tokio::test]
    async fn stops_immediately_with_error_on_401_unauthorized() {
        let (url, server) = http_server(vec![response(
            "401 Unauthorized",
            r#"{"ok":false,"error_code":401,"description":"Unauthorized: synthetic-secret"}"#,
        )]);
        let telegram = TelegramClient::local_fixture(&url, Vec::new());
        let backend = BackendClient::new(BackendConfig {
            url: None,
            command: Some(vec!["true".into()]),
        })
        .unwrap();

        let err = run_until(telegram, backend, std::future::pending())
            .await
            .unwrap_err();
        server.join().unwrap();
        assert!(
            err.downcast_ref::<TelegramError>()
                .is_some_and(|te| { matches!(te, TelegramError::Unauthorized { code: 401, .. }) })
        );
        assert!(!format!("{err:#}").contains("synthetic-secret"));
    }

    #[tokio::test(start_paused = true)]
    async fn deterministic_rate_limit_waits_and_retries_send_reply() {
        assert_eq!(
            poll_rate_limit_delay(Duration::from_secs(2), Some(15)),
            Duration::from_secs(15)
        );
        assert_eq!(
            poll_rate_limit_delay(Duration::from_secs(20), Some(5)),
            Duration::from_secs(20)
        );

        let started = Instant::now();
        let mut attempts = 0usize;
        send_reply_with(|| {
            attempts += 1;
            let current = attempts;
            async move {
                match current {
                    1 => Err(TelegramError::RateLimited {
                        method: "sendMessage",
                        status: reqwest::StatusCode::TOO_MANY_REQUESTS,
                        code: 429,
                        retry_after: Some(12),
                    }),
                    2 => Err(TelegramError::RateLimited {
                        method: "sendMessage",
                        status: reqwest::StatusCode::TOO_MANY_REQUESTS,
                        code: 429,
                        retry_after: Some(7),
                    }),
                    _ => Ok(json!({"message_id": 1})),
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(attempts, 3);
        assert_eq!(started.elapsed(), Duration::from_secs(19));

        // Exceeding MAX_REPLY_RETRY_AFTER_SECONDS fails immediately without sleeping.
        let before_abort = Instant::now();
        let err = send_reply_with(|| async {
            Err(TelegramError::RateLimited {
                method: "sendMessage",
                status: reqwest::StatusCode::TOO_MANY_REQUESTS,
                code: 429,
                retry_after: Some(MAX_REPLY_RETRY_AFTER_SECONDS + 1),
            })
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("rate limited"));
        assert_eq!(before_abort.elapsed(), Duration::ZERO);
    }

    #[tokio::test]
    async fn retries_429_send_message_over_http_and_acknowledges_shutdown() {
        let batch = json!({"ok": true, "result": [update(5, -1)]});
        let (tg_url, tg_server) = http_server(vec![
            response("200 OK", &batch.to_string()),
            response(
                "429 Too Many Requests",
                r#"{"ok":false,"error_code":429,"parameters":{"retry_after":1}}"#,
            ),
            response("200 OK", r#"{"ok":true,"result":{"message_id":50}}"#),
            response("200 OK", r#"{"ok":true,"result":[]}"#),
        ]);
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
        let (be_url, be_server) = http_server(vec![response(
            "200 OK",
            r#"{"messages":[{"text":"after retry"}]}"#,
        )]);
        let telegram = TelegramClient::local_fixture(&tg_url, vec!["-1".into()]);
        let backend = BackendClient::new(BackendConfig {
            url: Some(be_url),
            command: None,
        })
        .unwrap();

        let trigger = tokio::task::spawn_blocking(move || {
            let requests = be_server.join().unwrap();
            let _ = shutdown_tx.send(true);
            requests
        });

        run_until(telegram, backend, async move {
            let _ = shutdown_rx.wait_for(|&flag| flag).await;
        })
        .await
        .unwrap();
        trigger.await.unwrap();

        let tg_requests = tg_server.join().unwrap();
        assert_eq!(tg_requests.len(), 4);
        assert_eq!(tg_requests[0].0, "/getUpdates");
        assert_eq!(tg_requests[1].0, "/sendMessage");
        assert_eq!(tg_requests[2].0, "/sendMessage");
        assert_eq!(tg_requests[3].0, "/getUpdates");
        assert_eq!(tg_requests[3].1["offset"], 6);
        assert_eq!(tg_requests[3].1["timeout"], 0);
    }

    #[test]
    fn disallowed_chat_tracker_warns_once_per_chat_and_bounds_capacity() {
        let mut tracker = DisallowedChatTracker::default();
        assert!(tracker.is_first_seen("-100"));
        assert!(!tracker.is_first_seen("-100"));
        for idx in 0..MAX_WARNED_DISALLOWED_CHATS {
            let _ = tracker.is_first_seen(&format!("chat-{idx}"));
        }
        assert_eq!(tracker.seen.len(), MAX_WARNED_DISALLOWED_CHATS);
        assert_eq!(tracker.order.len(), MAX_WARNED_DISALLOWED_CHATS);
    }

    #[test]
    fn inherits_the_thread_only_for_the_source_chat() {
        let mut reply = RelayReply {
            text: "reply".into(),
            chat_id: None,
            thread_id: None,
            reply_to_message_id: None,
        };
        assert_eq!(
            reply_destination("-1", Some("42"), &reply),
            ("-1", Some("42"))
        );
        reply.chat_id = Some("-1".into());
        assert_eq!(
            reply_destination("-1", Some("42"), &reply),
            ("-1", Some("42"))
        );
        reply.chat_id = Some("-2".into());
        assert_eq!(reply_destination("-1", Some("42"), &reply), ("-2", None));
        reply.thread_id = Some("64".into());
        assert_eq!(
            reply_destination("-1", Some("42"), &reply),
            ("-2", Some("64"))
        );
    }

    #[tokio::test]
    async fn ignores_i64_max_update_id_without_overflow_and_processes_valid_neighbors() {
        let telegram_updates = json!({
            "ok": true,
            "result": [
                update(12, -1),
                update(i64::MAX, -1),
                update(10, -1)
            ]
        });
        let (url, server) = http_server(vec![
            response("200 OK", &telegram_updates.to_string()),
            response("200 OK", r#"{"ok":true,"result":{"message_id":101}}"#),
            response("200 OK", r#"{"ok":true,"result":{"message_id":102}}"#),
        ]);
        let telegram = TelegramClient::local_fixture(&url, vec!["-1".into()]);
        let backend = BackendClient::new(BackendConfig {
            url: None,
            command: Some(vec![
                "sh".into(),
                "-c".into(),
                r#"IFS= read -r _; printf '{"messages":[{"text":"ack"}]}'"#.into(),
            ]),
        })
        .unwrap();

        let mut offset = None;
        let (had_updates, logs) = capture_logs(poll_once(&telegram, &backend, &mut offset)).await;
        assert!(had_updates.unwrap());
        assert_eq!(offset, Some(13));
        assert!(logs.contains("unsupported ID"), "{logs}");
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 3);
    }

    #[test]
    fn poll_backoff_doubles_to_cap() {
        let mut backoff = INITIAL_POLL_BACKOFF;
        let mut sequence = Vec::new();
        for _ in 0..6 {
            sequence.push(backoff.as_secs());
            backoff = next_poll_backoff(backoff);
        }
        assert_eq!(sequence, vec![2, 4, 8, 16, 30, 30]);
    }

    mod pbt {
        use super::*;
        use proptest::prelude::*;

        fn boundary_update_id() -> impl Strategy<Value = i64> {
            prop_oneof![
                Just(i64::MIN),
                Just(-1),
                Just(0),
                Just(1),
                Just(i64::MAX - 1),
                Just(i64::MAX),
                any::<i64>(),
            ]
        }

        proptest! {
            #![proptest_config(ProptestConfig {
                cases: 256,
                failure_persistence: None,
                .. ProptestConfig::default()
            })]

            #[test]
            fn reply_destination_preserves_topic_only_when_chat_matches_source(
                default_chat in "-?[0-9]{1,12}",
                default_thread in prop::option::of("[1-9][0-9]{0,9}"),
                override_chat in prop::option::of("-?[0-9]{1,12}"),
                override_thread in prop::option::of("[1-9][0-9]{0,9}"),
            ) {
                let reply = RelayReply {
                    text: "ok".to_owned(),
                    chat_id: override_chat.clone(),
                    thread_id: override_thread.clone(),
                    reply_to_message_id: None,
                };
                let (dest_chat, dest_thread) =
                    reply_destination(&default_chat, default_thread.as_deref(), &reply);

                let expected_chat = override_chat.as_deref().unwrap_or(&default_chat);
                prop_assert_eq!(dest_chat, expected_chat);
                if let Some(explicit_thread) = override_thread.as_deref() {
                    prop_assert_eq!(dest_thread, Some(explicit_thread));
                } else if dest_chat == default_chat {
                    prop_assert_eq!(dest_thread, default_thread.as_deref());
                } else {
                    prop_assert_eq!(dest_thread, None);
                }
            }

            #[test]
            fn claim_next_offset_is_strictly_monotonic_and_overflow_safe(
                batches in prop::collection::vec(
                    prop::collection::vec(boundary_update_id(), 0..16),
                    0..10
                )
            ) {
                let mut offset: Option<i64> = None;
                let mut claimed: Vec<i64> = Vec::new();
                for mut batch in batches {
                    let before = offset;
                    batch.sort_unstable();
                    for id in batch {
                        let prev = offset;
                        if let Some(next) = claim_next_offset(&mut offset, id) {
                            prop_assert_ne!(id, i64::MAX);
                            prop_assert_eq!(next, id + 1);
                            if let Some(prev_val) = prev {
                                prop_assert!(id >= prev_val);
                                prop_assert!(next > prev_val);
                            }
                            claimed.push(id);
                        } else {
                            prop_assert_eq!(offset, prev);
                        }
                    }
                    if let (Some(b), Some(a)) = (before, offset) {
                        prop_assert!(a >= b);
                    }
                }
                prop_assert!(claimed.windows(2).all(|pair| pair[0] < pair[1]));
                if let Some(&last) = claimed.last() {
                    prop_assert_eq!(offset, Some(last + 1));
                } else {
                    prop_assert_eq!(offset, None);
                }
            }
        }
    }
}
