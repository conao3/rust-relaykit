use crate::{
    config::TelegramConfig,
    protocol::{ChatKind, ChatRef, MessageRef, RelayEvent, SenderRef},
};
use anyhow::{Context, Result, bail, ensure};
use reqwest::{StatusCode, Url};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{fmt, time::Duration};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const POLL_GRACE: Duration = Duration::from_secs(10);
const MAX_POLL_TIMEOUT_SECONDS: u64 = 50;

#[derive(Clone)]
pub struct TelegramClient {
    client: reqwest::Client,
    base_url: Url,
    allowed_chats: Vec<String>,
    poll_timeout_seconds: u64,
}

impl fmt::Debug for TelegramClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelegramClient")
            .field("poll_timeout_seconds", &self.poll_timeout_seconds)
            .finish_non_exhaustive()
    }
}

impl TelegramClient {
    pub fn from_config(config: &TelegramConfig) -> Result<Self> {
        ensure!(
            config.poll_timeout_seconds <= MAX_POLL_TIMEOUT_SECONDS,
            "telegram.poll_timeout_seconds must be between 0 and {MAX_POLL_TIMEOUT_SECONDS}"
        );
        let token = config.resolve_token()?;
        let base_url = Url::parse(&format!("https://api.telegram.org/bot{token}/"))
            .context("failed to construct Telegram API URL")?;
        Ok(Self {
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(reqwest::Error::without_url)
                .context("failed to build Telegram HTTP client")?,
            base_url,
            allowed_chats: config.allowed_chats.clone(),
            poll_timeout_seconds: config.poll_timeout_seconds,
        })
    }

    #[cfg(test)]
    pub(crate) fn local_fixture(base_url: &str, allowed_chats: Vec<String>) -> Self {
        Self {
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            base_url: Url::parse(base_url).unwrap(),
            allowed_chats,
            poll_timeout_seconds: 0,
        }
    }

    pub fn poll_timeout_seconds(&self) -> u64 {
        self.poll_timeout_seconds
    }

    pub fn allows_all_chats(&self) -> bool {
        self.allowed_chats.is_empty()
    }

    pub fn is_allowed_chat(&self, chat_id: &str) -> bool {
        self.allows_all_chats() || self.allowed_chats.iter().any(|allowed| allowed == chat_id)
    }

    pub async fn get_updates(&self, offset: Option<i64>) -> Result<Vec<TelegramUpdate>> {
        let mut payload = json!({
            "timeout": self.poll_timeout_seconds,
            "allowed_updates": ["message"]
        });
        if let Some(offset) = offset {
            payload["offset"] = json!(offset);
        }

        let timeout = Duration::from_secs(self.poll_timeout_seconds) + POLL_GRACE;
        self.call("getUpdates", &payload, timeout).await
    }

    pub async fn send_message(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        text: &str,
        reply_to_message_id: Option<&str>,
    ) -> Result<Value> {
        let payload = send_message_payload(chat_id, thread_id, text, reply_to_message_id)?;
        self.call("sendMessage", &payload, REQUEST_TIMEOUT).await
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        payload: &Value,
        timeout: Duration,
    ) -> Result<T> {
        let url = self
            .base_url
            .join(method)
            .context("failed to build Telegram method URL")?;
        let response = self
            .client
            .post(url)
            .json(payload)
            .timeout(timeout)
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .with_context(|| format!("failed to call Telegram {method}"))?;
        let status = response.status();
        let response: TelegramResponse<T> = response.json().await.map_err(|error| {
            // Neither the request URL (containing the bot token) nor an error value from
            // the response should be emitted as part of the diagnostic.
            let reason = if error.is_timeout() {
                "timed out reading the response"
            } else {
                "could not read or decode the response"
            };
            anyhow::anyhow!("Telegram {method} {reason} (HTTP {status})")
        })?;

        response.into_result(method, status)
    }
}

fn telegram_message_id(id: &str, label: &str) -> Result<i64> {
    id.parse::<i64>()
        .ok()
        .filter(|&number| number > 0)
        .with_context(|| format!("Telegram {label} must be a positive integer"))
}

fn send_message_payload(
    chat_id: &str,
    thread_id: Option<&str>,
    text: &str,
    reply_to_message_id: Option<&str>,
) -> Result<Value> {
    let mut payload = json!({ "chat_id": chat_id, "text": text });
    if let Some(id) = thread_id {
        payload["message_thread_id"] = json!(telegram_message_id(id, "thread ID")?);
    }
    if let Some(id) = reply_to_message_id {
        payload["reply_parameters"] =
            json!({ "message_id": telegram_message_id(id, "reply message ID")? });
    }
    Ok(payload)
}

#[derive(Debug, Deserialize)]
struct TelegramResponse<T> {
    ok: bool,
    result: Option<T>,
    error_code: Option<u16>,
}

impl<T> TelegramResponse<T> {
    fn into_result(self, method: &str, status: StatusCode) -> Result<T> {
        if self.ok && status.is_success() {
            self.result
                .with_context(|| format!("Telegram {method} response did not contain result"))
        } else if let Some(code) = self.error_code {
            bail!("Telegram {method} failed (HTTP {status}, API error {code})");
        } else {
            bail!("Telegram {method} failed (HTTP {status})");
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelegramUpdate {
    pub update_id: i64,
    pub message: Option<TelegramMessage>,
}

impl TelegramUpdate {
    pub fn into_relay_event(self) -> Option<RelayEvent> {
        let message = self.message?;
        let raw = serde_json::to_value(&message).unwrap_or(Value::Null);
        let chat_id = message.chat.id.to_string();
        let thread_id = message.message_thread_id.map(|id| id.to_string());
        let title = message.chat.title.clone().or(message.chat.username.clone());
        let sender = message.from.as_ref().map(|from| SenderRef {
            id: from.id.to_string(),
            username: from.username.clone(),
            display_name: from.display_name(),
        });
        let text = message.text.clone().or(message.caption.clone());

        Some(RelayEvent {
            id: format!("telegram:{}", message.message_id),
            platform: "telegram".to_owned(),
            chat: ChatRef {
                id: chat_id,
                kind: message.chat.kind(),
                title,
                thread_id,
            },
            sender,
            message: MessageRef {
                id: message.message_id.to_string(),
                text,
                timestamp: Some(message.date),
            },
            raw,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelegramMessage {
    pub message_id: i64,
    pub message_thread_id: Option<i64>,
    pub from: Option<TelegramUser>,
    pub date: i64,
    pub chat: TelegramChat,
    pub text: Option<String>,
    pub caption: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelegramUser {
    pub id: i64,
    pub is_bot: Option<bool>,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub username: Option<String>,
}

impl TelegramUser {
    fn display_name(&self) -> Option<String> {
        match (&self.first_name, &self.last_name) {
            (Some(first), Some(last)) => Some(format!("{first} {last}")),
            (Some(first), None) => Some(first.clone()),
            (None, Some(last)) => Some(last.clone()),
            (None, None) => self.username.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelegramChat {
    pub id: i64,
    #[serde(rename = "type")]
    pub chat_type: String,
    pub title: Option<String>,
    pub username: Option<String>,
}

impl TelegramChat {
    fn kind(&self) -> ChatKind {
        match self.chat_type.as_str() {
            "private" => ChatKind::Dm,
            "group" => ChatKind::Group,
            "supergroup" => ChatKind::Supergroup,
            "channel" => ChatKind::Channel,
            _ => ChatKind::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_routing_ids_before_sending() {
        for id in ["", "bad", "-1", "0", "9223372036854775808"] {
            assert!(send_message_payload("-1001", Some(id), "hello", None).is_err());
            assert!(send_message_payload("-1001", None, "hello", Some(id)).is_err());
        }
        assert_eq!(
            send_message_payload("-1001", Some("21"), "hello", Some("42")).unwrap(),
            json!({
                "chat_id": "-1001",
                "text": "hello",
                "message_thread_id": 21,
                "reply_parameters": {"message_id": 42}
            })
        );
    }

    #[test]
    fn telegram_errors_keep_status_and_code_but_not_description() {
        let telegram: TelegramResponse<Value> = serde_json::from_value(json!({
            "ok": false,
            "error_code": 429,
            "description": "synthetic-sensitive-value",
        }))
        .unwrap();
        let error = telegram
            .into_result("getUpdates", StatusCode::TOO_MANY_REQUESTS)
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("API error 429"));
        assert!(!message.contains("synthetic-sensitive-value"));
    }

    #[test]
    fn converts_text_update_to_relay_event() {
        let update = TelegramUpdate {
            update_id: 7,
            message: Some(TelegramMessage {
                message_id: 42,
                message_thread_id: Some(56),
                from: Some(TelegramUser {
                    id: 100,
                    is_bot: Some(false),
                    first_name: Some("Ada".to_owned()),
                    last_name: Some("Lovelace".to_owned()),
                    username: Some("ada".to_owned()),
                }),
                date: 1_787_518_050,
                chat: TelegramChat {
                    id: -1001,
                    chat_type: "supergroup".to_owned(),
                    title: Some("Engineering".to_owned()),
                    username: None,
                },
                text: Some("hello".to_owned()),
                caption: None,
            }),
        };

        let event = update.into_relay_event().unwrap();
        assert_eq!(event.id, "telegram:42");
        assert_eq!(event.chat.id, "-1001");
        assert_eq!(event.chat.kind, ChatKind::Supergroup);
        assert_eq!(event.chat.thread_id.as_deref(), Some("56"));
        assert_eq!(
            event.sender.unwrap().display_name.as_deref(),
            Some("Ada Lovelace")
        );
        assert_eq!(event.message.text.as_deref(), Some("hello"));
    }
}
