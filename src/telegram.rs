use crate::{
    config::TelegramConfig,
    protocol::{ChatKind, ChatRef, MessageRef, RelayEvent, SenderRef},
};
use anyhow::{Context, ensure};
use reqwest::{StatusCode, Url};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{fmt, time::Duration};
use tracing::warn;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const POLL_GRACE: Duration = Duration::from_secs(10);
const MAX_POLL_TIMEOUT_SECONDS: u64 = 50;
pub const MAX_TELEGRAM_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_MESSAGE_UTF16_UNITS: usize = 4096;

#[derive(Debug, thiserror::Error)]
pub enum TelegramError {
    #[error("Telegram {method} unauthorized (HTTP {status}, API error {code})")]
    Unauthorized {
        method: &'static str,
        status: StatusCode,
        code: u16,
    },
    #[error(
        "Telegram {method} conflict: another consumer is polling this bot (HTTP {status}, API error {code})"
    )]
    Conflict {
        method: &'static str,
        status: StatusCode,
        code: u16,
    },
    #[error("Telegram {method} rate limited (HTTP {status}, API error {code})")]
    RateLimited {
        method: &'static str,
        status: StatusCode,
        code: u16,
        retry_after: Option<u64>,
    },
    #[error("{}", format_api_error(method, *status, *code))]
    Api {
        method: &'static str,
        status: StatusCode,
        code: Option<u16>,
    },
    #[error("failed to call Telegram {method}: {reason}")]
    Transport {
        method: &'static str,
        reason: String,
    },
    #[error("Telegram {method} {reason} (HTTP {status})")]
    Decode {
        method: &'static str,
        status: StatusCode,
        reason: &'static str,
    },
    #[error("Telegram {method} response exceeds {limit} bytes (HTTP {status})")]
    ResponseTooLarge {
        method: &'static str,
        status: StatusCode,
        limit: usize,
    },
    #[error("{0}")]
    InvalidInput(String),
}

fn format_api_error(method: &str, status: StatusCode, code: Option<u16>) -> String {
    match code {
        Some(code) => format!("Telegram {method} failed (HTTP {status}, API error {code})"),
        None => format!("Telegram {method} failed (HTTP {status})"),
    }
}

pub type TelegramResult<T> = std::result::Result<T, TelegramError>;

#[derive(Clone)]
pub struct TelegramClient {
    client: reqwest::Client,
    base_url: Url,
    allowed_chats: Vec<String>,
    poll_timeout_seconds: u64,
    max_response_bytes: usize,
}

impl fmt::Debug for TelegramClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelegramClient")
            .field("poll_timeout_seconds", &self.poll_timeout_seconds)
            .finish_non_exhaustive()
    }
}

impl TelegramClient {
    pub fn from_config(config: &TelegramConfig) -> anyhow::Result<Self> {
        ensure!(
            config.poll_timeout_seconds <= MAX_POLL_TIMEOUT_SECONDS,
            "telegram.poll_timeout_seconds must be between 0 and {MAX_POLL_TIMEOUT_SECONDS}"
        );
        let token = config.resolve_token()?;
        let base_url = Url::parse(&format!("https://api.telegram.org/bot{token}/"))
            .context("failed to construct Telegram API URL")?;
        Ok(Self {
            client: reqwest::Client::builder()
                .connect_timeout(CONNECT_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(reqwest::Error::without_url)
                .context("failed to build Telegram HTTP client")?,
            base_url,
            allowed_chats: config.allowed_chats.clone(),
            poll_timeout_seconds: config.poll_timeout_seconds,
            max_response_bytes: MAX_TELEGRAM_RESPONSE_BYTES,
        })
    }

    #[cfg(test)]
    pub(crate) fn local_fixture(base_url: &str, allowed_chats: Vec<String>) -> Self {
        Self {
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            base_url: Url::parse(base_url).unwrap(),
            allowed_chats,
            poll_timeout_seconds: 0,
            max_response_bytes: MAX_TELEGRAM_RESPONSE_BYTES,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_max_response_bytes(mut self, max_response_bytes: usize) -> Self {
        self.max_response_bytes = max_response_bytes;
        self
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

    pub async fn get_updates(&self, offset: Option<i64>) -> TelegramResult<Vec<TelegramUpdate>> {
        let mut payload = json!({
            "timeout": self.poll_timeout_seconds,
            "allowed_updates": ["message"]
        });
        if let Some(offset) = offset {
            payload["offset"] = json!(offset);
        }

        let timeout = Duration::from_secs(self.poll_timeout_seconds) + POLL_GRACE;
        let items: Vec<Value> = self.call("getUpdates", &payload, timeout).await?;
        Ok(items.into_iter().filter_map(decode_update_value).collect())
    }

    pub async fn acknowledge_offset(&self, offset: i64) -> TelegramResult<()> {
        let payload = json!({
            "offset": offset,
            "timeout": 0,
            "limit": 1,
            "allowed_updates": ["message"]
        });
        let _: Vec<Value> = self.call("getUpdates", &payload, POLL_GRACE).await?;
        Ok(())
    }

    pub async fn send_message(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        text: &str,
        reply_to_message_id: Option<&str>,
    ) -> TelegramResult<Value> {
        let payload = send_message_payload(chat_id, thread_id, text, reply_to_message_id)?;
        self.call("sendMessage", &payload, REQUEST_TIMEOUT).await
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: &'static str,
        payload: &Value,
        timeout: Duration,
    ) -> TelegramResult<T> {
        let url = self
            .base_url
            .join(method)
            .map_err(|_| TelegramError::Transport {
                method,
                reason: "failed to construct method URL".to_owned(),
            })?;
        let mut response = self
            .client
            .post(url)
            .json(payload)
            .timeout(timeout)
            .send()
            .await
            .map_err(|error| {
                let sanitized = error.without_url();
                let reason = if sanitized.is_timeout() {
                    "request timed out".to_owned()
                } else if sanitized.is_connect() {
                    "connection failed".to_owned()
                } else {
                    sanitized.to_string()
                };
                TelegramError::Transport { method, reason }
            })?;

        let status = response.status();
        let limit = self.max_response_bytes;
        if response
            .content_length()
            .is_some_and(|len| len > limit as u64)
        {
            return Err(TelegramError::ResponseTooLarge {
                method,
                status,
                limit,
            });
        }

        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|error| {
            // Omit both the request URL (bot token) and any body bytes from diagnostics.
            let reason = if error.is_timeout() {
                "timed out reading the response"
            } else {
                "could not read the response"
            };
            TelegramError::Decode {
                method,
                status,
                reason,
            }
        })? {
            if chunk.len() > limit - bytes.len() {
                return Err(TelegramError::ResponseTooLarge {
                    method,
                    status,
                    limit,
                });
            }
            bytes.extend_from_slice(&chunk);
        }

        let response: TelegramResponse<T> =
            serde_json::from_slice(&bytes).map_err(|_| TelegramError::Decode {
                method,
                status,
                reason: "could not read or decode the response",
            })?;

        response.into_result(method, status)
    }
}

fn telegram_message_id(id: &str, label: &str) -> TelegramResult<i64> {
    id.parse::<i64>()
        .ok()
        .filter(|&number| number > 0)
        .ok_or_else(|| {
            TelegramError::InvalidInput(format!("Telegram {label} must be a positive integer"))
        })
}

fn send_message_payload(
    chat_id: &str,
    thread_id: Option<&str>,
    text: &str,
    reply_to_message_id: Option<&str>,
) -> TelegramResult<Value> {
    if chat_id.trim().is_empty() {
        return Err(TelegramError::InvalidInput(
            "Telegram chat ID must not be empty".to_owned(),
        ));
    }
    if text.trim().is_empty() {
        return Err(TelegramError::InvalidInput(
            "Telegram message text must not be empty".to_owned(),
        ));
    }
    let utf16_len = text.encode_utf16().count();
    if utf16_len > MAX_MESSAGE_UTF16_UNITS {
        return Err(TelegramError::InvalidInput(format!(
            "Telegram message text length ({utf16_len} UTF-16 code units) exceeds {MAX_MESSAGE_UTF16_UNITS}"
        )));
    }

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
    #[serde(default)]
    parameters: Option<Value>,
}

impl<T> TelegramResponse<T> {
    fn into_result(self, method: &'static str, status: StatusCode) -> TelegramResult<T> {
        if self.ok && status.is_success() {
            return self.result.ok_or(TelegramError::Decode {
                method,
                status,
                reason: "response did not contain result",
            });
        }

        let code = self.error_code;
        if status == StatusCode::UNAUTHORIZED || code == Some(401) {
            Err(TelegramError::Unauthorized {
                method,
                status,
                code: code.unwrap_or(401),
            })
        } else if status == StatusCode::CONFLICT || code == Some(409) {
            Err(TelegramError::Conflict {
                method,
                status,
                code: code.unwrap_or(409),
            })
        } else if status == StatusCode::TOO_MANY_REQUESTS || code == Some(429) {
            let retry_after = self
                .parameters
                .as_ref()
                .and_then(|params| params.get("retry_after"))
                .and_then(Value::as_u64);
            Err(TelegramError::RateLimited {
                method,
                status,
                code: code.unwrap_or(429),
                retry_after,
            })
        } else {
            Err(TelegramError::Api {
                method,
                status,
                code,
            })
        }
    }
}

fn decode_update_value(mut item: Value) -> Option<TelegramUpdate> {
    let Some(update_id) = item.get("update_id").and_then(Value::as_i64) else {
        warn!("ignoring malformed Telegram update without valid integer update_id");
        return None;
    };

    let raw_message = item
        .as_object_mut()
        .and_then(|map| map.remove("message"))
        .filter(|value| !value.is_null());

    let Some(raw_msg) = raw_message else {
        return Some(TelegramUpdate {
            update_id,
            message: None,
            raw_message: None,
        });
    };

    match serde_json::from_value::<TelegramMessage>(raw_msg.clone()) {
        Ok(message) => Some(TelegramUpdate {
            update_id,
            message: Some(message),
            raw_message: Some(raw_msg),
        }),
        Err(_) => {
            warn!(update_id, "skipping malformed Telegram message update");
            Some(TelegramUpdate {
                update_id,
                message: None,
                raw_message: None,
            })
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelegramUpdate {
    pub update_id: i64,
    pub message: Option<TelegramMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    raw_message: Option<Value>,
}

impl TelegramUpdate {
    pub fn into_relay_event(self) -> Option<RelayEvent> {
        let TelegramUpdate {
            message,
            raw_message,
            ..
        } = self;
        let message = message?;
        let raw =
            raw_message.unwrap_or_else(|| serde_json::to_value(&message).unwrap_or(Value::Null));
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
    use crate::test_support::{http_server, response};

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
    fn validates_empty_text_and_utf16_length_boundaries_including_surrogate_pairs() {
        assert!(matches!(
            send_message_payload("-1001", None, "", None),
            Err(TelegramError::InvalidInput(_))
        ));
        assert!(matches!(
            send_message_payload("-1001", None, "   \n\t ", None),
            Err(TelegramError::InvalidInput(_))
        ));

        let exact_bmp = "a".repeat(MAX_MESSAGE_UTF16_UNITS);
        assert!(send_message_payload("-1001", None, &exact_bmp, None).is_ok());

        let over_bmp = "a".repeat(MAX_MESSAGE_UTF16_UNITS + 1);
        assert!(matches!(
            send_message_payload("-1001", None, &over_bmp, None),
            Err(TelegramError::InvalidInput(_))
        ));

        // U+1F980 ('🦀') occupies 1 Unicode scalar value but 2 UTF-16 code units.
        let exact_surrogate = format!("{}🦀", "a".repeat(MAX_MESSAGE_UTF16_UNITS - 2));
        assert_eq!(exact_surrogate.encode_utf16().count(), 4096);
        assert!(send_message_payload("-1001", None, &exact_surrogate, None).is_ok());

        let over_surrogate = format!("{}🦀", "a".repeat(MAX_MESSAGE_UTF16_UNITS - 1));
        assert_eq!(over_surrogate.chars().count(), 4096);
        assert_eq!(over_surrogate.encode_utf16().count(), 4097);
        let err = send_message_payload("-1001", None, &over_surrogate, None).unwrap_err();
        assert!(err.to_string().contains("4097 UTF-16 code units"));
    }

    #[test]
    fn classifies_401_409_429_and_omits_sensitive_descriptions() {
        let unauth: TelegramResponse<Value> = serde_json::from_value(json!({
            "ok": false,
            "error_code": 401,
            "description": "Unauthorized: synthetic-sensitive-value",
        }))
        .unwrap();
        let err = unauth
            .into_result("getUpdates", StatusCode::UNAUTHORIZED)
            .unwrap_err();
        assert!(matches!(err, TelegramError::Unauthorized { code: 401, .. }));
        assert!(!err.to_string().contains("synthetic-sensitive-value"));

        let conflict: TelegramResponse<Value> = serde_json::from_value(json!({
            "ok": false,
            "error_code": 409,
            "description": "Conflict: synthetic-sensitive-value",
        }))
        .unwrap();
        let err = conflict
            .into_result("getUpdates", StatusCode::CONFLICT)
            .unwrap_err();
        assert!(matches!(err, TelegramError::Conflict { code: 409, .. }));
        assert!(!err.to_string().contains("synthetic-sensitive-value"));

        let rate_limited: TelegramResponse<Value> = serde_json::from_value(json!({
            "ok": false,
            "error_code": 429,
            "description": "Too Many Requests: synthetic-sensitive-value",
            "parameters": {"retry_after": 15},
        }))
        .unwrap();
        let err = rate_limited
            .into_result("getUpdates", StatusCode::TOO_MANY_REQUESTS)
            .unwrap_err();
        assert!(matches!(
            err,
            TelegramError::RateLimited {
                code: 429,
                retry_after: Some(15),
                ..
            }
        ));
        let message = format!("{err:#}");
        assert!(message.contains("API error 429"));
        assert!(!message.contains("synthetic-sensitive-value"));
    }

    #[tokio::test]
    async fn preserves_full_raw_message_fields_and_isolates_malformed_updates() {
        let payload = json!({
            "ok": true,
            "result": [
                {
                    "update_id": 100,
                    "message": {
                        "message_id": 10,
                        "date": 1_787_518_050,
                        "chat": {"id": 1, "type": "private"},
                        "text": "hello @bot",
                        "entities": [{"offset": 6, "length": 4, "type": "mention"}],
                        "photo": [{"file_id": "abc", "width": 100, "height": 100}],
                        "reply_to_message": {"message_id": 9, "text": "parent"}
                    }
                },
                {
                    "update_id": 101,
                    "message": {
                        "message_id": 11,
                        "date": 1_787_518_051,
                        "chat": {"id": 1},
                        "text": "missing chat.type"
                    }
                },
                {
                    "update_id": 102,
                    "message": {
                        "message_id": 12,
                        "date": 1_787_518_052,
                        "chat": {"id": 1, "type": "private"},
                        "text": "after malformed"
                    }
                }
            ]
        });

        let (url, server) = http_server(vec![response("200 OK", &payload.to_string())]);
        let client = TelegramClient::local_fixture(&url, Vec::new());
        let updates = client.get_updates(None).await.unwrap();
        server.join().unwrap();

        assert_eq!(updates.len(), 3);
        assert_eq!(updates[0].update_id, 100);
        assert_eq!(updates[1].update_id, 101);
        assert!(updates[1].message.is_none());
        assert_eq!(updates[2].update_id, 102);

        let first_event = updates
            .into_iter()
            .next()
            .unwrap()
            .into_relay_event()
            .unwrap();
        assert_eq!(first_event.raw["entities"][0]["type"], "mention");
        assert_eq!(first_event.raw["photo"][0]["file_id"], "abc");
        assert_eq!(first_event.raw["reply_to_message"]["message_id"], 9);
    }

    #[tokio::test]
    async fn rejects_oversized_chunked_telegram_responses() {
        let limit = 256;
        let oversized_chunk = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
            limit + 1,
            " ".repeat(limit + 1)
        );
        let (url, server) = http_server(vec![oversized_chunk]);
        let client = TelegramClient::local_fixture(&url, Vec::new()).with_max_response_bytes(limit);
        let err = client.get_updates(None).await.unwrap_err();
        server.join().unwrap();
        assert!(matches!(
            err,
            TelegramError::ResponseTooLarge {
                method: "getUpdates",
                limit: 256,
                ..
            }
        ));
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
            raw_message: None,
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
