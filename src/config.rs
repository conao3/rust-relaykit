use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::{env, fmt, fs, ops::Range, path::Path};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub telegram: TelegramConfig,
    pub backend: BackendConfig,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelegramConfig {
    pub token: Option<String>,
    pub token_env: Option<String>,
    #[serde(default)]
    pub allowed_chats: Vec<String>,
    #[serde(default = "default_poll_timeout_seconds")]
    pub poll_timeout_seconds: u64,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackendConfig {
    pub url: Option<String>,
    pub command: Option<Vec<String>>,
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

fn sanitize_key(key: &str) -> String {
    key.chars()
        .take(64)
        .map(|ch| if ch.is_control() { '?' } else { ch })
        .collect()
}

fn describe_schema_error(table: &toml::Table) -> Option<String> {
    for key in table.keys() {
        if !matches!(key.as_str(), "telegram" | "backend") {
            return Some(format!("unknown key '{}'", sanitize_key(key)));
        }
    }

    let Some(telegram_value) = table.get("telegram") else {
        return Some("missing required section [telegram]".to_owned());
    };
    let Some(telegram) = telegram_value.as_table() else {
        return Some("key 'telegram' must be a table".to_owned());
    };
    for (key, value) in telegram {
        match key.as_str() {
            "token" if !value.is_str() => {
                return Some("key 'telegram.token' must be a string".to_owned());
            }
            "token_env" if !value.is_str() => {
                return Some("key 'telegram.token_env' must be a string".to_owned());
            }
            "allowed_chats"
                if value
                    .as_array()
                    .is_none_or(|items| !items.iter().all(toml::Value::is_str)) =>
            {
                return Some("key 'telegram.allowed_chats' must be an array of strings".to_owned());
            }
            "poll_timeout_seconds" if value.as_integer().is_none_or(|number| number < 0) => {
                return Some(
                    "key 'telegram.poll_timeout_seconds' must be a non-negative integer".to_owned(),
                );
            }
            "token" | "token_env" | "allowed_chats" | "poll_timeout_seconds" => {}
            other => {
                return Some(format!("unknown key 'telegram.{}'", sanitize_key(other)));
            }
        }
    }

    let Some(backend_value) = table.get("backend") else {
        return Some("missing required section [backend]".to_owned());
    };
    let Some(backend) = backend_value.as_table() else {
        return Some("key 'backend' must be a table".to_owned());
    };
    for (key, value) in backend {
        match key.as_str() {
            "url" if !value.is_str() => {
                return Some("key 'backend.url' must be a string".to_owned());
            }
            "command"
                if value
                    .as_array()
                    .is_none_or(|items| !items.iter().all(toml::Value::is_str)) =>
            {
                return Some("key 'backend.command' must be an array of strings".to_owned());
            }
            "url" | "command" => {}
            other => {
                return Some(format!("unknown key 'backend.{}'", sanitize_key(other)));
            }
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
    toml::from_str(content).map_err(|error| {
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
    })
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("failed to read config file {}", path.display()))?;
        parse_config_str(&content, path)
    }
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
            ensure!(
                !name.contains(['=', '\0']),
                "telegram.token_env is not a valid environment variable name"
            );
            env::var(name).map_err(|error| match error {
                env::VarError::NotPresent => {
                    anyhow::anyhow!("telegram.token_env refers to an unset environment variable")
                }
                env::VarError::NotUnicode(_) => {
                    anyhow::anyhow!("telegram.token_env refers to an environment variable that is not valid UTF-8")
                }
            })?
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

fn default_poll_timeout_seconds() -> u64 {
    30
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

        assert_eq!(
            config.backend.url.as_deref(),
            Some("http://127.0.0.1:8080/relaykit/events")
        );
        assert!(config.backend.command.is_none());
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

        assert_eq!(
            config.backend.command.as_deref(),
            Some(["python3".to_owned(), "agent.py".to_owned()].as_slice())
        );
        assert!(config.backend.url.is_none());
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
                "[telegram]\ntoken = 'synthetic-marker'\n",
                "missing required section [backend]",
            ),
            (
                "[backend]\ncommand = ['sh', 'synthetic-marker']\n",
                "missing required section [telegram]",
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
    fn resolves_token_precedence_and_validates_env_and_token_characters() {
        // Non-empty `token` takes precedence over `token_env` even when `token_env` is unset.
        let direct = TelegramConfig {
            token: Some("12345:direct_TOKEN-ok".to_owned()),
            token_env: Some("RELAYKIT_NONEXISTENT_ENV_VAR".to_owned()),
            allowed_chats: Vec::new(),
            poll_timeout_seconds: 30,
        };
        assert_eq!(direct.resolve_token().unwrap(), "12345:direct_TOKEN-ok");

        // Whitespace-only `token` falls back to `token_env`; `PATH` is set in test environments
        // and contains `:` or `/`, allowing verification that `token_env` was consulted.
        let whitespace_fallback = TelegramConfig {
            token: Some("   \t  ".to_owned()),
            token_env: Some("RELAYKIT_NONEXISTENT_ENV_VAR".to_owned()),
            allowed_chats: Vec::new(),
            poll_timeout_seconds: 30,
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
            allowed_chats: Vec::new(),
            poll_timeout_seconds: 30,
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
                allowed_chats: Vec::new(),
                poll_timeout_seconds: 30,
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
                allowed_chats: Vec::new(),
                poll_timeout_seconds: 30,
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
