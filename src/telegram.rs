use crate::{
    config::{TelegramConfig, UpdateType},
    protocol::{ChatKind, ChatRef, MessageRef, PROTOCOL_VERSION, RelayEvent, SenderRef},
};
use anyhow::{Context, ensure};
use reqwest::{StatusCode, Url};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{fmt, time::Duration};
use tracing::warn;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const CHAT_ACTION_TIMEOUT: Duration = Duration::from_secs(10);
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
    update_types: Vec<UpdateType>,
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
        ensure!(
            !config.update_types.is_empty(),
            "telegram.update_types must not be empty"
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
            update_types: config.update_types.clone(),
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
            update_types: vec![UpdateType::Message],
            max_response_bytes: MAX_TELEGRAM_RESPONSE_BYTES,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_max_response_bytes(mut self, max_response_bytes: usize) -> Self {
        self.max_response_bytes = max_response_bytes;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_update_types(mut self, update_types: &[UpdateType]) -> Self {
        self.update_types = update_types.to_vec();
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
            "allowed_updates": self.update_types
        });
        if let Some(offset) = offset {
            payload["offset"] = json!(offset);
        }

        let timeout = Duration::from_secs(self.poll_timeout_seconds) + POLL_GRACE;
        let items: Vec<Value> = self.call("getUpdates", &payload, timeout).await?;
        Ok(items
            .into_iter()
            .filter_map(|item| decode_update_value(item, &self.update_types))
            .collect())
    }

    pub async fn acknowledge_offset(&self, offset: i64) -> TelegramResult<()> {
        let payload = json!({
            "offset": offset,
            "timeout": 0,
            "limit": 1,
            "allowed_updates": self.update_types
        });
        let _: Vec<Value> = self.call("getUpdates", &payload, POLL_GRACE).await?;
        Ok(())
    }

    /// Returns only the most recent pending update, making Telegram forget all earlier ones.
    pub async fn latest_update(&self) -> TelegramResult<Vec<TelegramUpdate>> {
        let payload = json!({
            "offset": -1,
            "timeout": 0,
            "limit": 1,
            "allowed_updates": self.update_types
        });
        let items: Vec<Value> = self.call("getUpdates", &payload, POLL_GRACE).await?;
        Ok(items
            .into_iter()
            .filter_map(|item| decode_update_value(item, &self.update_types))
            .collect())
    }

    pub async fn send_message(&self, message: &OutgoingMessage<'_>) -> TelegramResult<Value> {
        let payload = message.payload()?;
        self.call("sendMessage", &payload, REQUEST_TIMEOUT).await
    }

    pub async fn send_typing(&self, chat_id: &str, thread_id: Option<&str>) -> TelegramResult<()> {
        let mut payload = json!({ "chat_id": chat_id, "action": "typing" });
        if let Some(id) = thread_id {
            payload["message_thread_id"] = json!(telegram_message_id(id, "thread ID")?);
        }
        let _: Value = self
            .call("sendChatAction", &payload, CHAT_ACTION_TIMEOUT)
            .await?;
        Ok(())
    }

    pub async fn get_me(&self) -> TelegramResult<TelegramBot> {
        self.call("getMe", &json!({}), REQUEST_TIMEOUT).await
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

pub(crate) fn telegram_message_id(id: &str, label: &str) -> TelegramResult<i64> {
    id.parse::<i64>()
        .ok()
        .filter(|&number| number > 0)
        .ok_or_else(|| {
            TelegramError::InvalidInput(format!("Telegram {label} must be a positive integer"))
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, clap::ValueEnum)]
pub enum ParseMode {
    #[value(name = "HTML")]
    #[serde(rename = "HTML")]
    Html,
    #[value(name = "MarkdownV2")]
    MarkdownV2,
    #[value(name = "Markdown")]
    Markdown,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct OutgoingMessage<'a> {
    pub chat_id: &'a str,
    pub thread_id: Option<&'a str>,
    pub text: &'a str,
    pub reply_to_message_id: Option<&'a str>,
    pub parse_mode: Option<ParseMode>,
    pub disable_notification: bool,
}

impl OutgoingMessage<'_> {
    fn payload(&self) -> TelegramResult<Value> {
        if self.chat_id.trim().is_empty() {
            return Err(TelegramError::InvalidInput(
                "Telegram chat ID must not be empty".to_owned(),
            ));
        }
        if self.text.trim().is_empty() {
            return Err(TelegramError::InvalidInput(
                "Telegram message text must not be empty".to_owned(),
            ));
        }
        // Telegram applies the limit after parsing markup, so only plain text is checked locally.
        let utf16_len = self.text.encode_utf16().count();
        if self.parse_mode.is_none() && utf16_len > MAX_MESSAGE_UTF16_UNITS {
            return Err(TelegramError::InvalidInput(format!(
                "Telegram message text length ({utf16_len} UTF-16 code units) exceeds {MAX_MESSAGE_UTF16_UNITS}"
            )));
        }

        let mut payload = json!({ "chat_id": self.chat_id, "text": self.text });
        if let Some(id) = self.thread_id {
            payload["message_thread_id"] = json!(telegram_message_id(id, "thread ID")?);
        }
        if let Some(id) = self.reply_to_message_id {
            payload["reply_parameters"] =
                json!({ "message_id": telegram_message_id(id, "reply message ID")? });
        }
        if let Some(mode) = self.parse_mode {
            payload["parse_mode"] = json!(mode);
        }
        if self.disable_notification {
            payload["disable_notification"] = json!(true);
        }
        Ok(payload)
    }
}

/// Splits `text` into chunks of at most `limit` UTF-16 code units, preferring the last newline and
/// then the last whitespace in each window. The separator at a cut is dropped, and so are
/// whitespace-only chunks, which Telegram rejects.
pub fn split_message(text: &str, limit: usize) -> Vec<&str> {
    let mut chunks = Vec::new();
    let mut rest = text;
    loop {
        let mut units = 0;
        let mut hard = None;
        let mut newline = None;
        let mut space = None;
        for (index, ch) in rest.char_indices() {
            // A separator directly after a full window still allows a clean cut.
            if index > 0 && ch == '\n' {
                newline = Some(index);
            } else if index > 0 && ch.is_whitespace() {
                space = Some(index);
            }
            units += ch.len_utf16();
            if units > limit {
                hard = Some(index.max(if index == 0 { ch.len_utf8() } else { 0 }));
                break;
            }
        }
        let (chunk, tail) = match hard {
            None => (rest, ""),
            Some(hard) => match newline.or(space) {
                Some(cut) => {
                    let separator = rest[cut..].chars().next().map_or(0, char::len_utf8);
                    (&rest[..cut], &rest[cut + separator..])
                }
                None => rest.split_at(hard),
            },
        };
        if !chunk.trim().is_empty() {
            chunks.push(chunk);
        }
        if tail.is_empty() {
            return chunks;
        }
        rest = tail;
    }
}

/// Bot account returned by `getMe`.
#[derive(Debug, Clone, Deserialize)]
pub struct TelegramBot {
    pub id: i64,
    pub first_name: String,
    pub username: Option<String>,
    #[serde(default)]
    pub can_join_groups: bool,
    #[serde(default)]
    pub can_read_all_group_messages: bool,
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

fn decode_update_value(mut item: Value, update_types: &[UpdateType]) -> Option<TelegramUpdate> {
    let Some(update_id) = item.get("update_id").and_then(Value::as_i64) else {
        warn!("ignoring malformed Telegram update without valid integer update_id");
        return None;
    };

    let content = update_types.iter().find_map(|&update_type| {
        let raw = item.as_object_mut()?.remove(update_type.as_str())?;
        (!raw.is_null()).then_some((update_type, raw))
    });
    let content = content.and_then(|(update_type, raw)| {
        match serde_json::from_value::<TelegramMessage>(raw.clone()) {
            Ok(message) => Some(UpdateContent {
                update_type,
                message,
                raw,
            }),
            Err(_) => {
                warn!(update_id, "skipping malformed Telegram message update");
                None
            }
        }
    });
    Some(TelegramUpdate { update_id, content })
}

#[derive(Debug, Clone)]
pub struct TelegramUpdate {
    pub update_id: i64,
    content: Option<UpdateContent>,
}

#[derive(Debug, Clone)]
struct UpdateContent {
    update_type: UpdateType,
    message: TelegramMessage,
    raw: Value,
}

impl TelegramUpdate {
    #[cfg(test)]
    pub(crate) fn fixture(update: Value) -> Self {
        decode_update_value(update, &UpdateType::ALL).unwrap()
    }

    pub fn into_relay_event(self) -> Option<RelayEvent> {
        let update_id = self.update_id;
        let UpdateContent {
            update_type,
            message,
            raw,
        } = self.content?;
        let chat = message.chat;
        let mut id = format!("telegram:{}:{}", chat.id, message.message_id);
        if update_type.is_edit() {
            // One message can be edited repeatedly; the update ID keeps each edit distinct.
            id.push_str(&format!(":edit:{update_id}"));
        }

        Some(RelayEvent {
            version: PROTOCOL_VERSION,
            id,
            platform: "telegram".to_owned(),
            update_id: update_id.to_string(),
            update_type,
            chat: ChatRef {
                id: chat.id.to_string(),
                kind: chat.kind(),
                title: chat.title,
                username: chat.username,
                thread_id: message.message_thread_id.map(|id| id.to_string()),
            },
            sender: message.from.map(|from| SenderRef {
                id: from.id.to_string(),
                display_name: from.display_name(),
                username: from.username,
                is_bot: from.is_bot.unwrap_or(false),
            }),
            message: MessageRef {
                id: message.message_id.to_string(),
                text: message.text.or(message.caption),
                timestamp: Some(message.edit_date.unwrap_or(message.date)),
            },
            raw,
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct TelegramMessage {
    pub message_id: i64,
    pub message_thread_id: Option<i64>,
    pub from: Option<TelegramUser>,
    pub date: i64,
    pub edit_date: Option<i64>,
    pub chat: TelegramChat,
    pub text: Option<String>,
    pub caption: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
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

#[derive(Debug, Clone, Deserialize)]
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

    fn send_message_payload(
        chat_id: &str,
        thread_id: Option<&str>,
        text: &str,
        reply_to_message_id: Option<&str>,
    ) -> TelegramResult<Value> {
        OutgoingMessage {
            chat_id,
            thread_id,
            text,
            reply_to_message_id,
            ..OutgoingMessage::default()
        }
        .payload()
    }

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
        assert!(updates[1].content.is_none());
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
    fn adds_parse_mode_and_notification_options() {
        let long = "a".repeat(MAX_MESSAGE_UTF16_UNITS + 1);
        for (mode, name) in [
            (ParseMode::Html, "HTML"),
            (ParseMode::MarkdownV2, "MarkdownV2"),
            (ParseMode::Markdown, "Markdown"),
        ] {
            let payload = OutgoingMessage {
                chat_id: "1",
                text: &long,
                parse_mode: Some(mode),
                disable_notification: true,
                ..OutgoingMessage::default()
            }
            .payload()
            .unwrap();
            assert_eq!(payload["parse_mode"], name);
            assert_eq!(payload["disable_notification"], true);
        }
    }

    #[test]
    fn splits_at_newlines_then_whitespace_then_character_boundaries() {
        for (text, limit, expected) in [
            ("short", 5, vec!["short"]),
            ("ab cd\nef gh", 9, vec!["ab cd", "ef gh"]),
            ("abcde\nfgh", 5, vec!["abcde", "fgh"]),
            ("ab cd ef", 6, vec!["ab cd", "ef"]),
            ("abcdefgh", 3, vec!["abc", "def", "gh"]),
            ("a\n  indented", 10, vec!["a", "  indented"]),
            ("a🦀🦀", 4, vec!["a🦀", "🦀"]),
            ("🦀🦀", 1, vec!["🦀", "🦀"]),
            ("abc\n\n\n\n\ndef", 3, vec!["abc", "def"]),
            ("     ", 2, vec![]),
        ] {
            assert_eq!(split_message(text, limit), expected, "{text:?}");
        }
    }

    fn decode(update: Value) -> Option<RelayEvent> {
        decode_update_value(update, &UpdateType::ALL)
            .unwrap()
            .into_relay_event()
    }

    #[test]
    fn converts_updates_to_versioned_events_with_unique_ids() {
        let message = json!({
            "message_id": 42,
            "message_thread_id": 56,
            "from": {
                "id": 100, "is_bot": true,
                "first_name": "Ada", "last_name": "Lovelace", "username": "ada"
            },
            "date": 1_787_518_050,
            "chat": {"id": -1001, "type": "supergroup", "username": "eng"},
            "text": "hello"
        });
        let event = decode(json!({"update_id": 7, "message": message})).unwrap();
        assert_eq!(event.version, 1);
        assert_eq!(event.id, "telegram:-1001:42");
        assert_eq!(event.update_id, "7");
        assert_eq!(event.update_type, UpdateType::Message);
        assert_eq!(event.chat.id, "-1001");
        assert_eq!(event.chat.kind, ChatKind::Supergroup);
        assert_eq!(event.chat.title, None);
        assert_eq!(event.chat.username.as_deref(), Some("eng"));
        assert_eq!(event.chat.thread_id.as_deref(), Some("56"));
        let sender = event.sender.unwrap();
        assert_eq!(sender.display_name.as_deref(), Some("Ada Lovelace"));
        assert!(sender.is_bot);
        assert_eq!(event.message.text.as_deref(), Some("hello"));

        let mut edited = message.clone();
        edited["edit_date"] = json!(1_787_518_099);
        let edit = decode(json!({"update_id": 8, "edited_message": edited})).unwrap();
        assert_eq!(edit.id, "telegram:-1001:42:edit:8");
        assert_eq!(edit.update_type, UpdateType::EditedMessage);
        assert_eq!(edit.message.timestamp, Some(1_787_518_099));

        let post = decode(json!({"update_id": 9, "channel_post": {
            "message_id": 1, "date": 1, "chat": {"id": -5, "type": "channel", "title": "News"}
        }}))
        .unwrap();
        assert_eq!(post.update_type, UpdateType::ChannelPost);
        assert_eq!(post.chat.title.as_deref(), Some("News"));
        assert!(post.sender.is_none());
    }

    #[tokio::test]
    async fn requests_configured_update_types_and_ignores_others() {
        let body = json!({"ok": true, "result": [
            {"update_id": 1, "message": {"message_id": 1, "date": 1, "chat": {"id": 1, "type": "private"}}}
        ]});
        let (url, server) = http_server(vec![response("200 OK", &body.to_string())]);
        let client = TelegramClient::local_fixture(&url, Vec::new())
            .with_update_types(&[UpdateType::ChannelPost]);
        let updates = client.latest_update().await.unwrap();
        assert!(updates[0].content.is_none());
        let requests = server.join().unwrap();
        assert_eq!(requests[0].1["allowed_updates"], json!(["channel_post"]));
        assert_eq!(requests[0].1["offset"], -1);
    }

    #[tokio::test]
    async fn get_me_decodes_the_bot_account() {
        let (url, server) = http_server(vec![response(
            "200 OK",
            r#"{"ok":true,"result":{"id":5,"is_bot":true,"first_name":"Relay","username":"relay_bot","can_join_groups":true}}"#,
        )]);
        let bot = TelegramClient::local_fixture(&url, Vec::new())
            .get_me()
            .await
            .unwrap();
        assert_eq!(server.join().unwrap()[0].0, "/getMe");
        assert_eq!((bot.id, bot.first_name.as_str()), (5, "Relay"));
        assert_eq!(bot.username.as_deref(), Some("relay_bot"));
        assert!(bot.can_join_groups && !bot.can_read_all_group_messages);
    }

    mod pbt {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            #![proptest_config(ProptestConfig {
                cases: 256,
                failure_persistence: None,
                .. ProptestConfig::default()
            })]

            #[test]
            fn split_message_bounds_chunks_and_keeps_all_visible_text(
                text in "[a-c \n🦀]{0,80}",
                limit in 2usize..20,
            ) {
                let chunks = split_message(&text, limit);
                for chunk in &chunks {
                    prop_assert!(chunk.encode_utf16().count() <= limit);
                    prop_assert!(!chunk.trim().is_empty());
                }
                let visible = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();
                prop_assert_eq!(visible(&chunks.concat()), visible(&text));
            }
        }
    }
}
