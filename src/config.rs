use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::{env, fmt, fs, path::Path};

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    pub telegram: TelegramConfig,
    pub backend: BackendConfig,
}

#[derive(Clone, Deserialize)]
pub struct TelegramConfig {
    pub token: Option<String>,
    pub token_env: Option<String>,
    #[serde(default)]
    pub allowed_chats: Vec<String>,
    #[serde(default = "default_poll_timeout_seconds")]
    pub poll_timeout_seconds: u64,
}

#[derive(Clone, Deserialize)]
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

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("failed to read config file {}", path.display()))?;
        // TOML's diagnostic includes the original line, which can contain credentials.
        toml::from_str(&content).map_err(|error: toml::de::Error| {
            let location = error.span().map_or_else(String::new, |span| {
                let line = content.as_bytes()[..span.start.min(content.len())]
                    .iter()
                    .filter(|&&byte| byte == b'\n')
                    .count()
                    + 1;
                format!(" at line {line}")
            });
            anyhow::anyhow!("invalid TOML config {}{location}", path.display())
        })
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

    pub fn chat_allowed(&self, chat_id: &str) -> bool {
        self.allowed_chats.is_empty() || self.allowed_chats.iter().any(|allowed| allowed == chat_id)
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
        let config: Config = toml::from_str(
            r#"
[telegram]
token_env = "TELEGRAM_BOT_TOKEN"

[backend]
url = "http://127.0.0.1:8080/relaykit/events"
"#,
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
        let config: Config = toml::from_str(
            r#"
[telegram]
token_env = "TELEGRAM_BOT_TOKEN"

[backend]
command = ["python3", "agent.py"]
"#,
        )
        .unwrap();

        assert_eq!(
            config.backend.command.as_deref(),
            Some(["python3".to_owned(), "agent.py".to_owned()].as_slice())
        );
        assert!(config.backend.url.is_none());
    }
}
