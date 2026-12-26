use crate::{
    config::UpdateType,
    protocol::{
        ChatKind, ChatRef, MessageRef, PROTOCOL_VERSION, RelayEvent, RelayReply, SenderRef,
    },
    telegram::split_message,
    webhook::{Frontend, Incoming, hex, timestamp},
};
use anyhow::{Context, Result, ensure};
use aws_lc_rs::signature::{ED25519, UnparsedPublicKey};
use reqwest::{Client, header::HeaderMap};
use serde_json::{Value, json};

pub struct Discord {
    key: [u8; 32],
    base: String,
}

impl Discord {
    pub fn new(key: &str) -> Result<Self> {
        Ok(Self {
            key: hex(key).context("discord.public_key must contain 64 hex digits")?,
            base: "https://discord.com/api/v10/".into(),
        })
    }
    #[cfg(test)]
    pub fn local_fixture(key: &str, base: String) -> Self {
        Self {
            base,
            ..Self::new(key).unwrap()
        }
    }
}

fn snowflake(value: &Value) -> Option<&str> {
    let id = value.as_str()?;
    (id.len() <= 20 && id.bytes().all(|b| b.is_ascii_digit()) && id.parse::<u64>().ok()? > 0)
        .then_some(id)
}

impl Frontend for Discord {
    // Keep the interaction webhook URL separate from the backend event.
    type Route = String;
    fn verify(&self, headers: &HeaderMap, body: &[u8]) -> Option<()> {
        let ts = timestamp(headers, "x-signature-timestamp")?;
        let sig = hex::<64>(headers.get("x-signature-ed25519")?.to_str().ok()?)?;
        UnparsedPublicKey::new(&ED25519, self.key)
            .verify(&[ts.as_bytes(), body].concat(), &sig)
            .ok()
    }

    fn decode(&self, mut raw: Value) -> Option<Incoming<String>> {
        if raw["type"] == 1 {
            return Some(Incoming {
                ack: json!({"type":1}),
                delivery: None,
            });
        }
        if raw["type"] != 2 {
            return None;
        }
        let token = raw.as_object_mut()?.remove("token")?;
        let token = token.as_str()?;
        if token.is_empty()
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
            || matches!(token, "." | "..")
        {
            return None;
        }
        let route = format!(
            "{}webhooks/{}/{token}",
            self.base,
            snowflake(&raw["application_id"])?
        );
        let id = snowflake(&raw["id"])?;
        let channel = snowflake(&raw["channel_id"])?;
        let user = raw.pointer("/member/user").unwrap_or(&raw["user"]);
        let (kind, chat, thread) = match raw["channel"]["type"].as_u64() {
            Some(10..=12) => (
                ChatKind::Channel,
                snowflake(&raw["channel"]["parent_id"]).unwrap_or(channel),
                Some(channel.into()),
            ),
            Some(1) => (ChatKind::Dm, channel, None),
            Some(3) => (ChatKind::Group, channel, None),
            _ => (ChatKind::Channel, channel, None),
        };
        let data = &raw["data"];
        let text = data["options"]
            .as_array()
            .and_then(|opts| opts.iter().find(|o| o["name"] == "text"))
            .and_then(|o| o["value"].as_str())
            .or_else(|| data["name"].as_str())?;
        let event = RelayEvent {
            version: PROTOCOL_VERSION,
            platform: "discord".into(),
            id: format!("discord:{id}"),
            update_id: id.into(),
            update_type: UpdateType::Message,
            chat: ChatRef {
                id: chat.into(),
                kind,
                title: None,
                username: None,
                thread_id: thread,
            },
            sender: Some(SenderRef {
                id: snowflake(&user["id"])?.into(),
                username: user["username"].as_str().map(str::to_owned),
                display_name: user["global_name"].as_str().map(str::to_owned),
                is_bot: false,
            }),
            message: MessageRef {
                id: id.into(),
                text: Some(text.into()),
                timestamp: Some(
                    ((id.parse::<u64>().ok()? >> 22) as i64 + 1_420_070_400_000) / 1000,
                ),
            },
            raw,
        };
        Some(Incoming {
            ack: json!({"type":5}),
            delivery: Some((event, route)),
        })
    }

    async fn send(
        &self,
        client: &Client,
        route: String,
        event: &RelayEvent,
        replies: Vec<RelayReply>,
    ) -> Result<()> {
        // Interaction webhooks are scoped to the originating channel or thread.
        let original = format!("{route}/messages/@original");
        let mut first = true;
        for reply in replies {
            if reply.thread_id.is_some() && reply.thread_id != event.chat.thread_id {
                continue;
            }
            for chunk in split_message(&reply.text, 2000) {
                let request = if first {
                    client.patch(&original)
                } else {
                    client.post(&route)
                };
                execute(request.json(&json!({"content":chunk,"allowed_mentions":{"parse":[]}})))
                    .await?;
                first = false;
            }
        }
        if first {
            execute(client.delete(original)).await?;
        }
        Ok(())
    }
}

async fn execute(request: reqwest::RequestBuilder) -> Result<()> {
    let response = request
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("Discord request failed"))?;
    ensure!(
        response.status().is_success(),
        "Discord HTTP error {}",
        response.status()
    );
    Ok(())
}
