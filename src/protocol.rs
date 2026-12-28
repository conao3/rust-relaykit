use crate::config::UpdateType;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

/// Version of the event and reply JSON contract described by `schemas/`.
pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ChatKind {
    Dm,
    Group,
    Supergroup,
    Channel,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatRef {
    pub id: String,
    pub kind: ChatKind,
    pub title: Option<String>,
    pub username: Option<String>,
    pub thread_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SenderRef {
    pub id: String,
    pub username: Option<String>,
    pub display_name: Option<String>,
    pub is_bot: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MessageRef {
    pub id: String,
    pub text: Option<String>,
    pub timestamp: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayEvent {
    pub version: u32,
    pub id: String,
    pub platform: String,
    pub update_id: String,
    pub update_type: UpdateType,
    pub chat: ChatRef,
    pub sender: Option<SenderRef>,
    pub message: MessageRef,
    pub raw: Value,
}

#[derive(Debug, Clone, Deserialize, Default, PartialEq, Eq)]
pub struct RelayReplyBatch {
    pub version: Option<u32>,
    #[serde(default)]
    pub messages: Vec<RelayReply>,
}

#[derive(Debug, Clone, Deserialize, Default, PartialEq, Eq)]
pub struct RelayReply {
    pub text: String,
    #[serde(default, deserialize_with = "optional_id")]
    pub chat_id: Option<String>,
    #[serde(default, deserialize_with = "optional_id")]
    pub thread_id: Option<String>,
    #[serde(default, deserialize_with = "optional_id")]
    pub reply_to_message_id: Option<String>,
}

/// Accepts an identifier as a JSON string or integer and normalizes it to a string.
fn optional_id<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged, expecting = "expected a string or 64-bit integer identifier")]
    enum Id {
        Text(String),
        Integer(i64),
    }
    Ok(Option::<Id>::deserialize(deserializer)?.map(|id| match id {
        Id::Text(id) => id,
        Id::Integer(id) => id.to_string(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema(text: &str) -> jsonschema::Validator {
        jsonschema::draft202012::new(&serde_json::from_str(text).unwrap()).unwrap()
    }

    /// Returns the `json` code blocks of the protocol guide: the event, then the reply.
    fn protocol_examples() -> Vec<Value> {
        include_str!("../docs/protocol.md")
            .split_once("## Backend event protocol")
            .unwrap()
            .1
            .split("```json\n")
            .skip(1)
            .map(|block| serde_json::from_str(block.split_once("```").unwrap().0).unwrap())
            .collect()
    }

    #[test]
    fn event_schema_accepts_serialized_events() {
        let validator = schema(include_str!("../schemas/relay-event.v1.schema.json"));
        for (update_type, extra) in [
            (
                "message",
                json!({"text": "hi", "from": {"id": 2, "is_bot": false}}),
            ),
            (
                "edited_message",
                json!({"edit_date": 2, "message_thread_id": 3}),
            ),
            ("channel_post", json!({"caption": "photo"})),
            ("edited_channel_post", json!({"edit_date": 2})),
        ] {
            let mut message = json!({
                "message_id": 1, "date": 1, "chat": {"id": -5, "type": "channel"}
            });
            message
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let update = json!({"update_id": 9, update_type: message});
            let event = crate::telegram::TelegramUpdate::fixture(update)
                .into_relay_event()
                .unwrap();
            let event = serde_json::to_value(event).unwrap();
            assert!(validator.is_valid(&event), "{event}");
        }
        assert!(!validator.is_valid(&json!({"version": 2})));
    }

    #[test]
    fn reply_schema_agrees_with_the_decoder() {
        let validator = schema(include_str!("../schemas/relay-reply.v1.schema.json"));
        for (reply, valid) in [
            (json!({}), true),
            (json!({"version": 1, "messages": []}), true),
            (
                json!({"messages": [{"text": "a", "chat_id": -5, "thread_id": "3"}]}),
                true,
            ),
            (
                json!({"messages": [{"text": "a", "reply_to_message_id": null}]}),
                true,
            ),
            (json!({"messages": [{"text": "a", "chat_id": 5.5}]}), false),
            (json!({"messages": [{"chat_id": 5}]}), false),
            (json!({"messages": {}}), false),
        ] {
            assert_eq!(validator.is_valid(&reply), valid, "{reply}");
            let decoded = serde_json::from_value::<RelayReplyBatch>(reply.clone());
            assert_eq!(decoded.is_ok(), valid, "{reply}");
        }
    }

    #[test]
    fn protocol_examples_match_the_schemas() {
        let examples = protocol_examples();
        assert_eq!(examples.len(), 2);
        let event = schema(include_str!("../schemas/relay-event.v1.schema.json"));
        let reply = schema(include_str!("../schemas/relay-reply.v1.schema.json"));
        assert!(event.is_valid(&examples[0]));
        assert!(reply.is_valid(&examples[1]));
    }

    #[test]
    fn reply_identifiers_accept_strings_and_integers_only() {
        let batch: RelayReplyBatch = serde_json::from_value(json!({"messages": [
            {"text": "a", "chat_id": -1001, "thread_id": 20, "reply_to_message_id": "7"},
            {"text": "b", "chat_id": null}
        ]}))
        .unwrap();
        assert_eq!(batch.messages[0].chat_id.as_deref(), Some("-1001"));
        assert_eq!(batch.messages[0].thread_id.as_deref(), Some("20"));
        assert_eq!(batch.messages[0].reply_to_message_id.as_deref(), Some("7"));
        assert_eq!(batch.messages[1].chat_id, None);
        for bad in [json!(1.5), json!(true), json!([1]), json!({"id": 1})] {
            let reply = json!({"messages": [{"text": "a", "chat_id": bad}]});
            assert!(serde_json::from_value::<RelayReplyBatch>(reply).is_err());
        }
    }
}
