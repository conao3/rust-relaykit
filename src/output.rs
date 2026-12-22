use clap::ValueEnum;
use serde_json::Value;
use unicode_width::UnicodeWidthStr;

use crate::error::{Result, other};

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    Json,
    Text,
    Table,
}

pub struct Response {
    pub value: Value,
}

pub fn render(title: &str, response: Response, format: OutputFormat) -> Result<String> {
    let value = response.value;
    Ok(match format {
        OutputFormat::Json => {
            let mut out =
                serde_json::to_string_pretty(&value).map_err(|error| other(error.to_string()))?;
            out.push('\n');
            out
        }
        OutputFormat::Text => {
            let mut out = String::new();
            text(&value, None, &mut out);
            out
        }
        OutputFormat::Table => {
            let mut out = String::new();
            table(title, &value, &mut out);
            out
        }
    })
}

fn scalar(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::String(string) => string.clone(),
        other => other.to_string(),
    }
}

fn is_scalar(value: &Value) -> bool {
    !matches!(value, Value::Array(_) | Value::Object(_))
}

fn strip_ansi_csi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            while let Some(&next) = chars.peek() {
                chars.next();
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

fn sanitize_tsv(value: &str) -> String {
    strip_ansi_csi(value)
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                ch
            }
        })
        .collect()
}

fn sanitize_inline(value: &str) -> String {
    let stripped = strip_ansi_csi(value);
    let mut out = String::with_capacity(stripped.len());
    for ch in stripped.chars() {
        if ch == '\t' {
            out.push_str("    ");
        } else if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

fn line(label: Option<&str>, values: Vec<String>, out: &mut String) {
    let mut fields = Vec::new();
    if let Some(label) = label {
        fields.push(sanitize_tsv(&label.to_uppercase()));
    }
    fields.extend(values.into_iter().map(|value| sanitize_tsv(&value)));
    out.push_str(&fields.join("\t"));
    out.push('\n');
}

fn text(value: &Value, label: Option<&str>, out: &mut String) {
    match value {
        Value::Object(map) => {
            let scalars: Vec<String> = map
                .values()
                .filter(|value| is_scalar(value))
                .map(scalar)
                .collect();
            if !scalars.is_empty() {
                line(label, scalars, out);
            }
            for (key, value) in map.iter().filter(|(_, value)| !is_scalar(value)) {
                text(value, Some(key), out);
            }
        }
        Value::Array(items) if items.iter().all(is_scalar) => {
            if !items.is_empty() {
                line(label, items.iter().map(scalar).collect(), out);
            }
        }
        Value::Array(items) => {
            for item in items {
                text(item, label, out);
            }
        }
        value => line(label, vec![scalar(value)], out),
    }
}

fn cell_lines(value: &Value) -> Vec<String> {
    let rendered = match value {
        Value::Array(items) => items.iter().map(scalar).collect::<Vec<_>>().join("\n"),
        value => scalar(value),
    };
    let normalized = rendered.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<String> = normalized.lines().map(sanitize_inline).collect();
    if lines.is_empty() {
        vec![String::new()]
    } else {
        lines
    }
}

fn pad(value: &str, width: usize) -> String {
    format!("{value}{}", " ".repeat(width.saturating_sub(value.width())))
}

fn table(title: &str, value: &Value, out: &mut String) {
    let title = sanitize_inline(title);
    match value {
        Value::Object(map) => {
            let rows: Vec<(String, Vec<String>)> = map
                .iter()
                .filter(|(_, value)| {
                    is_scalar(value)
                        || matches!(value, Value::Array(items) if items.iter().all(is_scalar))
                })
                .map(|(key, value)| (sanitize_inline(key), cell_lines(value)))
                .collect();
            let key_width = rows.iter().map(|(key, _)| key.width()).max().unwrap_or(0);
            let value_width = rows
                .iter()
                .flat_map(|(_, lines)| lines.iter().map(|line| line.width()))
                .max()
                .unwrap_or(0);
            let inner = (key_width + value_width + 5).max(title.width() + 2);
            let value_width = inner - key_width - 5;
            out.push_str(&format!("{}\n", "-".repeat(inner + 2)));
            let left = (inner - title.width()) / 2;
            out.push_str(&format!(
                "|{}{}{}|\n",
                " ".repeat(left),
                title,
                " ".repeat(inner - title.width() - left)
            ));
            if rows.is_empty() {
                out.push_str(&format!("+{}+\n", "-".repeat(inner)));
            } else {
                let border = format!(
                    "+{}+{}+\n",
                    "-".repeat(key_width + 2),
                    "-".repeat(value_width + 2)
                );
                out.push_str(&border);
                for (key, lines) in &rows {
                    for (index, line) in lines.iter().enumerate() {
                        let key = if index == 0 { key.as_str() } else { "" };
                        out.push_str(&format!(
                            "| {} | {} |\n",
                            pad(key, key_width),
                            pad(line, value_width)
                        ));
                    }
                }
                out.push_str(&border);
            }
            for (key, value) in map.iter().filter(|(_, value)| match value {
                Value::Object(_) => true,
                Value::Array(items) => !items.iter().all(is_scalar),
                _ => false,
            }) {
                table(key, value, out);
            }
        }
        Value::Array(items) if !items.iter().all(is_scalar) => {
            for item in items {
                table(&title, item, out);
            }
        }
        value => {
            let lines = cell_lines(value);
            let width = lines
                .iter()
                .map(|line| line.width())
                .max()
                .unwrap_or(0)
                .max(title.width());
            out.push_str(&format!("{}\n", "-".repeat(width + 4)));
            out.push_str(&format!("| {} |\n", pad(&title, width)));
            out.push_str(&format!("+{}+\n", "-".repeat(width + 2)));
            for line in lines {
                out.push_str(&format!("| {} |\n", pad(&line, width)));
            }
            out.push_str(&format!("+{}+\n", "-".repeat(width + 2)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn text_puts_scalars_on_one_line_and_lists_under_their_key() {
        let value = json!({
            "Channel": "email",
            "Sealed": false,
            "Attachments": [{"Path": "a.pdf", "Bytes": 3}],
            "To": ["a@example.com", "b@example.com"],
        });
        let mut out = String::new();
        text(&value, None, &mut out);
        assert_eq!(
            out,
            "email\tFalse\nATTACHMENTS\ta.pdf\t3\nTO\ta@example.com\tb@example.com\n"
        );
    }

    #[test]
    fn table_aligns_wide_characters() {
        let mut out = String::new();
        table("Review", &json!({"Body": "本文\nab"}), &mut out);
        let widths: Vec<usize> = out.lines().map(UnicodeWidthStr::width).collect();
        assert!(widths.windows(2).all(|pair| pair[0] == pair[1]), "{out}");
    }

    #[test]
    fn table_closes_empty_and_nested_objects_and_sanitizes_controls() {
        let empty = render("Empty", Response { value: json!({}) }, OutputFormat::Table).unwrap();
        let empty_lines: Vec<&str> = empty.lines().collect();
        assert_eq!(empty_lines.len(), 3, "{empty}");
        assert!(empty_lines[2].starts_with('+') && empty_lines[2].ends_with('+'));
        let empty_widths: Vec<usize> = empty_lines.iter().map(|l| l.width()).collect();
        assert!(empty_widths.windows(2).all(|pair| pair[0] == pair[1]));

        let nested = render(
            "ValidateConfig",
            Response {
                value: json!({"Nested": {"K": "V"}}),
            },
            OutputFormat::Table,
        )
        .unwrap();
        let nested_lines: Vec<&str> = nested.lines().collect();
        assert_eq!(nested_lines.len(), 8, "{nested}");
        assert!(nested_lines[2].starts_with('+') && nested_lines[2].ends_with('+'));
        assert!(nested_lines[7].starts_with('+') && nested_lines[7].ends_with('+'));
        let outer_widths: Vec<usize> = nested_lines[..3].iter().map(|l| l.width()).collect();
        let inner_widths: Vec<usize> = nested_lines[3..].iter().map(|l| l.width()).collect();
        assert!(outer_widths.windows(2).all(|pair| pair[0] == pair[1]));
        assert!(inner_widths.windows(2).all(|pair| pair[0] == pair[1]));

        let dirty = render(
            "Controls",
            Response {
                value: json!({"Body": "first\rsecond\t\x1b[31mred\x1b[0m\x07"}),
            },
            OutputFormat::Table,
        )
        .unwrap();
        assert!(!dirty.contains('\r'));
        assert!(!dirty.contains('\t'));
        assert!(!dirty.contains('\x1b'));
        assert!(!dirty.contains('\x07'));
        let dirty_widths: Vec<usize> = dirty.lines().map(UnicodeWidthStr::width).collect();
        assert!(
            dirty_widths.windows(2).all(|pair| pair[0] == pair[1]),
            "{dirty}"
        );
    }

    mod pbt {
        use super::*;
        use proptest::prelude::*;

        fn arbitrary_json_value() -> impl Strategy<Value = Value> {
            let leaf = prop_oneof![
                Just(Value::Null),
                any::<bool>().prop_map(Value::Bool),
                any::<i64>().prop_map(|n| Value::Number(n.into())),
                prop_oneof![
                    any::<String>(),
                    Just("first\rsecond\r\nthird\t\x1b[31mred\x1b[0m\x07".to_owned()),
                    Just("日本語と🦀絵文字".to_owned()),
                ]
                .prop_map(Value::String),
            ];
            leaf.prop_recursive(3, 32, 6, |inner| {
                prop_oneof![
                    prop::collection::vec(inner.clone(), 0..5).prop_map(Value::Array),
                    prop::collection::btree_map(any::<String>(), inner, 0..5).prop_map(|entries| {
                        let map: serde_json::Map<String, Value> = entries.into_iter().collect();
                        Value::Object(map)
                    }),
                ]
            })
        }

        proptest! {
            #![proptest_config(ProptestConfig {
                cases: 256,
                failure_persistence: None,
                .. ProptestConfig::default()
            })]

            #[test]
            fn table_blocks_always_close_and_maintain_uniform_display_width(
                title in any::<String>(),
                value in arbitrary_json_value(),
            ) {
                let rendered = render(&title, Response { value }, OutputFormat::Table).unwrap();
                prop_assert!(rendered.ends_with('\n'));
                prop_assert!(!rendered.contains('\r'));
                prop_assert!(!rendered.contains('\t'));
                prop_assert!(!rendered.contains('\x1b'));

                let mut blocks: Vec<Vec<&str>> = Vec::new();
                for line in rendered.lines() {
                    if line.starts_with('-') {
                        blocks.push(vec![line]);
                    } else {
                        prop_assert!(
                            !blocks.is_empty(),
                            "content line before top border: {rendered}"
                        );
                        blocks.last_mut().unwrap().push(line);
                    }
                }
                prop_assert!(!blocks.is_empty());

                for block in blocks {
                    prop_assert!(block.len() >= 3, "unclosed table block: {block:?}");
                    prop_assert!(block[0].chars().all(|ch| ch == '-'));
                    let bottom = *block.last().unwrap();
                    prop_assert!(
                        bottom.starts_with('+') && bottom.ends_with('+'),
                        "missing bottom border in block: {block:?}"
                    );
                    let widths: Vec<usize> = block.iter().map(|line| line.width()).collect();
                    prop_assert!(
                        widths.windows(2).all(|pair| pair[0] == pair[1]),
                        "inconsistent widths {widths:?} in block:\n{}",
                        block.join("\n")
                    );
                }
            }
        }
    }
}
