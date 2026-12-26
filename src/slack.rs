use crate::{
    config::{SlackConfig, UpdateType, resolve_env},
    protocol::{
        ChatKind, ChatRef, MessageRef, PROTOCOL_VERSION, RelayEvent, RelayReply, SenderRef,
    },
    webhook::{Frontend, Incoming, hex, timestamp},
};
use anyhow::{Context, Result, ensure};
use aws_lc_rs::hmac;
use reqwest::{
    Client, StatusCode,
    header::{AUTHORIZATION, HeaderMap, HeaderValue, RETRY_AFTER},
};
use serde_json::{Value, json};
use std::time::Duration;

pub struct Slack {
    key: hmac::Key,
    auth: HeaderValue,
    endpoint: String,
}

impl Slack {
    pub fn new(config: &SlackConfig) -> Result<Self> {
        let secret = resolve_env("slack.signing_secret_env", &config.signing_secret_env)?;
        let token = resolve_env("slack.token_env", &config.token_env)?;
        Self::with_credentials(&secret, &token)
    }

    fn with_credentials(secret: &str, token: &str) -> Result<Self> {
        ensure!(
            !secret.trim().is_empty() && !token.trim().is_empty(),
            "empty Slack credential"
        );
        let mut auth = HeaderValue::from_str(&format!("Bearer {token}"))
            .ok()
            .context("invalid Slack token")?;
        auth.set_sensitive(true);
        Ok(Self {
            key: hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes()),
            auth,
            endpoint: "https://slack.com/api/chat.postMessage".into(),
        })
    }

    #[cfg(test)]
    pub fn local_fixture(url: String) -> Self {
        Self {
            endpoint: format!("{url}chat.postMessage"),
            ..Self::with_credentials("secret", "test-token").unwrap()
        }
    }

    async fn post(&self, client: &Client, body: &Value) -> Result<()> {
        for attempt in 0..=2 {
            let mut response = client
                .post(&self.endpoint)
                .header(AUTHORIZATION, self.auth.clone())
                .json(body)
                .send()
                .await
                .map_err(|_| anyhow::anyhow!("Slack request failed"))?;
            if response.status() == StatusCode::TOO_MANY_REQUESTS && attempt < 2 {
                let seconds = response
                    .headers()
                    .get(RETRY_AFTER)
                    .and_then(|h| h.to_str().ok()?.parse::<u64>().ok())
                    .filter(|&n| n <= 60)
                    .context("missing or unsupported Slack Retry-After")?;
                drop(response);
                tokio::time::sleep(Duration::from_secs(seconds)).await;
                continue;
            }
            ensure!(
                response.status().is_success(),
                "Slack HTTP error {}",
                response.status()
            );
            let mut bytes = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|_| anyhow::anyhow!("Slack response failed"))?
            {
                ensure!(
                    bytes.len() + chunk.len() <= 1024 * 1024,
                    "oversized Slack response"
                );
                bytes.extend_from_slice(&chunk);
            }
            let result: Value = serde_json::from_slice(&bytes)
                .ok()
                .context("invalid Slack response")?;
            ensure!(result["ok"] == true, "Slack rejected message");
            return Ok(());
        }
        unreachable!()
    }
}

fn seconds(ts: &str) -> Option<i64> {
    let (s, f) = ts.split_once('.')?;
    if f.len() != 6
        || !f.bytes().all(|b| b.is_ascii_digit())
        || !s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    s.parse().ok()
}

impl Frontend for Slack {
    type Route = ();
    fn verify(&self, headers: &HeaderMap, body: &[u8]) -> Option<()> {
        let ts = timestamp(headers, "x-slack-request-timestamp")?;
        let sig = hex::<32>(
            headers
                .get("x-slack-signature")?
                .to_str()
                .ok()?
                .strip_prefix("v0=")?,
        )?;
        let data = [format!("v0:{ts}:").as_bytes(), body].concat();
        hmac::verify(&self.key, &data, &sig).ok()
    }

    fn decode(&self, mut payload: Value) -> Option<Incoming<()>> {
        if payload["type"] == "url_verification" {
            return Some(Incoming {
                ack: json!({"challenge":payload["challenge"].as_str()?}),
                delivery: None,
            });
        }
        let raw = payload.as_object_mut()?.remove("event").unwrap_or_default();
        if payload["type"] != "event_callback"
            || raw["type"] != "message"
            || !raw["bot_id"].is_null()
            || !raw["subtype"].is_null()
            || !raw["bot_profile"].is_null()
        {
            return Some(Incoming {
                ack: json!({}),
                delivery: None,
            });
        }
        let update_id = payload["event_id"].as_str()?;
        if update_id.is_empty()
            || update_id.len() > 128
            || !update_id.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            return None;
        }
        let ts = raw["ts"].as_str()?;
        let thread_id = raw["thread_ts"].as_str();
        if let Some(id) = thread_id {
            seconds(id)?;
        }
        let event = RelayEvent {
            version: PROTOCOL_VERSION,
            platform: "slack".into(),
            id: format!("slack:{update_id}"),
            update_id: update_id.into(),
            update_type: UpdateType::Message,
            chat: ChatRef {
                id: raw["channel"].as_str()?.into(),
                kind: match raw["channel_type"].as_str() {
                    Some("im") => ChatKind::Dm,
                    Some("mpim" | "group") => ChatKind::Group,
                    _ => ChatKind::Channel,
                },
                title: None,
                username: None,
                thread_id: thread_id.map(str::to_owned),
            },
            sender: Some(SenderRef {
                id: raw["user"].as_str()?.into(),
                username: None,
                display_name: None,
                is_bot: false,
            }),
            message: MessageRef {
                id: ts.into(),
                text: raw["text"].as_str().map(str::to_owned),
                timestamp: Some(seconds(ts)?),
            },
            raw,
        };
        Some(Incoming {
            ack: json!({}),
            delivery: Some((event, ())),
        })
    }

    async fn send(
        &self,
        client: &Client,
        (): (),
        event: &RelayEvent,
        replies: Vec<RelayReply>,
    ) -> Result<()> {
        for reply in replies {
            let mut body = json!({"channel":event.chat.id,"text":reply.text});
            if let Some(ts) = reply
                .thread_id
                .as_ref()
                .or(event.chat.thread_id.as_ref())
                .or(reply.reply_to_message_id.as_ref())
            {
                ensure!(seconds(ts).is_some(), "invalid Slack thread timestamp");
                body["thread_ts"] = json!(ts);
            }
            self.post(client, &body).await?;
        }
        Ok(())
    }
}
