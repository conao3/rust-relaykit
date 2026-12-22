use crate::{backend::BackendClient, protocol::RelayReply, telegram::TelegramClient};
use anyhow::{Context, Result};
use tokio::time::{Duration, sleep};
use tracing::{error, info, warn};

const INITIAL_POLL_BACKOFF: Duration = Duration::from_secs(2);
const MAX_POLL_BACKOFF: Duration = Duration::from_secs(30);

pub async fn run(telegram: TelegramClient, backend: BackendClient) -> Result<()> {
    tokio::select! {
        result = tokio::signal::ctrl_c() => {
            result.context("failed to listen for SIGINT")?;
            info!("shutdown signal received");
        }
        () = run_gateway(&telegram, &backend) => {}
    }
    Ok(())
}

async fn run_gateway(telegram: &TelegramClient, backend: &BackendClient) {
    let mut offset = None;
    let mut backoff = INITIAL_POLL_BACKOFF;
    if telegram.allows_all_chats() {
        warn!("telegram.allowed_chats is empty; accepting updates from all chats");
    }
    info!("relaykit gateway started");

    loop {
        match poll_once(telegram, backend, &mut offset).await {
            Ok(had_updates) => {
                backoff = INITIAL_POLL_BACKOFF;
                if !had_updates && telegram.poll_timeout_seconds() == 0 {
                    sleep(Duration::from_millis(250)).await;
                }
            }
            Err(error) => {
                error!(%error, retry_in_seconds = backoff.as_secs(), "Telegram poll failed");
                sleep(backoff).await;
                backoff = (backoff * 2).min(MAX_POLL_BACKOFF);
            }
        }
    }
}

async fn poll_once(
    telegram: &TelegramClient,
    backend: &BackendClient,
    offset: &mut Option<i64>,
) -> Result<bool> {
    let mut updates = telegram.get_updates(*offset).await?;
    let had_updates = !updates.is_empty();
    updates.sort_unstable_by_key(|update| update.update_id);

    for update in updates {
        if offset.is_some_and(|minimum| update.update_id < minimum) {
            continue;
        }
        let Some(next_offset) = update.update_id.checked_add(1) else {
            warn!("ignoring Telegram update with an unsupported ID");
            continue;
        };
        // A failed dispatch or send may already have produced side effects. Move
        // on rather than replaying that update or blocking the rest of the batch.
        *offset = Some(next_offset);
        let Some(event) = update.into_relay_event() else {
            continue;
        };

        if !telegram.is_allowed_chat(&event.chat.id) {
            warn!(chat_id = %event.chat.id, "dropping event from disallowed chat");
            continue;
        }

        let replies = match backend.dispatch(&event).await {
            Ok(replies) => replies,
            Err(error) => {
                error!(event_id = %event.id, %error, "backend dispatch failed");
                continue;
            }
        };

        for reply in replies.messages {
            if let Err(error) = send_reply(
                telegram,
                &event.chat.id,
                event.chat.thread_id.as_deref(),
                &reply,
            )
            .await
            {
                error!(event_id = %event.id, %error, "Telegram reply delivery failed; skipping remaining replies for this event");
                break;
            }
        }
    }

    Ok(had_updates)
}

fn reply_destination<'a>(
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

async fn send_reply(
    telegram: &TelegramClient,
    default_chat_id: &str,
    default_thread_id: Option<&str>,
    reply: &RelayReply,
) -> Result<()> {
    let (chat_id, thread_id) = reply_destination(default_chat_id, default_thread_id, reply);
    telegram
        .send_message(
            chat_id,
            thread_id,
            &reply.text,
            reply.reply_to_message_id.as_deref(),
        )
        .await
        .map(|_| ())
        .map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::{
        config::BackendConfig,
        test_support::{http_server, response},
    };
    use serde_json::{Value, json};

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
                esac"#.into(),
            ]),
        }).unwrap();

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
}
