use crate::{
    config::BackendConfig,
    protocol::{RelayEvent, RelayReplyBatch},
};
use anyhow::{Context, Result, bail, ensure};
use reqwest::{StatusCode, Url};
use serde_json::Value;
use std::{fmt, io, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
    time::timeout,
};
use tracing::warn;

const BACKEND_TIMEOUT: Duration = Duration::from_secs(30);
const POST_EXIT_STDOUT_GRACE: Duration = Duration::from_secs(1);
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

fn format_reply_error(context: &'static str, error: &serde_json::Error) -> anyhow::Error {
    let kind = match error.classify() {
        serde_json::error::Category::Io => "io",
        serde_json::error::Category::Syntax => "syntax",
        serde_json::error::Category::Data => "data",
        serde_json::error::Category::Eof => "eof",
    };
    anyhow::anyhow!(
        "{context} ({kind} error at line {}, column {})",
        error.line(),
        error.column()
    )
}

fn sanitize_key_name(key: &str) -> String {
    key.chars()
        .take(64)
        .map(|ch| if ch.is_control() { '?' } else { ch })
        .collect()
}

fn parse_reply(bytes: &[u8], context: &'static str) -> Result<RelayReplyBatch> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(RelayReplyBatch::default());
    }
    // Inspect only top-level key names; never include field values in diagnostics or logs.
    let raw: Value =
        serde_json::from_slice(bytes).map_err(|error| format_reply_error(context, &error))?;
    if let Value::Object(map) = &raw {
        let unknown_keys: Vec<String> = map
            .keys()
            .filter(|key| key.as_str() != "messages")
            .map(|key| sanitize_key_name(key))
            .collect();
        if !unknown_keys.is_empty() {
            if map.contains_key("messages") {
                warn!(
                    unknown_keys = ?unknown_keys,
                    "ignoring unknown top-level keys in backend reply"
                );
            } else {
                warn!(
                    unknown_keys = ?unknown_keys,
                    "backend reply has no 'messages' field; ignoring top-level keys and sending no reply"
                );
            }
        }
    }

    serde_json::from_slice(bytes).map_err(|error| format_reply_error(context, &error))
}

struct ProcessGroupGuard {
    child: Option<Child>,
    #[cfg(unix)]
    pgid: Option<libc::pid_t>,
}

impl ProcessGroupGuard {
    fn new(child: Child) -> Self {
        #[cfg(unix)]
        let pgid = child
            .id()
            .and_then(|id| libc::pid_t::try_from(id).ok())
            .filter(|&id| id > 1);
        Self {
            child: Some(child),
            #[cfg(unix)]
            pgid,
        }
    }

    fn kill_group(&mut self) {
        #[cfg(unix)]
        if let Some(pgid) = self.pgid.take() {
            // SAFETY: `pgid > 1` is the dedicated process group ID created by `process_group(0)`
            // for this subprocess. `killpg` is async-signal-safe and affects only that group.
            unsafe {
                let _ = libc::killpg(pgid, libc::SIGKILL);
            }
        }
        #[cfg(not(unix))]
        if let Some(child) = &mut self.child {
            let _ = child.start_kill();
        }
    }

    fn disarm(&mut self) {
        #[cfg(unix)]
        {
            self.pgid = None;
        }
    }

    async fn terminate_and_reap(&mut self) {
        self.kill_group();
        if let Some(mut child) = self.child.take() {
            let _ = child.wait().await;
        }
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        self.kill_group();
        if let Some(mut child) = self.child.take()
            && matches!(child.try_wait(), Ok(None))
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            handle.spawn(async move {
                let _ = child.wait().await;
            });
        }
    }
}

fn spawn_jsonl_child(command: &[String]) -> Result<Child> {
    let mut cmd = Command::new(&command[0]);
    cmd.args(&command[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);

    #[cfg(unix)]
    {
        cmd.process_group(0);
    }

    #[cfg(target_os = "linux")]
    {
        let expected_ppid = unsafe { libc::getpid() };
        // SAFETY: `pre_exec` runs between `fork` and `exec` in the child process. Only
        // async-signal-safe syscalls (`prctl`, `getppid`, `_exit`) are called, with no heap
        // allocation, mutex acquisition, or non-reentrant state access.
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() != expected_ppid {
                    libc::_exit(1);
                }
                Ok(())
            });
        }
    }

    cmd.spawn().context("failed to start JSONL backend command")
}

async fn dispatch_jsonl(
    command: &[String],
    event: &RelayEvent,
    deadline: Duration,
) -> Result<RelayReplyBatch> {
    let mut input = serde_json::to_vec(event).context("failed to serialize relay event")?;
    input.push(b'\n');

    let child = spawn_jsonl_child(command)?;
    let mut guard = ProcessGroupGuard::new(child);

    match timeout(deadline, exchange_jsonl(&mut guard, input)).await {
        Ok(Ok(batch)) => Ok(batch),
        Ok(Err(error)) => {
            guard.terminate_and_reap().await;
            Err(error)
        }
        Err(_) => {
            guard.terminate_and_reap().await;
            Err(anyhow::anyhow!("JSONL backend timed out"))
        }
    }
}

async fn exchange_jsonl(guard: &mut ProcessGroupGuard, input: Vec<u8>) -> Result<RelayReplyBatch> {
    let child = guard
        .child
        .as_mut()
        .context("JSONL backend child process was not available")?;
    let mut stdin = child
        .stdin
        .take()
        .context("JSONL backend stdin was not available")?;
    let mut stdout = child
        .stdout
        .take()
        .context("JSONL backend stdout was not available")?;

    // Move stdin into the writer so the child sees EOF immediately after the event.
    // Read concurrently so a child blocked on stdout cannot deadlock relaykit's write.
    let write_fut = async move {
        let result = stdin.write_all(&input).await;
        drop(stdin);
        result
    };

    let read_task = async {
        let mut output = Vec::new();
        (&mut stdout)
            .take(MAX_REPLY_BYTES as u64 + 1)
            .read_to_end(&mut output)
            .await
            .context("failed to read relay reply JSONL from backend")?;
        Ok::<Vec<u8>, anyhow::Error>(output)
    };
    tokio::pin!(read_task);

    let mut collected_output: Option<Vec<u8>> = None;
    let wait_fut = async {
        let child = guard
            .child
            .as_mut()
            .context("JSONL backend child process was not available")?;
        let status = tokio::select! {
            read_res = &mut read_task => {
                collected_output = Some(read_res?);
                let status = child
                    .wait()
                    .await
                    .context("failed to wait for JSONL backend command")?;
                guard.disarm();
                status
            }
            wait_res = child.wait() => {
                let status = wait_res.context("failed to wait for JSONL backend command")?;
                match timeout(POST_EXIT_STDOUT_GRACE, &mut read_task).await {
                    Ok(read_res) => {
                        collected_output = Some(read_res?);
                        guard.disarm();
                    }
                    Err(_) => {
                        // A background descendant kept stdout open after the leader exited.
                        guard.kill_group();
                        collected_output = Some(read_task.await?);
                    }
                }
                status
            }
        };
        guard.child = None;
        Ok::<std::process::ExitStatus, anyhow::Error>(status)
    };

    let (write_res, status_res) = tokio::join!(write_fut, wait_fut);
    let status = status_res?;
    let output = collected_output.unwrap_or_default();

    ensure!(
        output.len() <= MAX_REPLY_BYTES,
        "JSONL backend output exceeds {MAX_REPLY_BYTES} bytes"
    );
    ensure!(
        status.success(),
        "JSONL backend command exited with {status}"
    );
    match write_res {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {}
        Err(error) => {
            return Err(error).context("failed to write relay event JSONL to backend");
        }
    }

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

    use crate::test_support::{capture_logs, http_server, response};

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
    async fn allows_broken_pipe_when_jsonl_backend_exits_successfully_without_reading_stdin() {
        let mut large_event = event();
        large_event.message.text = Some("x".repeat(256 * 1024));
        let client = jsonl_backend(r#"printf '%s\n' '{"messages":[{"text":"fast"}]}'; exit 0"#);
        let replies = client.dispatch(&large_event).await.unwrap();
        assert_eq!(replies.messages.len(), 1);
        assert_eq!(replies.messages[0].text, "fast");

        let failing_client =
            jsonl_backend(r#"printf '%s\n' '{"messages":[{"text":"bad"}]}'; exit 9"#);
        let error = failing_client
            .dispatch(&large_event)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("exit status: 9"), "{error}");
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

    #[cfg(unix)]
    #[tokio::test]
    async fn kills_entire_process_group_including_grandchildren_on_timeout() {
        let pid_file = std::env::temp_dir().join(format!(
            "relaykit-grandchild-{}-{}.pid",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let script = format!("sleep 60 & echo $! > '{}'; wait", pid_file.display());
        let command = ["sh".into(), "-c".into(), script];
        let error = dispatch_jsonl(&command, &event(), Duration::from_millis(150))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("JSONL backend timed out"), "{error}");

        let raw_pid = std::fs::read_to_string(&pid_file).unwrap();
        let _ = std::fs::remove_file(&pid_file);
        let grandchild_pid: libc::pid_t = raw_pid.trim().parse().unwrap();

        // Give the kernel a brief moment to complete process teardown if needed.
        for _ in 0..20 {
            let alive = unsafe { libc::kill(grandchild_pid, 0) == 0 };
            if !alive {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let still_alive = unsafe { libc::kill(grandchild_pid, 0) == 0 };
        assert!(
            !still_alive,
            "grandchild process {grandchild_pid} survived process-group kill"
        );
    }

    #[tokio::test]
    async fn warns_on_unknown_top_level_reply_keys_without_leaking_values() {
        for (payload, expected_key) in [
            (
                r#"{"mesages":[{"text":"synthetic-secret-reply"}]}"#,
                "mesages",
            ),
            (r#"{"text":"synthetic-secret-reply"}"#, "text"),
            (
                r#"{"messages":[{"text":"ok"}],"extra_key":"synthetic-secret-reply"}"#,
                "extra_key",
            ),
        ] {
            let (parsed, logs) =
                capture_logs(async { parse_reply(payload.as_bytes(), "failed to parse") }).await;
            let batch = parsed.unwrap();
            if expected_key == "extra_key" {
                assert_eq!(batch.messages.len(), 1);
            } else {
                assert!(batch.messages.is_empty());
            }
            assert!(logs.contains(expected_key), "{logs}");
            assert!(!logs.contains("synthetic-secret-reply"), "{logs}");
        }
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
