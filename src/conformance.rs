//! Replays the vectors that `lean/Vectors.lean` derives from the proved specifications.

use crate::{
    config::TelegramConfig,
    output::{OutputFormat, Response, render},
    protocol::RelayReply,
    serve::{claim_next_offset, reply_destination},
    telegram::telegram_message_id,
};
use serde_json::{Value, json};
use unicode_width::UnicodeWidthStr;

fn vectors(section: &str) -> Vec<Value> {
    let all: Value =
        serde_json::from_str(include_str!("../tests/fixtures/lean-vectors.json")).unwrap();
    let cases = all[section].as_array().unwrap().clone();
    assert!(!cases.is_empty());
    cases
}

fn string(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

#[test]
fn reply_destination_matches_lean() {
    for case in vectors("routing") {
        let reply = RelayReply {
            chat_id: string(&case["reply_chat"]),
            thread_id: string(&case["reply_thread"]),
            ..RelayReply::default()
        };
        let source = case["chat"].as_str().unwrap();
        let (chat, thread) = reply_destination(source, case["thread"].as_str(), &reply);
        assert_eq!(json!(chat), case["expected_chat"], "{case}");
        assert_eq!(json!(thread), case["expected_thread"], "{case}");
    }
}

#[test]
fn claim_next_offset_matches_lean() {
    for case in vectors("offsets") {
        let before = case["offset"].as_i64();
        let mut offset = before;
        let next = claim_next_offset(&mut offset, case["update_id"].as_i64().unwrap());
        assert_eq!(json!(next), case["expected"], "{case}");
        assert_eq!(offset, next.or(before), "{case}");
    }
}

#[test]
fn identifier_validation_matches_lean() {
    for case in vectors("tokens") {
        // An empty `token` means unset, which is an error as well.
        let config = TelegramConfig {
            token: string(&case["token"]),
            ..TelegramConfig::default()
        };
        assert_eq!(
            json!(config.resolve_token().is_ok()),
            case["expected"],
            "{case}"
        );
    }
    for case in vectors("ids") {
        let id = telegram_message_id(case["id"].as_str().unwrap(), "ID").ok();
        assert_eq!(json!(id), case["expected"], "{case}");
    }
}

#[test]
fn table_widths_match_lean() {
    for case in vectors("tables") {
        let text = |name: &str| "x".repeat(case[name].as_u64().unwrap() as usize);
        let mut row = serde_json::Map::new();
        row.insert(text("key"), Value::String(text("value")));
        let response = Response {
            value: Value::Object(row),
        };
        let rendered = render(&text("title"), response, OutputFormat::Table).unwrap();
        for line in rendered.lines() {
            assert_eq!(json!(line.width()), case["expected"], "{case}\n{rendered}");
        }
    }
}
