use crate::{
    backend::BackendClient,
    config::TelegramConfig,
    protocol::{RelayEvent, RelayReply},
    state::{OffsetStore, unix_now},
    telegram::{
        MAX_MESSAGE_UTF16_UNITS, OutgoingMessage, TelegramClient, TelegramError, TelegramResult,
        TelegramUpdate, split_message,
    },
};
use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, stream::FuturesUnordered};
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
const EMPTY_SHORT_POLL_DELAY: Duration = Duration::from_millis(250);
const MAX_POLL_RETRY_AFTER_SECONDS: u64 = 300;
const MAX_REPLY_RETRIES: usize = 2;
const MAX_REPLY_RETRY_AFTER_SECONDS: u64 = 30;
const DEFAULT_REPLY_RETRY_DELAY: Duration = Duration::from_secs(2);
const MAX_WARNED_DISALLOWED_CHATS: usize = 1024;
/// Polling pauses while this many received updates wait for a busy chat or a free slot.
const MAX_PENDING_UPDATES: usize = 100;
/// Telegram shows a typing indicator for about five seconds.
const TYPING_INTERVAL: Duration = Duration::from_secs(4);

pub struct Gateway {
    pub telegram: TelegramClient,
    pub backend: BackendClient,
    pub policy: GatewayPolicy,
}

/// Event filtering, reply routing, and startup behavior from the `[telegram]` section.
pub struct GatewayPolicy {
    allowed_reply_chats: Vec<String>,
    forward_non_text: bool,
    ignore_bots: bool,
    typing_indicator: bool,
    split_long_messages: bool,
    drop_pending_updates: bool,
    max_event_age_seconds: Option<i64>,
    state: Option<OffsetStore>,
}

impl GatewayPolicy {
    pub fn from_config(config: &TelegramConfig) -> Result<Self> {
        let max_event_age_seconds = config
            .max_event_age_seconds
            .map(|seconds| {
                ensure!(
                    seconds > 0,
                    "telegram.max_event_age_seconds must be positive"
                );
                i64::try_from(seconds).context("telegram.max_event_age_seconds is too large")
            })
            .transpose()?;
        let state = config
            .state_file
            .as_ref()
            .map(|path| {
                ensure!(
                    path.file_name().is_some(),
                    "telegram.state_file must name a file"
                );
                let token = config.resolve_token()?;
                let bot_id = token
                    .split_once(':')
                    .map(|(id, _)| id)
                    .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()));
                Ok(OffsetStore::new(path.clone(), bot_id.map(str::to_owned)))
            })
            .transpose()?;
        Ok(Self {
            allowed_reply_chats: config.allowed_reply_chats.clone(),
            forward_non_text: config.forward_non_text,
            ignore_bots: config.ignore_bots,
            typing_indicator: config.typing_indicator,
            split_long_messages: config.split_long_messages,
            drop_pending_updates: config.drop_pending_updates,
            max_event_age_seconds,
            state,
        })
    }

    /// Loads the persisted polling offset, if `telegram.state_file` is set.
    pub fn load_offset(&self) -> Result<Option<i64>> {
        self.state.as_ref().map_or(Ok(None), OffsetStore::load)
    }

    fn allows_reply_chat(&self, source_chat_id: &str, chat_id: &str) -> bool {
        chat_id == source_chat_id || self.allowed_reply_chats.iter().any(|id| id == chat_id)
    }

    /// Returns why an event is not forwarded, or `None` to forward it.
    fn rejection(&self, event: &RelayEvent, now: i64) -> Option<&'static str> {
        if !self.forward_non_text && event.message.text.is_none() {
            Some("non-text message")
        } else if self.ignore_bots && event.sender.as_ref().is_some_and(|sender| sender.is_bot) {
            Some("bot sender")
        } else if let (Some(limit), Some(timestamp)) =
            (self.max_event_age_seconds, event.message.timestamp)
            && now.saturating_sub(timestamp) > limit
        {
            Some("older than telegram.max_event_age_seconds")
        } else {
            None
        }
    }
}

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

/// Runs the gateway until a shutdown signal and returns the signal name.
pub async fn run(gateway: Gateway, offset: Option<i64>) -> Result<&'static str> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigint = signal(SignalKind::interrupt()).context("failed to listen for SIGINT")?;
        let mut sigterm =
            signal(SignalKind::terminate()).context("failed to listen for SIGTERM")?;
        let mut stopped_by = "SIGINT";
        run_until(&gateway, offset, async {
            tokio::select! {
                _ = sigint.recv() => {}
                _ = sigterm.recv() => stopped_by = "SIGTERM",
            }
            info!(signal = stopped_by, "shutdown signal received");
        })
        .await?;
        Ok(stopped_by)
    }
    #[cfg(not(unix))]
    {
        let mut signal = Ok(());
        run_until(&gateway, offset, async {
            signal = tokio::signal::ctrl_c().await;
        })
        .await?;
        signal.context("failed to listen for SIGINT")?;
        Ok("SIGINT")
    }
}

async fn is_shutdown<F: Future<Output = ()>>(shutdown: &mut Pin<&mut F>) -> bool {
    tokio::select! {
        biased;
        () = shutdown.as_mut() => true,
        () = std::future::ready(()) => false,
    }
}

fn next_poll_backoff(current: Duration) -> Duration {
    (current * 2).min(MAX_POLL_BACKOFF)
}

fn poll_rate_limit_delay(backoff: Duration, retry_after: Option<u64>) -> Duration {
    retry_after.map_or(backoff, |seconds| {
        backoff.max(Duration::from_secs(
            seconds.min(MAX_POLL_RETRY_AFTER_SECONDS),
        ))
    })
}

/// Events with the same key run in order; different keys can run concurrently.
type OrderingKey = (String, Option<String>);

struct PendingUpdate {
    update_id: i64,
    /// `None` for an update that only advances the offset.
    event: Option<RelayEvent>,
}

/// Received updates that have not started, and the chats that are currently busy.
#[derive(Default)]
struct Schedule {
    /// Next update ID to request; every lower ID has been received.
    cursor: Option<i64>,
    /// Offset below which no update may be delivered again.
    claimed: Option<i64>,
    pending: VecDeque<PendingUpdate>,
    active: HashSet<OrderingKey>,
    disallowed_chats: DisallowedChatTracker,
}

impl Schedule {
    fn new(offset: Option<i64>) -> Self {
        Self {
            cursor: offset,
            claimed: offset,
            ..Self::default()
        }
    }

    fn admit(&mut self, gateway: &Gateway, mut updates: Vec<TelegramUpdate>) {
        updates.sort_unstable_by_key(|update| update.update_id);
        let now = unix_now();
        for update in updates {
            let update_id = update.update_id;
            if claim_next_offset(&mut self.cursor, update_id).is_none() {
                continue;
            }
            let event = update
                .into_relay_event()
                .filter(|event| self.accepts(gateway, event, now));
            self.pending.push_back(PendingUpdate { update_id, event });
        }
    }

    fn accepts(&mut self, gateway: &Gateway, event: &RelayEvent, now: i64) -> bool {
        if !gateway.telegram.is_allowed_chat(&event.chat.id) {
            if self.disallowed_chats.is_first_seen(&event.chat.id) {
                warn!(chat_id = %event.chat.id, "dropping event from disallowed chat");
            } else {
                debug!(chat_id = %event.chat.id, "dropping event from disallowed chat");
            }
            return false;
        }
        if let Some(reason) = gateway.policy.rejection(event, now) {
            debug!(event_id = %event.id, reason, "dropping filtered event");
            return false;
        }
        true
    }

    /// Takes the first event whose chat is idle and marks that chat busy.
    fn next_ready(&mut self) -> Option<(OrderingKey, RelayEvent)> {
        while let Some(update) = self.pending.front()
            && update.event.is_none()
        {
            self.claim_through(update.update_id);
            self.pending.pop_front();
        }
        let mut blocked = HashSet::new();
        let index = self.pending.iter().position(|update| {
            update.event.as_ref().is_some_and(|event| {
                let key = ordering_key(event);
                !self.active.contains(&key) && blocked.insert(key)
            })
        })?;
        let update = self.pending.remove(index)?;
        self.claim_through(update.update_id);
        let event = update.event?;
        let key = ordering_key(&event);
        self.active.insert(key.clone());
        Some((key, event))
    }

    fn claim_through(&mut self, update_id: i64) {
        // `admit` rejects i64::MAX, so the increment cannot overflow.
        self.claimed = self.claimed.max(Some(update_id + 1));
    }

    /// Polling with `cursor` makes Telegram forget every received update.
    fn claim_received(&mut self) {
        self.claimed = self.claimed.max(self.cursor);
    }

    /// Keeps only updates that Telegram will not deliver again.
    fn discard_unclaimed(&mut self) {
        let claimed = self.claimed;
        self.pending
            .retain(|update| Some(update.update_id) < claimed);
    }
}

fn ordering_key(event: &RelayEvent) -> OrderingKey {
    (event.chat.id.clone(), event.chat.thread_id.clone())
}

async fn poll_updates(
    telegram: &TelegramClient,
    offset: Option<i64>,
    latest_only: bool,
    delay: Duration,
) -> TelegramResult<Vec<TelegramUpdate>> {
    if !delay.is_zero() {
        sleep(delay).await;
    }
    if latest_only {
        telegram.latest_update().await
    } else {
        telegram.get_updates(offset).await
    }
}

/// Logs a poll failure and returns the delay before the next poll.
fn poll_failure_delay(error: &TelegramError, backoff: Duration) -> Duration {
    match error {
        TelegramError::Conflict { .. } => {
            warn!(
                %error,
                retry_in_seconds = backoff.as_secs(),
                "Telegram getUpdates conflict; ensure no other consumer uses this bot token"
            );
            backoff
        }
        TelegramError::RateLimited { retry_after, .. } => {
            let wait = poll_rate_limit_delay(backoff, *retry_after);
            warn!(%error, retry_in_seconds = wait.as_secs(), "Telegram poll rate limited");
            wait
        }
        _ => {
            error!(%error, retry_in_seconds = backoff.as_secs(), "Telegram poll failed");
            backoff
        }
    }
}

/// Persists a newly claimed offset. A failed write is logged and retried with the next claim.
async fn persist_offset(gateway: &Gateway, claimed: Option<i64>, saved: &mut Option<i64>) {
    let (Some(store), Some(offset)) = (&gateway.policy.state, claimed) else {
        return;
    };
    if *saved == claimed {
        return;
    }
    let store = store.clone();
    let result = tokio::task::spawn_blocking(move || store.save(offset))
        .await
        .map_err(anyhow::Error::from)
        .and_then(|result| result);
    match result {
        Ok(()) => *saved = claimed,
        Err(error) => error!(error = %format!("{error:#}"), "failed to persist Telegram offset"),
    }
}

/// Runs the gateway until `shutdown` resolves, starting from a persisted `offset` if any.
async fn run_until<F>(gateway: &Gateway, offset: Option<i64>, shutdown: F) -> Result<()>
where
    F: Future<Output = ()>,
{
    tokio::pin!(shutdown);
    let telegram = &gateway.telegram;
    let max_concurrency = gateway.backend.max_concurrency();
    let mut schedule = Schedule::new(offset);
    let mut saved = offset;
    let mut running = FuturesUnordered::new();
    let mut poll = None;
    let mut delay = Duration::ZERO;
    let mut backoff = INITIAL_POLL_BACKOFF;
    let mut discard_backlog = gateway.policy.drop_pending_updates;
    let mut fatal = None;

    if telegram.allows_all_chats() {
        warn!("telegram.allowed_chats is empty; accepting updates from all chats");
    }
    info!("relaykit gateway started");

    loop {
        if is_shutdown(&mut shutdown).await {
            break;
        }
        // A failed dispatch or send may already have produced side effects, so an update is
        // claimed when it starts and is never replayed.
        while running.len() < max_concurrency
            && let Some((key, event)) = schedule.next_ready()
        {
            running.push(process_event(gateway, key, event));
        }
        if poll.is_none()
            && running.len() < max_concurrency
            && schedule.pending.len() < MAX_PENDING_UPDATES
        {
            schedule.claim_received();
            poll = Some(Box::pin(poll_updates(
                telegram,
                schedule.cursor,
                discard_backlog,
                delay,
            )));
        }
        // Events and polls make no progress until the select below, after the offset is durable.
        persist_offset(gateway, schedule.claimed, &mut saved).await;

        let result = tokio::select! {
            biased;
            () = shutdown.as_mut() => break,
            Some(key) = running.next(), if !running.is_empty() => {
                schedule.active.remove(&key);
                continue;
            }
            result = async {
                match poll.as_mut() {
                    Some(poll) => poll.await,
                    None => std::future::pending().await,
                }
            } => result,
        };
        poll = None;
        match result {
            Ok(updates) => {
                backoff = INITIAL_POLL_BACKOFF;
                delay = Duration::ZERO;
                debug!(
                    update_count = updates.len(),
                    offset = ?schedule.cursor,
                    "polled Telegram updates"
                );
                if discard_backlog {
                    for update in &updates {
                        claim_next_offset(&mut schedule.cursor, update.update_id);
                    }
                    schedule.claim_received();
                    discard_backlog = false;
                    info!("discarded pending Telegram updates");
                    continue;
                }
                if updates.is_empty() && telegram.poll_timeout_seconds() == 0 {
                    delay = EMPTY_SHORT_POLL_DELAY;
                }
                schedule.admit(gateway, updates);
            }
            Err(err @ TelegramError::Unauthorized { .. }) => {
                error!(error = %err, "Telegram authentication failed; stopping gateway");
                fatal = Some(err);
                break;
            }
            Err(err) => {
                delay = poll_failure_delay(&err, backoff);
                backoff = next_poll_backoff(backoff);
            }
        }
    }

    drop(poll);
    schedule.discard_unclaimed();
    loop {
        while running.len() < max_concurrency
            && let Some((key, event)) = schedule.next_ready()
        {
            running.push(process_event(gateway, key, event));
        }
        let Some(key) = running.next().await else {
            break;
        };
        schedule.active.remove(&key);
    }
    persist_offset(gateway, schedule.claimed, &mut saved).await;
    if let Some(error) = fatal {
        return Err(error.into());
    }

    if let Some(next_offset) = schedule.claimed {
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

async fn process_event(gateway: &Gateway, key: OrderingKey, event: RelayEvent) -> OrderingKey {
    let Gateway {
        telegram,
        backend,
        policy,
    } = gateway;
    let chat_id = event.chat.id.as_str();
    let thread_id = event.chat.thread_id.as_deref();
    info!(event_id = %event.id, %chat_id, "received relay event");
    let event_started = Instant::now();

    let typing = async {
        if policy.typing_indicator {
            show_typing(telegram, chat_id, thread_id).await;
        }
        std::future::pending::<()>().await;
    };
    let dispatched = tokio::select! {
        result = backend.dispatch(&event) => result,
        () = typing => unreachable!("the typing indicator never completes"),
    };
    let replies = match dispatched {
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
            if let Some(text) = backend.error_reply() {
                let reply = RelayReply {
                    text: text.to_owned(),
                    reply_to_message_id: Some(event.message.id.clone()),
                    ..RelayReply::default()
                };
                if let Err(error) = send_reply(telegram, chat_id, thread_id, &reply, false).await {
                    error!(event_id = %event.id, %error, "backend error reply delivery failed");
                }
            }
            return key;
        }
    };

    let mut delivered_replies = 0usize;
    for reply in replies.messages {
        let (destination, reply_thread_id) = reply_destination(chat_id, thread_id, &reply);
        if !policy.allows_reply_chat(chat_id, destination) {
            error!(
                event_id = %event.id,
                "dropping reply to a chat that telegram.allowed_reply_chats does not list"
            );
            continue;
        }
        match send_reply(
            telegram,
            destination,
            reply_thread_id,
            &reply,
            policy.split_long_messages,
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
                return key;
            }
        }
    }
    info!(
        event_id = %event.id,
        %chat_id,
        delivered_replies,
        elapsed_ms = event_started.elapsed().as_millis() as u64,
        "completed relay event"
    );
    key
}

/// Refreshes the typing indicator until dropped or rate limited.
async fn show_typing(telegram: &TelegramClient, chat_id: &str, thread_id: Option<&str>) {
    loop {
        if let Err(error) = telegram.send_typing(chat_id, thread_id).await {
            debug!(%error, "failed to send the typing indicator");
            if matches!(error, TelegramError::RateLimited { .. }) {
                return;
            }
        }
        sleep(TYPING_INTERVAL).await;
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
    chat_id: &str,
    thread_id: Option<&str>,
    reply: &RelayReply,
    split: bool,
) -> Result<()> {
    let mut chunks = if split {
        split_message(&reply.text, MAX_MESSAGE_UTF16_UNITS)
    } else {
        Vec::new()
    };
    if chunks.is_empty() {
        // Without splitting, or for blank text, local validation decides.
        chunks.push(&reply.text);
    }
    for (index, text) in chunks.into_iter().enumerate() {
        let message = OutgoingMessage {
            chat_id,
            thread_id,
            text,
            reply_to_message_id: reply.reply_to_message_id.as_deref().filter(|_| index == 0),
            ..OutgoingMessage::default()
        };
        send_reply_with(|| telegram.send_message(&message)).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::{
        config::BackendConfig,
        test_support::{MockHttpServer, TempDir, capture_logs, http_server, response},
    };
    use serde_json::json;

    fn gateway(telegram: TelegramClient, backend: BackendConfig) -> Gateway {
        gateway_with(telegram, backend, TelegramConfig::default())
    }

    fn gateway_with(
        telegram: TelegramClient,
        backend: BackendConfig,
        policy: TelegramConfig,
    ) -> Gateway {
        Gateway {
            telegram,
            backend: BackendClient::new(backend, None).unwrap(),
            policy: GatewayPolicy::from_config(&policy).unwrap(),
        }
    }

    fn shell(script: &str) -> BackendConfig {
        BackendConfig {
            command: Some(vec!["sh".into(), "-c".into(), script.into()]),
            ..BackendConfig::default()
        }
    }

    fn http(url: String) -> BackendConfig {
        BackendConfig {
            url: Some(url),
            ..BackendConfig::default()
        }
    }

    /// Polls once and processes the whole batch in order.
    async fn poll_once(gateway: &Gateway, schedule: &mut Schedule) -> Result<bool> {
        let updates = gateway.telegram.get_updates(schedule.cursor).await?;
        let had_updates = !updates.is_empty();
        schedule.admit(gateway, updates);
        while let Some((key, event)) = schedule.next_ready() {
            let key = process_event(gateway, key, event).await;
            schedule.active.remove(&key);
        }
        Ok(had_updates)
    }

    /// Runs the gateway until the Telegram fixture has served all of its responses.
    async fn run_until_served(
        gateway: &Gateway,
        offset: Option<i64>,
        server: MockHttpServer,
    ) -> Vec<(String, Value)> {
        let served = tokio::task::spawn_blocking(move || server.join().unwrap());
        let mut requests = Vec::new();
        run_until(gateway, offset, async {
            requests = served.await.unwrap();
        })
        .await
        .unwrap();
        requests
    }

    const OK: &str = r#"{"ok":true,"result":{"message_id":1}}"#;
    const EMPTY: &str = r#"{"ok":true,"result":[]}"#;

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
        let gateway = gateway(
            telegram,
            shell(
                r#"IFS= read -r event; case "$event" in
                    *telegram:-1:10*) printf '{"messages":[{"text":"first"}]}' ;;
                    *telegram:-1:11*) exit 3 ;;
                    *telegram:-1:12*) printf '{"messages":[{"text":"rejected"},{"text":"not attempted"}]}' ;;
                    *) exit 4 ;;
                esac"#,
            ),
        );

        let mut schedule = Schedule::default();
        assert!(poll_once(&gateway, &mut schedule).await.unwrap());
        assert_eq!(schedule.claimed, Some(15));
        assert!(!poll_once(&gateway, &mut schedule).await.unwrap());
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
        let gateway = gateway(telegram, http(be_url));
        let trigger = tokio::task::spawn_blocking(move || {
            let requests = be_server.join().unwrap();
            let _ = shutdown_tx.send(true);
            requests
        });

        let (res, log_text) = capture_logs(run_until(&gateway, None, async move {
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
        let gateway = gateway(telegram, shell("true"));

        let err = run_until(&gateway, None, std::future::pending())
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
        let gateway = gateway(telegram, http(be_url));

        let trigger = tokio::task::spawn_blocking(move || {
            let requests = be_server.join().unwrap();
            let _ = shutdown_tx.send(true);
            requests
        });

        run_until(&gateway, None, async move {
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

    #[tokio::test]
    async fn splits_long_replies_and_enforces_the_reply_chat_allowlist() {
        let batch = json!({"ok": true, "result": [update(5, -1)]});
        let (url, server) = http_server(vec![
            response("200 OK", &batch.to_string()),
            response("200 OK", OK),
            response("200 OK", OK),
            response("200 OK", OK),
        ]);
        let long = format!("{}\\n{}", "a".repeat(4000), "b".repeat(200));
        let script = format!(
            r#"cat >/dev/null; printf '%s' '{{"messages":[{{"text":"{long}","reply_to_message_id":5}},{{"text":"denied","chat_id":-2}},{{"text":"listed","chat_id":-3}}]}}'"#
        );
        let gateway = gateway_with(
            TelegramClient::local_fixture(&url, Vec::new()),
            shell(&script),
            TelegramConfig {
                allowed_reply_chats: vec!["-3".into()],
                ..TelegramConfig::default()
            },
        );
        let (result, logs) = capture_logs(poll_once(&gateway, &mut Schedule::default())).await;
        assert!(result.unwrap());
        assert!(logs.contains("telegram.allowed_reply_chats"), "{logs}");
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 4);
        assert_eq!(requests[1].1["text"], "a".repeat(4000));
        assert_eq!(requests[1].1["reply_parameters"]["message_id"], 5);
        assert_eq!(requests[2].1["text"], "b".repeat(200));
        assert!(requests[2].1.get("reply_parameters").is_none());
        assert_eq!(requests[2].1["message_thread_id"], 20);
        assert_eq!(requests[3].1["chat_id"], "-3");
        assert_eq!(requests[3].1["text"], "listed");
    }

    #[tokio::test]
    async fn sends_typing_indicator_and_error_reply_when_the_backend_fails() {
        let batch = json!({"ok": true, "result": [update(5, -1)]});
        let (url, server) = http_server(vec![
            response("200 OK", &batch.to_string()),
            response("200 OK", r#"{"ok":true,"result":true}"#),
            response("200 OK", OK),
        ]);
        let gateway = gateway_with(
            TelegramClient::local_fixture(&url, Vec::new()),
            BackendConfig {
                timeout_seconds: 1,
                error_reply: Some("try again later".into()),
                ..shell("exec sleep 30")
            },
            TelegramConfig {
                typing_indicator: true,
                ..TelegramConfig::default()
            },
        );
        assert!(poll_once(&gateway, &mut Schedule::default()).await.unwrap());
        let requests = server.join().unwrap();
        assert_eq!(
            requests[1],
            (
                "/sendChatAction".into(),
                json!({"chat_id": "-1", "action": "typing", "message_thread_id": 20})
            )
        );
        assert_eq!(requests[2].1["text"], "try again later");
        assert_eq!(requests[2].1["reply_parameters"]["message_id"], 5);
    }

    #[test]
    fn policy_filters_non_text_bot_and_stale_events() {
        let event = |message: Value| {
            let mut base = json!({
                "message_id": 1, "date": 100, "chat": {"id": 1, "type": "private"}
            });
            base.as_object_mut()
                .unwrap()
                .extend(message.as_object().unwrap().clone());
            serde_json::from_value::<RelayEvent>(json!({
                "version": 1, "id": "telegram:1:1", "platform": "telegram", "update_id": "1",
                "update_type": "message",
                "chat": {"id": "1", "kind": "dm"},
                "sender": {"id": "2", "is_bot": message["bot"] == true},
                "message": {"id": "1", "text": base.get("text"), "timestamp": 100},
                "raw": base
            }))
            .unwrap()
        };
        let text = event(json!({"text": "hello"}));
        let photo = event(json!({}));
        let bot = event(json!({"text": "hello", "bot": true}));

        let default = GatewayPolicy::from_config(&TelegramConfig::default()).unwrap();
        for event in [&text, &photo, &bot] {
            assert_eq!(default.rejection(event, i64::MAX), None);
        }
        let strict = GatewayPolicy::from_config(&TelegramConfig {
            forward_non_text: false,
            ignore_bots: true,
            max_event_age_seconds: Some(60),
            ..TelegramConfig::default()
        })
        .unwrap();
        assert_eq!(strict.rejection(&text, 160), None);
        assert!(strict.rejection(&text, 161).is_some());
        assert!(strict.rejection(&photo, 100).is_some());
        assert!(strict.rejection(&bot, 100).is_some());
        assert!(
            GatewayPolicy::from_config(&TelegramConfig {
                max_event_age_seconds: Some(0),
                ..TelegramConfig::default()
            })
            .is_err()
        );
    }

    #[tokio::test]
    async fn persists_offsets_and_resumes_from_them() {
        let dir = TempDir::new();
        let config = TelegramConfig {
            token: Some("123:synthetic".into()),
            state_file: Some(dir.path().join("state.json")),
            ..TelegramConfig::default()
        };
        // The backend observes the offset on disk, so the claim precedes the dispatch.
        let script = format!(
            r#"cat >/dev/null; grep -q '"offset":8,' '{}' && printf '{{"messages":[{{"text":"durable"}}]}}'"#,
            dir.path().join("state.json").display()
        );
        let batch = json!({"ok": true, "result": [update(7, -1)]});
        let (url, server) = http_server(vec![
            response("200 OK", &batch.to_string()),
            response("200 OK", OK),
            response("200 OK", EMPTY),
        ]);
        let first = gateway_with(
            TelegramClient::local_fixture(&url, Vec::new()),
            shell(&script),
            config.clone(),
        );
        assert_eq!(first.policy.load_offset().unwrap(), None);
        let requests = run_until_served(&first, None, server).await;
        assert_eq!(requests[1].1["text"], "durable");

        let (url, server) = http_server(vec![response("200 OK", EMPTY)]);
        let second = gateway_with(
            TelegramClient::local_fixture(&url, Vec::new()),
            shell("true"),
            config,
        );
        let offset = second.policy.load_offset().unwrap();
        assert_eq!(offset, Some(8));
        let requests = run_until_served(&second, offset, server).await;
        assert_eq!(requests[0].1["offset"], 8);
        let state = std::fs::read_to_string(dir.path().join("state.json")).unwrap();
        assert!(!state.contains("synthetic"));
    }

    #[tokio::test]
    async fn drops_the_backlog_before_the_first_regular_poll() {
        let latest = json!({"ok": true, "result": [update(40, -1)]});
        let (url, server) = http_server(vec![
            response("200 OK", &latest.to_string()),
            response("200 OK", EMPTY),
        ]);
        let gateway = gateway_with(
            TelegramClient::local_fixture(&url, Vec::new()),
            shell("exit 9"),
            TelegramConfig {
                drop_pending_updates: true,
                ..TelegramConfig::default()
            },
        );
        let (requests, logs) = capture_logs(run_until_served(&gateway, None, server)).await;
        assert_eq!(requests[0].1["offset"], -1);
        assert_eq!(requests[1].1["offset"], 41);
        assert!(!logs.contains("received relay event"), "{logs}");
    }

    #[tokio::test]
    async fn a_slow_chat_does_not_block_other_chats_and_keeps_its_own_order() {
        // Chat -1 finishes its first event only after chat -2 has been handled, which requires
        // concurrency; its second event must still wait for the first.
        let dir = TempDir::new();
        let log = dir.path().join("log");
        let script = format!(
            r#"IFS= read -r event; log='{}'
            case "$event" in
                *'"id":"telegram:-1:1"'*)
                    n=0; until grep -q other "$log" 2>/dev/null; do
                        n=$((n+1)); [ $n -lt 200 ] || exit 1; sleep 0.02
                    done
                    echo first >>"$log" ;;
                *'"id":"telegram:-1:2"'*) echo second >>"$log" ;;
                *) echo other >>"$log" ;;
            esac"#,
            log.display()
        );
        let batch = |updates: &[Value]| {
            response(
                "200 OK",
                &json!({"ok": true, "result": updates}).to_string(),
            )
        };
        // The second poll happens while chat -1 is still busy.
        let (url, server) = http_server(vec![
            batch(&[update(1, -1), update(2, -1)]),
            batch(&[update(3, -2)]),
        ]);
        let gateway = gateway(
            TelegramClient::local_fixture(&url, Vec::new()),
            BackendConfig {
                max_concurrency: 2,
                ..shell(&script)
            },
        );
        let requests = tokio::time::timeout(Duration::from_secs(20), async {
            let served = tokio::task::spawn_blocking(move || server.join().unwrap());
            let log = log.clone();
            let mut requests = Vec::new();
            run_until(&gateway, None, async {
                requests = served.await.unwrap();
                while !std::fs::read_to_string(&log).is_ok_and(|text| text.contains("other")) {
                    sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            requests
        })
        .await
        .unwrap();
        assert_eq!(requests[1].1["offset"], 3);
        // Update 2 was acknowledged by the second poll, so shutdown still completes it.
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "other\nfirst\nsecond\n"
        );
    }

    #[test]
    fn schedule_claims_only_started_or_acknowledged_updates() {
        let gateway = gateway(
            TelegramClient::local_fixture("http://127.0.0.1:1/", Vec::new()),
            shell("true"),
        );
        let updates = |items: &[(i64, i64)]| {
            items
                .iter()
                .map(|&(id, chat)| TelegramUpdate::fixture(update(id, chat)))
                .collect::<Vec<_>>()
        };
        let mut schedule = Schedule::default();
        schedule.admit(&gateway, updates(&[(1, -1), (2, -1), (3, -2), (4, -1)]));
        assert_eq!(schedule.next_ready().unwrap().1.update_id, "1");
        assert_eq!(schedule.claimed, Some(2));
        assert_eq!(schedule.next_ready().unwrap().1.update_id, "3");
        assert!(schedule.next_ready().is_none());
        assert_eq!(schedule.claimed, Some(4));

        // Update 2 precedes a started update, so it must be finished; update 4 can be redelivered.
        schedule.discard_unclaimed();
        let ids: Vec<i64> = schedule.pending.iter().map(|p| p.update_id).collect();
        assert_eq!(ids, [2]);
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
            ..RelayReply::default()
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
        let gateway = gateway(
            telegram,
            shell(r#"IFS= read -r _; printf '{"messages":[{"text":"ack"}]}'"#),
        );

        let mut schedule = Schedule::default();
        let (had_updates, logs) = capture_logs(poll_once(&gateway, &mut schedule)).await;
        assert!(had_updates.unwrap());
        assert_eq!(schedule.claimed, Some(13));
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
