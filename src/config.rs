use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    env, fmt, fs,
    ops::Range,
    path::{Path, PathBuf},
};

const MISSING_BACKEND: &str = "missing required section [backend]";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub telegram: Option<TelegramConfig>,
    pub discord: Option<DiscordConfig>,
    pub slack: Option<SlackConfig>,
    backend: Option<BackendConfig>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct DiscordConfig {
    pub listen: std::net::SocketAddr,
    pub public_key: String,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct SlackConfig {
    pub listen: std::net::SocketAddr,
    pub signing_secret_env: String,
    pub token_env: String,
}

/// Telegram update kinds that carry a message object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateType {
    Message,
    EditedMessage,
    ChannelPost,
    EditedChannelPost,
}

impl UpdateType {
    pub const ALL: [Self; 4] = [
        Self::Message,
        Self::EditedMessage,
        Self::ChannelPost,
        Self::EditedChannelPost,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Message => "message",
            Self::EditedMessage => "edited_message",
            Self::ChannelPost => "channel_post",
            Self::EditedChannelPost => "edited_channel_post",
        }
    }

    pub fn is_edit(self) -> bool {
        matches!(self, Self::EditedMessage | Self::EditedChannelPost)
    }
}

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TelegramConfig {
    pub token: Option<String>,
    pub token_env: Option<String>,
    pub allowed_chats: Vec<String>,
    pub allowed_reply_chats: Vec<String>,
    pub poll_timeout_seconds: u64,
    pub update_types: Vec<UpdateType>,
    pub forward_non_text: bool,
    pub ignore_bots: bool,
    pub typing_indicator: bool,
    pub split_long_messages: bool,
    pub drop_pending_updates: bool,
    pub max_event_age_seconds: Option<u64>,
    pub state_file: Option<PathBuf>,
}

impl Default for TelegramConfig {
    fn default() -> Self {
        Self {
            token: None,
            token_env: None,
            allowed_chats: Vec::new(),
            allowed_reply_chats: Vec::new(),
            poll_timeout_seconds: 30,
            update_types: vec![UpdateType::Message],
            forward_non_text: true,
            ignore_bots: false,
            typing_indicator: false,
            split_long_messages: true,
            drop_pending_updates: false,
            max_event_age_seconds: None,
            state_file: None,
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BackendConfig {
    pub url: Option<String>,
    pub auth_token_env: Option<String>,
    pub hmac_secret_env: Option<String>,
    pub command: Option<Vec<String>>,
    pub env: BTreeMap<String, String>,
    pub inherit_env: bool,
    pub cwd: Option<PathBuf>,
    pub timeout_seconds: u64,
    pub max_concurrency: usize,
    pub error_reply: Option<String>,
}

impl Default for BackendConfig {
    fn default() -> Self {
        Self {
            url: None,
            auth_token_env: None,
            hmac_secret_env: None,
            command: None,
            env: BTreeMap::new(),
            inherit_env: true,
            cwd: None,
            timeout_seconds: 30,
            max_concurrency: 1,
            error_reply: None,
        }
    }
}

impl fmt::Debug for TelegramConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelegramConfig").finish_non_exhaustive()
    }
}

impl fmt::Debug for BackendConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BackendConfig").finish_non_exhaustive()
    }
}

fn format_span_line(content: &str, span: Option<Range<usize>>) -> String {
    span.map_or_else(String::new, |span| {
        let line = content.as_bytes()[..span.start.min(content.len())]
            .iter()
            .filter(|&&byte| byte == b'\n')
            .count()
            + 1;
        format!(" at line {line}")
    })
}

/// Bounds an untrusted key name and removes control characters for logs and errors.
pub(crate) fn sanitize_key(key: &str) -> String {
    key.chars()
        .take(64)
        .map(|ch| if ch.is_control() { '?' } else { ch })
        .collect()
}

#[derive(Clone, Copy)]
enum KeyType {
    String,
    StringArray,
    StringTable,
    UpdateTypes,
    Boolean,
    NonNegativeInteger,
}

impl KeyType {
    fn matches(self, value: &toml::Value) -> bool {
        match self {
            Self::String => value.is_str(),
            Self::StringArray => value
                .as_array()
                .is_some_and(|items| items.iter().all(toml::Value::is_str)),
            Self::StringTable => value
                .as_table()
                .is_some_and(|table| table.values().all(toml::Value::is_str)),
            Self::UpdateTypes => value.as_array().is_some_and(|items| {
                items.iter().all(|item| {
                    item.as_str()
                        .is_some_and(|name| UpdateType::ALL.iter().any(|t| t.as_str() == name))
                })
            }),
            Self::Boolean => value.is_bool(),
            Self::NonNegativeInteger => value.as_integer().is_some_and(|number| number >= 0),
        }
    }

    fn describe(self) -> &'static str {
        match self {
            Self::String => "a string",
            Self::StringArray => "an array of strings",
            Self::StringTable => "a table of strings",
            Self::UpdateTypes => {
                "an array of message, edited_message, channel_post, or edited_channel_post"
            }
            Self::Boolean => "a boolean",
            Self::NonNegativeInteger => "a non-negative integer",
        }
    }
}

const TELEGRAM_KEYS: &[(&str, KeyType)] = &[
    ("token", KeyType::String),
    ("token_env", KeyType::String),
    ("allowed_chats", KeyType::StringArray),
    ("allowed_reply_chats", KeyType::StringArray),
    ("poll_timeout_seconds", KeyType::NonNegativeInteger),
    ("update_types", KeyType::UpdateTypes),
    ("forward_non_text", KeyType::Boolean),
    ("ignore_bots", KeyType::Boolean),
    ("typing_indicator", KeyType::Boolean),
    ("split_long_messages", KeyType::Boolean),
    ("drop_pending_updates", KeyType::Boolean),
    ("max_event_age_seconds", KeyType::NonNegativeInteger),
    ("state_file", KeyType::String),
];

const BACKEND_KEYS: &[(&str, KeyType)] = &[
    ("url", KeyType::String),
    ("auth_token_env", KeyType::String),
    ("hmac_secret_env", KeyType::String),
    ("command", KeyType::StringArray),
    ("env", KeyType::StringTable),
    ("inherit_env", KeyType::Boolean),
    ("cwd", KeyType::String),
    ("timeout_seconds", KeyType::NonNegativeInteger),
    ("max_concurrency", KeyType::NonNegativeInteger),
    ("error_reply", KeyType::String),
];

fn describe_section_error(
    section: &str,
    value: &toml::Value,
    keys: &[(&str, KeyType)],
) -> Option<String> {
    let Some(table) = value.as_table() else {
        return Some(format!("key '{section}' must be a table"));
    };
    table.iter().find_map(
        |(key, value)| match keys.iter().find(|(name, _)| name == key) {
            None => Some(format!("unknown key '{section}.{}'", sanitize_key(key))),
            Some((_, kind)) if !kind.matches(value) => {
                Some(format!("key '{section}.{key}' must be {}", kind.describe()))
            }
            Some(_) => None,
        },
    )
}

fn describe_schema_error(table: &toml::Table) -> Option<String> {
    const DISCORD_KEYS: &[(&str, KeyType)] =
        &[("listen", KeyType::String), ("public_key", KeyType::String)];
    const SLACK_KEYS: &[(&str, KeyType)] = &[
        ("listen", KeyType::String),
        ("signing_secret_env", KeyType::String),
        ("token_env", KeyType::String),
    ];
    for (section, value) in table {
        let keys = match section.as_str() {
            "telegram" => TELEGRAM_KEYS,
            "discord" => DISCORD_KEYS,
            "slack" => SLACK_KEYS,
            "backend" => BACKEND_KEYS,
            _ => return Some(format!("unknown key '{}'", sanitize_key(section))),
        };
        if let Some(error) = describe_section_error(section, value, keys) {
            return Some(error);
        }
    }
    None
}

fn parse_config_str(content: &str, display_path: &Path) -> Result<Config> {
    // Stage 1: check TOML syntax without exposing raw lines that can hold credentials.
    let table: toml::Table = toml::from_str(content).map_err(|error| {
        let location = format_span_line(content, error.span());
        anyhow::anyhow!("invalid TOML config {}{location}", display_path.display())
    })?;

    // Stage 2: decode into the strict schema, reporting only key paths, types, and line numbers.
    let config: Config = toml::from_str(content).map_err(|error| {
        let location = format_span_line(content, error.span());
        match describe_schema_error(&table) {
            Some(detail) => {
                anyhow::anyhow!(
                    "invalid TOML config {}{location}: {detail}",
                    display_path.display()
                )
            }
            None => anyhow::anyhow!("invalid TOML config {}{location}", display_path.display()),
        }
    })?;
    let count = [
        config.telegram.is_some(),
        config.discord.is_some(),
        config.slack.is_some(),
    ]
    .into_iter()
    .filter(|v| *v)
    .count();
    ensure!(
        count == 1,
        "invalid TOML config {}: specify exactly one of [telegram], [discord], [slack]",
        display_path.display()
    );
    Ok(config)
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("failed to read config file {}", path.display()))?;
        parse_config_str(&content, path)
    }

    /// Splits the config into both sections for commands that need a backend.
    pub fn into_gateway_parts(mut self) -> Result<(Self, BackendConfig)> {
        let backend = self.backend.take().context(MISSING_BACKEND)?;
        Ok((self, backend))
    }
}

/// Reads an environment variable named by config key `key` without exposing its name or value.
pub fn resolve_env(key: &str, name: &str) -> Result<String> {
    ensure!(
        !name.trim().is_empty() && !name.contains(['=', '\0']),
        "{key} is not a valid environment variable name"
    );
    env::var(name).map_err(|error| match error {
        env::VarError::NotPresent => {
            anyhow::anyhow!("{key} refers to an unset environment variable")
        }
        env::VarError::NotUnicode(_) => {
            anyhow::anyhow!("{key} refers to an environment variable that is not valid UTF-8")
        }
    })
}

impl TelegramConfig {
    pub fn resolve_token(&self) -> Result<String> {
        let token = if let Some(token) = self
            .token
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            token.to_owned()
        } else {
            let Some(name) = self
                .token_env
                .as_deref()
                .filter(|value| !value.trim().is_empty())
            else {
                bail!("telegram token is missing; set telegram.token or telegram.token_env");
            };
            resolve_env("telegram.token_env", name)?
        };

        // Tokens are embedded as one URL path segment; reject characters that can alter it.
        ensure!(
            !token.is_empty()
                && token
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b':' | b'_' | b'-')),
            "Telegram token is empty or contains invalid characters"
        );
        Ok(token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_http_backend_config() {
        let config = parse_config_str(
            r#"
[telegram]
token_env = "TELEGRAM_BOT_TOKEN"

[backend]
url = "http://127.0.0.1:8080/relaykit/events"
"#,
            Path::new("relaykit.toml"),
        )
        .unwrap();
        let (_, backend) = config.into_gateway_parts().unwrap();

        assert_eq!(
            backend.url.as_deref(),
            Some("http://127.0.0.1:8080/relaykit/events")
        );
        assert!(backend.command.is_none());
    }

    #[test]
    fn parses_jsonl_backend_config() {
        let config = parse_config_str(
            r#"
[telegram]
token_env = "TELEGRAM_BOT_TOKEN"

[backend]
command = ["python3", "agent.py"]
"#,
            Path::new("relaykit.toml"),
        )
        .unwrap();
        let (_, backend) = config.into_gateway_parts().unwrap();

        assert_eq!(
            backend.command.as_deref(),
            Some(["python3".to_owned(), "agent.py".to_owned()].as_slice())
        );
        assert!(backend.url.is_none());
    }

    #[test]
    fn rejects_unknown_keys_missing_sections_and_type_mismatches_without_leaking_values() {
        for (input, expected) in [
            (
                "[telegram]\ntoken = 'synthetic-marker'\nallowed_chat = ['123']\n[backend]\ncommand = ['sh']\n",
                "unknown key 'telegram.allowed_chat'",
            ),
            (
                "extra = 'synthetic-marker'\n[telegram]\ntoken = 'synthetic-marker'\n[backend]\ncommand = ['sh']\n",
                "unknown key 'extra'",
            ),
            (
                "[telegram]\ntoken = 'synthetic-marker'\n[backend]\ncommand = ['sh']\ntimeout = 'synthetic-marker'\n",
                "unknown key 'backend.timeout'",
            ),
            (
                "[telegram]\ntoken = 'synthetic-marker'\nupdate_types = ['synthetic-marker']\n",
                "key 'telegram.update_types' must be an array of message",
            ),
            (
                "[telegram]\ntyping_indicator = 'synthetic-marker'\n",
                "key 'telegram.typing_indicator' must be a boolean",
            ),
            (
                "[telegram]\ntoken = 'synthetic-marker'\n[backend]\ncommand = ['sh']\n[backend.env]\nKEY = 1\n",
                "key 'backend.env' must be a table of strings",
            ),
            (
                "[backend]\ncommand = ['sh', 'synthetic-marker']\n",
                "specify exactly one of [telegram]",
            ),
            (
                "[telegram]\ntoken = 'synthetic-marker'\npoll_timeout_seconds = 'synthetic-marker'\n[backend]\ncommand = ['sh']\n",
                "key 'telegram.poll_timeout_seconds' must be a non-negative integer",
            ),
            (
                "[telegram]\ntoken = 'synthetic-marker'\nallowed_chats = [123]\n[backend]\ncommand = ['sh']\n",
                "key 'telegram.allowed_chats' must be an array of strings",
            ),
            (
                "[telegram]\ntoken = 'synthetic-marker'\n[backend]\ncommand = 'synthetic-marker'\n",
                "key 'backend.command' must be an array of strings",
            ),
        ] {
            let err = parse_config_str(input, Path::new("relaykit.toml"))
                .unwrap_err()
                .to_string();
            assert!(err.contains("invalid TOML config"), "{err}");
            assert!(err.contains(expected), "{err}");
            assert!(!err.contains("synthetic-marker"), "{err}");
        }
    }

    #[test]
    fn backend_section_is_required_only_for_gateway_commands() {
        let config =
            parse_config_str("[telegram]\ntoken = '1:a'\n", Path::new("relaykit.toml")).unwrap();
        assert_eq!(
            config.telegram.as_ref().unwrap().resolve_token().unwrap(),
            "1:a"
        );
        let error = config.into_gateway_parts().err().unwrap();
        assert_eq!(error.to_string(), MISSING_BACKEND);
    }

    #[test]
    fn key_tables_accept_every_documented_key() {
        let example = r#"
[telegram]
token = "1:a"
token_env = "TOKEN"
allowed_chats = ["1"]
allowed_reply_chats = ["2"]
poll_timeout_seconds = 1
update_types = ["message", "edited_message", "channel_post", "edited_channel_post"]
forward_non_text = false
ignore_bots = true
typing_indicator = true
split_long_messages = false
drop_pending_updates = true
max_event_age_seconds = 60
state_file = "state.json"

[backend]
url = "http://127.0.0.1"
auth_token_env = "A"
hmac_secret_env = "B"
command = ["sh"]
env = { KEY = "value" }
inherit_env = false
cwd = "/"
timeout_seconds = 900
max_concurrency = 8
error_reply = "sorry"
"#;
        assert_eq!(
            describe_schema_error(&toml::from_str(example).unwrap()),
            None
        );
        let config = parse_config_str(example, Path::new("relaykit.toml")).unwrap();
        assert_eq!(
            config.telegram.as_ref().unwrap().update_types,
            UpdateType::ALL
        );
        let (_, backend) = config.into_gateway_parts().unwrap();
        assert_eq!(backend.env["KEY"], "value");
        assert_eq!(backend.max_concurrency, 8);
    }

    #[test]
    fn resolves_token_precedence_and_validates_env_and_token_characters() {
        // Non-empty `token` takes precedence over `token_env` even when `token_env` is unset.
        let direct = TelegramConfig {
            token: Some("12345:direct_TOKEN-ok".to_owned()),
            token_env: Some("RELAYKIT_NONEXISTENT_ENV_VAR".to_owned()),
            ..TelegramConfig::default()
        };
        assert_eq!(direct.resolve_token().unwrap(), "12345:direct_TOKEN-ok");

        // Whitespace-only `token` falls back to `token_env`; `PATH` is set in test environments
        // and contains `:` or `/`, allowing verification that `token_env` was consulted.
        let whitespace_fallback = TelegramConfig {
            token: Some("   \t  ".to_owned()),
            token_env: Some("RELAYKIT_NONEXISTENT_ENV_VAR".to_owned()),
            ..TelegramConfig::default()
        };
        let fallback_err = whitespace_fallback.resolve_token().unwrap_err().to_string();
        assert!(
            fallback_err.contains("unset environment variable"),
            "{fallback_err}"
        );

        // Both missing or whitespace-only fails cleanly.
        let missing = TelegramConfig {
            token: Some("  ".to_owned()),
            token_env: Some("  ".to_owned()),
            ..TelegramConfig::default()
        };
        assert!(
            missing
                .resolve_token()
                .unwrap_err()
                .to_string()
                .contains("telegram token is missing")
        );

        // Invalid `token_env` names containing `=` or NUL are rejected before lookup.
        for bad_env in ["BAD=NAME", "BAD\0NAME"] {
            let cfg = TelegramConfig {
                token: None,
                token_env: Some(bad_env.to_owned()),
                ..TelegramConfig::default()
            };
            assert!(
                cfg.resolve_token()
                    .unwrap_err()
                    .to_string()
                    .contains("not a valid environment variable name")
            );
        }

        // URL-altering characters in token are rejected.
        for bad_token in ["123:abc/def", "123:abc?x=1", "123:abc#frag", "123:abc def"] {
            let cfg = TelegramConfig {
                token: Some(bad_token.to_owned()),
                token_env: None,
                ..TelegramConfig::default()
            };
            assert!(
                cfg.resolve_token()
                    .unwrap_err()
                    .to_string()
                    .contains("invalid characters")
            );
        }
    }
}
