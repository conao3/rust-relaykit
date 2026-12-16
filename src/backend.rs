use crate::{
    config::BackendConfig,
    protocol::{RelayEvent, RelayReplyBatch},
};
use anyhow::{Context, Result, bail, ensure};
use reqwest::{StatusCode, Url};
use std::{fmt, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::timeout,
};

const BACKEND_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_REPLY_BYTES: usize = 1024 * 1024;

#[derive(Clone)]
pub struct BackendClient {
    client: reqwest::Client,
    target: BackendTarget,
}

#[derive(Clone)]
enum BackendTarget {
    Http { url: Url },
    Jsonl { command: Vec<String> },
}

impl fmt::Debug for BackendClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BackendClient")
            .field("transport", &self.transport())
            .finish_non_exhaustive()
    }
}

impl BackendClient {
    pub fn new(config: BackendConfig) -> Result<Self> {
        let target = match (config.url, config.command) {
            (Some(raw_url), None) => {
                let url = Url::parse(&raw_url).context("backend.url is not a valid URL")?;
                ensure!(
                    matches!(url.scheme(), "http" | "https") && url.host_str().is_some(),
                    "backend.url must be an absolute HTTP or HTTPS URL"
                );
                BackendTarget::Http { url }
            }
            (None, Some(command)) => {
                ensure!(
                    command
                        .first()
                        .is_some_and(|program| !program.trim().is_empty())
                        && command.iter().all(|arg| !arg.contains('\0')),
                    "backend.command must specify a nonempty executable and contain no NUL characters"
                );
                BackendTarget::Jsonl { command }
            }
            (Some(_), Some(_)) => bail!("backend.url and backend.command are mutually exclusive"),
            _ => bail!("backend.url or backend.command is required"),
        };

        Ok(Self {
            client: reqwest::Client::builder()
                .timeout(BACKEND_TIMEOUT)
                .build()
                .map_err(reqwest::Error::without_url)
                .context("failed to build HTTP backend client")?,
            target,
        })
    }

    pub fn transport(&self) -> &'static str {
        match self.target {
            BackendTarget::Http { .. } => "http",
            BackendTarget::Jsonl { .. } => "jsonl",
        }
    }

    pub async fn dispatch(&self, event: &RelayEvent) -> Result<RelayReplyBatch> {
        match &self.target {
            BackendTarget::Http { url } => self.dispatch_http(url, event).await,
            BackendTarget::Jsonl { command } => {
                dispatch_jsonl(command, event, BACKEND_TIMEOUT).await
            }
        }
    }

    async fn dispatch_http(&self, url: &Url, event: &RelayEvent) -> Result<RelayReplyBatch> {
        let mut response = self
            .client
            .post(url.clone())
            .json(event)
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("failed to post event to backend")?;

        let status = response.status();
        if status == StatusCode::NO_CONTENT {
            return Ok(RelayReplyBatch::default());
        }
        ensure!(status.is_success(), "backend returned {status}");
        ensure!(
            response
                .content_length()
                .is_none_or(|len| len <= MAX_REPLY_BYTES as u64),
            "backend response exceeds {MAX_REPLY_BYTES} bytes"
        );

        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(reqwest::Error::without_url)
            .context("failed to read backend response")?
        {
            ensure!(
                chunk.len() <= MAX_REPLY_BYTES - bytes.len(),
                "backend response exceeds {MAX_REPLY_BYTES} bytes"
            );
            bytes.extend_from_slice(&chunk);
        }

        parse_reply(&bytes, "failed to parse backend reply JSON")
    }
}

fn parse_reply(bytes: &[u8], context: &'static str) -> Result<RelayReplyBatch> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(RelayReplyBatch::default());
    }
    // JSON type errors can include values from the original message or reply.
    serde_json::from_slice(bytes).map_err(|error| {
        anyhow::anyhow!(
            "{context} at line {}, column {}",
            error.line(),
            error.column()
        )
    })
}

async fn dispatch_jsonl(
    command: &[String],
    event: &RelayEvent,
    deadline: Duration,
) -> Result<RelayReplyBatch> {
    timeout(deadline, exchange_jsonl(command, event))
        .await
        .context("JSONL backend timed out")?
}

async fn exchange_jsonl(command: &[String], event: &RelayEvent) -> Result<RelayReplyBatch> {
    let mut input = serde_json::to_vec(event).context("failed to serialize relay event")?;
    input.push(b'\n');

    let mut child = Command::new(&command[0])
        .args(&command[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .context("failed to start JSONL backend command")?;

    let mut stdin = child
        .stdin
        .take()
        .context("JSONL backend stdin was not available")?;
    let stdout = child
        .stdout
        .take()
        .context("JSONL backend stdout was not available")?;

    // Move stdin into the writer so the child sees EOF immediately after the event.
    // Read concurrently so a child blocked on stdout cannot deadlock RelayKit's write.
    let write = async move {
        Ok(stdin
            .write_all(&input)
            .await
            .context("failed to write relay event JSONL to backend"))
    };
    let read = async move {
        let mut output = Vec::new();
        stdout
            .take(MAX_REPLY_BYTES as u64 + 1)
            .read_to_end(&mut output)
            .await
            .context("failed to read relay reply JSONL from backend")?;
        ensure!(
            output.len() <= MAX_REPLY_BYTES,
            "JSONL backend output exceeds {MAX_REPLY_BYTES} bytes"
        );
        Ok(output)
    };
    let wait = async {
        child
            .wait()
            .await
            .context("failed to wait for JSONL backend command")
    };
    let (write, output, status) = tokio::try_join!(write, read, wait)?;
    ensure!(
        status.success(),
        "JSONL backend command exited with {status}"
    );
    write?;

    let mut lines = output.split(|&byte| byte == b'\n');
    let line = lines.next().unwrap_or_default();
    ensure!(
        lines.all(|line| line.iter().all(u8::is_ascii_whitespace)),
        "JSONL backend returned more than one reply line"
    );
    parse_reply(line, "failed to parse JSONL backend reply")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{ChatKind, ChatRef, MessageRef, RelayEvent};
    use serde_json::json;

    use crate::test_support::{http_server, response};

    fn event() -> RelayEvent {
        RelayEvent {
            id: "telegram:1".to_owned(),
            platform: "telegram".to_owned(),
            chat: ChatRef {
                id: "1".to_owned(),
                kind: ChatKind::Dm,
                title: None,
                thread_id: None,
            },
            sender: None,
            message: MessageRef {
                id: "1".to_owned(),
                text: Some("hello".to_owned()),
                timestamp: Some(1),
            },
            raw: json!({}),
        }
    }

    fn jsonl_backend(script: &str) -> BackendClient {
        BackendClient::new(BackendConfig {
            url: None,
            command: Some(vec!["sh".into(), "-c".into(), script.into()]),
        })
        .unwrap()
    }

    #[tokio::test]
    async fn dispatches_jsonl_backend() {
        let client = jsonl_backend(
            r#"IFS= read -r line; test -n "$line" || exit 1; printf '%s\n' '{"messages":[{"text":"ok"}]}'"#,
        );
        let replies = client.dispatch(&event()).await.unwrap();
        assert_eq!(replies.messages[0].text, "ok");
    }

    #[tokio::test]
    async fn accepts_empty_and_unterminated_jsonl_replies() {
        for (script, count) in [
            ("cat >/dev/null", 0),
            (r#"cat >/dev/null; printf ' \r\n'"#, 0),
            (
                r#"cat >/dev/null; printf '%s' '{"messages":[{"text":"ok"}]}'"#,
                1,
            ),
        ] {
            assert_eq!(
                jsonl_backend(script)
                    .dispatch(&event())
                    .await
                    .unwrap()
                    .messages
                    .len(),
                count
            );
        }
    }

    #[tokio::test]
    async fn rejects_multiple_lines_and_nonzero_exit() {
        for (script, expected) in [
            (
                r#"cat >/dev/null; printf '{}\n{}\n'"#,
                "more than one reply line",
            ),
            (r#"cat >/dev/null; printf '{}\n'; exit 7"#, "exit status: 7"),
        ] {
            let error = jsonl_backend(script)
                .dispatch(&event())
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[tokio::test]
    async fn drains_stdout_while_writing_and_bounds_reply_size() {
        let mut event = event();
        event.message.text = Some("x".repeat(MAX_REPLY_BYTES));
        for (bytes, expected) in [(MAX_REPLY_BYTES, true), (MAX_REPLY_BYTES + 1, false)] {
            let command = format!("head -c {bytes} /dev/zero | tr '\\000' ' '; cat >/dev/null");
            let result = timeout(
                Duration::from_secs(5),
                jsonl_backend(&command).dispatch(&event),
            )
            .await
            .expect("subprocess I/O stalled");
            if expected {
                assert!(result.unwrap().messages.is_empty());
            } else {
                assert!(result.unwrap_err().to_string().contains("output exceeds"));
            }
        }
    }

    #[tokio::test]
    async fn times_out_a_stalled_subprocess() {
        let command = ["sh".into(), "-c".into(), "exec sleep 60".into()];
        let error = dispatch_jsonl(&command, &event(), Duration::from_millis(100))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("JSONL backend timed out"), "{error}");
    }

    #[tokio::test]
    async fn bounds_chunked_http_and_hides_error_bodies() {
        let oversized = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
            MAX_REPLY_BYTES + 1,
            " ".repeat(MAX_REPLY_BYTES + 1)
        );
        let (url, server) = http_server(vec![
            response("204 No Content", ""),
            response("200 OK", r#"{"messages":[{"text":"ok"}]}"#),
            response("503 Service Unavailable", "synthetic-private-body"),
            response(
                "200 OK",
                r#"{"messages":[{"text":"synthetic-private-value","chat_id":5}]}"#,
            ),
            oversized,
        ]);
        let mut client = BackendClient::new(BackendConfig {
            url: Some(url),
            command: None,
        })
        .unwrap();
        client.client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let event = event();
        assert!(client.dispatch(&event).await.unwrap().messages.is_empty());
        assert_eq!(
            client.dispatch(&event).await.unwrap().messages[0].text,
            "ok"
        );
        for expected in [
            "503",
            "failed to parse backend reply JSON",
            "response exceeds",
        ] {
            let error = format!("{:#}", client.dispatch(&event).await.unwrap_err());
            assert!(error.contains(expected), "{error}");
            assert!(!error.contains("synthetic-private"));
        }
        assert!(
            server
                .join()
                .unwrap()
                .iter()
                .all(|(path, body)| path == "/" && body["id"] == "telegram:1")
        );
    }

    #[test]
    fn rejects_missing_backend_target() {
        assert!(
            BackendClient::new(BackendConfig {
                url: None,
                command: None
            })
            .is_err()
        );
    }

    #[test]
    fn rejects_multiple_backend_targets() {
        assert!(
            BackendClient::new(BackendConfig {
                url: Some("http://127.0.0.1:8080".to_owned()),
                command: Some(vec!["cat".to_owned()]),
            })
            .is_err()
        );
    }
}
