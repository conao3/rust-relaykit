use crate::{
    config::{BackendConfig, resolve_env, sanitize_key},
    protocol::{PROTOCOL_VERSION, RelayEvent, RelayReplyBatch},
    telegram::MAX_MESSAGE_UTF16_UNITS,
};
use anyhow::{Context, Result, bail, ensure};
use aws_lc_rs::hmac;
use reqwest::{
    StatusCode, Url,
    header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue},
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    env,
    ffi::OsString,
    fmt, io,
    net::IpAddr,
    path::PathBuf,
    process::Stdio,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
    time::timeout,
};
use tracing::warn;

const MAX_TIMEOUT_SECONDS: u64 = 900;
const MAX_CONCURRENCY: usize = 64;
const TIMESTAMP_HEADER: &str = "X-Relaykit-Timestamp";
const SIGNATURE_HEADER: &str = "X-Relaykit-Signature";
const POST_EXIT_STDOUT_GRACE: Duration = Duration::from_secs(1);
const MAX_REPLY_BYTES: usize = 1024 * 1024;

#[derive(Clone)]
pub struct BackendClient {
    target: BackendTarget,
    timeout: Duration,
    max_concurrency: usize,
    error_reply: Option<String>,
}

#[derive(Clone)]
enum BackendTarget {
    Http(HttpTarget),
    Jsonl(JsonlTarget),
}

#[derive(Clone)]
struct HttpTarget {
    client: reqwest::Client,
    url: Url,
    authorization: Option<HeaderValue>,
    hmac_key: Option<hmac::Key>,
}

#[derive(Clone)]
struct JsonlTarget {
    command: Vec<String>,
    env: BTreeMap<String, String>,
    inherit_env: bool,
    withheld_env: Vec<String>,
    cwd: Option<PathBuf>,
}

impl fmt::Debug for BackendClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BackendClient")
            .field("transport", &self.transport())
            .finish_non_exhaustive()
    }
}

impl HttpTarget {
    fn new(raw_url: &str, config: &BackendConfig, timeout: Duration) -> Result<Self> {
        ensure!(
            config.env.is_empty() && config.inherit_env && config.cwd.is_none(),
            "backend.env, backend.inherit_env, and backend.cwd require backend.command"
        );
        let url = Url::parse(raw_url).context("backend.url is not a valid URL")?;
        ensure!(
            matches!(url.scheme(), "http" | "https") && url.host_str().is_some(),
            "backend.url must be an absolute HTTP or HTTPS URL"
        );
        if url.scheme() == "http" && !is_loopback(&url) {
            warn!("backend.url uses unencrypted http:// to a non-loopback host");
        }

        let authorization = config
            .auth_token_env
            .as_deref()
            .map(|name| {
                ensure!(
                    url.username().is_empty() && url.password().is_none(),
                    "backend.url must not contain credentials when backend.auth_token_env is set"
                );
                let token = resolve_env("backend.auth_token_env", name)?;
                ensure!(!token.trim().is_empty(), "backend auth token is empty");
                let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
                    .ok()
                    .context("backend auth token contains invalid characters")?;
                value.set_sensitive(true);
                Ok(value)
            })
            .transpose()?;
        let hmac_key = config
            .hmac_secret_env
            .as_deref()
            .map(|name| {
                let secret = resolve_env("backend.hmac_secret_env", name)?;
                ensure!(!secret.trim().is_empty(), "backend HMAC secret is empty");
                Ok::<_, anyhow::Error>(hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes()))
            })
            .transpose()?;

        Ok(Self {
            client: reqwest::Client::builder()
                .timeout(timeout)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(reqwest::Error::without_url)
                .context("failed to build HTTP backend client")?,
            url,
            authorization,
            hmac_key,
        })
    }
}

impl JsonlTarget {
    fn new(command: Vec<String>, config: &BackendConfig, withheld_env: &[&str]) -> Result<Self> {
        ensure!(
            config.auth_token_env.is_none() && config.hmac_secret_env.is_none(),
            "backend.auth_token_env and backend.hmac_secret_env require backend.url"
        );
        ensure!(
            command
                .first()
                .is_some_and(|program| !program.trim().is_empty())
                && command.iter().all(|arg| !arg.contains('\0')),
            "backend.command must specify a nonempty executable and contain no NUL characters"
        );
        ensure!(
            config.env.iter().all(|(name, value)| !name.is_empty()
                && !name.contains(['=', '\0'])
                && !value.contains('\0')),
            "backend.env contains an invalid environment variable name or value"
        );
        ensure!(
            config
                .cwd
                .as_ref()
                .is_none_or(|cwd| !cwd.as_os_str().is_empty()),
            "backend.cwd must not be empty"
        );
        Ok(Self {
            command,
            env: config.env.clone(),
            inherit_env: config.inherit_env,
            withheld_env: withheld_env.iter().map(|s| s.to_string()).collect(),
            cwd: config.cwd.clone(),
        })
    }
}

fn is_loopback(url: &Url) -> bool {
    url.host_str().is_some_and(|host| {
        let host = host.trim_start_matches('[').trim_end_matches(']');
        host == "localhost"
            || host.ends_with(".localhost")
            || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
    })
}

/// Signs `<timestamp>.<body>` so a receiver can reject altered or replayed requests.
fn signature(key: &hmac::Key, timestamp: &str, body: &[u8]) -> String {
    let mut context = hmac::Context::with_key(key);
    context.update(timestamp.as_bytes());
    context.update(b".");
    context.update(body);
    let digest = context.sign();
    let mut out = String::from("sha256=");
    for byte in digest.as_ref() {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

impl BackendClient {
    /// Builds the backend client. `withheld_env` names the bot token variable that a subprocess
    /// must not inherit.
    pub fn new(config: BackendConfig, withheld_env: Option<&str>) -> Result<Self> {
        Self::with_secrets(config, withheld_env.as_slice())
    }

    pub fn with_secrets(mut config: BackendConfig, withheld_env: &[&str]) -> Result<Self> {
        ensure!(
            (1..=MAX_TIMEOUT_SECONDS).contains(&config.timeout_seconds),
            "backend.timeout_seconds must be between 1 and {MAX_TIMEOUT_SECONDS}"
        );
        ensure!(
            (1..=MAX_CONCURRENCY).contains(&config.max_concurrency),
            "backend.max_concurrency must be between 1 and {MAX_CONCURRENCY}"
        );
        ensure!(
            config
                .error_reply
                .as_ref()
                .is_none_or(|text| !text.trim().is_empty()
                    && text.encode_utf16().count() <= MAX_MESSAGE_UTF16_UNITS),
            "backend.error_reply must contain 1 to {MAX_MESSAGE_UTF16_UNITS} UTF-16 code units of non-whitespace text"
        );
        let timeout = Duration::from_secs(config.timeout_seconds);
        let target = match (config.url.take(), config.command.take()) {
            (Some(url), None) => BackendTarget::Http(HttpTarget::new(&url, &config, timeout)?),
            (None, Some(command)) => {
                BackendTarget::Jsonl(JsonlTarget::new(command, &config, withheld_env)?)
            }
            (Some(_), Some(_)) => bail!("backend.url and backend.command are mutually exclusive"),
            _ => bail!("backend.url or backend.command is required"),
        };

        Ok(Self {
            target,
            timeout,
            max_concurrency: config.max_concurrency,
            error_reply: config.error_reply,
        })
    }

    pub fn max_concurrency(&self) -> usize {
        self.max_concurrency
    }

    pub fn error_reply(&self) -> Option<&str> {
        self.error_reply.as_deref()
    }

    pub fn transport(&self) -> &'static str {
        match self.target {
            BackendTarget::Http(_) => "http",
            BackendTarget::Jsonl(_) => "jsonl",
        }
    }

    pub async fn dispatch(&self, event: &RelayEvent) -> Result<RelayReplyBatch> {
        match &self.target {
            BackendTarget::Http(target) => target.dispatch(event).await,
            BackendTarget::Jsonl(target) => dispatch_jsonl(target, event, self.timeout).await,
        }
    }
}

impl HttpTarget {
    async fn dispatch(&self, event: &RelayEvent) -> Result<RelayReplyBatch> {
        let body = serde_json::to_vec(event).context("failed to serialize relay event")?;
        let mut request = self
            .client
            .post(self.url.clone())
            .header(CONTENT_TYPE, "application/json");
        if let Some(authorization) = &self.authorization {
            request = request.header(AUTHORIZATION, authorization.clone());
        }
        if let Some(key) = &self.hmac_key {
            let timestamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .context("system clock is before the Unix epoch")?
                .as_secs()
                .to_string();
            request = request
                .header(SIGNATURE_HEADER, signature(key, &timestamp, &body))
                .header(TIMESTAMP_HEADER, timestamp);
        }
        let mut response = request
            .body(body)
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
            .filter(|key| !matches!(key.as_str(), "messages" | "version"))
            .map(|key| sanitize_key(key))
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

    let batch: RelayReplyBatch =
        serde_json::from_slice(bytes).map_err(|error| format_reply_error(context, &error))?;
    ensure!(
        batch
            .version
            .is_none_or(|version| version == PROTOCOL_VERSION),
        "{context} (unsupported protocol version)"
    );
    Ok(batch)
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

fn spawn_jsonl_child(target: &JsonlTarget) -> Result<Child> {
    let mut cmd = Command::new(&target.command[0]);
    if !target.inherit_env {
        // Keep PATH so the executable and the tools it runs still resolve.
        let path: Option<OsString> = env::var_os("PATH");
        cmd.env_clear().envs(path.map(|path| ("PATH", path)));
    }
    for name in &target.withheld_env {
        cmd.env_remove(name);
    }
    cmd.envs(&target.env);
    if let Some(cwd) = &target.cwd {
        cmd.current_dir(cwd);
    }
    cmd.args(&target.command[1..])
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
    target: &JsonlTarget,
    event: &RelayEvent,
    deadline: Duration,
) -> Result<RelayReplyBatch> {
    let mut input = serde_json::to_vec(event).context("failed to serialize relay event")?;
    input.push(b'\n');

    let child = spawn_jsonl_child(target)?;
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
        // Fail here: a child blocked on the undrained rest of its output would never exit.
        ensure!(
            output.len() <= MAX_REPLY_BYTES,
            "JSONL backend output exceeds {MAX_REPLY_BYTES} bytes"
        );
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

    // A read or wait error must also stop the write, which can block on a child that does not
    // read. A write error is judged only after the exit status is known.
    let (write_res, status) = tokio::try_join!(async { Ok(write_fut.await) }, wait_fut)?;
    let output = collected_output.unwrap_or_default();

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
    use crate::{
        config::UpdateType,
        protocol::{ChatKind, ChatRef, MessageRef},
    };
    use serde_json::json;

    use crate::test_support::{capture_logs, http_server, response};

    fn event() -> RelayEvent {
        RelayEvent {
            version: PROTOCOL_VERSION,
            id: "telegram:1:1".to_owned(),
            platform: "telegram".to_owned(),
            update_id: "1".to_owned(),
            update_type: UpdateType::Message,
            chat: ChatRef {
                id: "1".to_owned(),
                kind: ChatKind::Dm,
                title: None,
                username: None,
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
        BackendClient::new(shell(script), None).unwrap()
    }

    fn shell(script: &str) -> BackendConfig {
        BackendConfig {
            command: Some(vec!["sh".into(), "-c".into(), script.into()]),
            ..BackendConfig::default()
        }
    }

    fn jsonl_target(script: &str) -> JsonlTarget {
        let BackendTarget::Jsonl(target) = jsonl_backend(script).target else {
            panic!("expected a JSONL target");
        };
        target
    }

    fn http_config(url: &str) -> BackendConfig {
        BackendConfig {
            url: Some(url.to_owned()),
            ..BackendConfig::default()
        }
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
    async fn rejects_oversized_replies_before_the_deadline() {
        let command = format!("exec head -c {} /dev/zero", 2 * MAX_REPLY_BYTES);
        for text_bytes in [0, MAX_REPLY_BYTES] {
            let mut event = event();
            event.message.text = Some("x".repeat(text_bytes));
            // The backend deadline is 30 seconds, and the child never reads the event.
            let error = timeout(
                Duration::from_secs(10),
                jsonl_backend(&command).dispatch(&event),
            )
            .await
            .expect("oversized reply waited for the deadline")
            .unwrap_err()
            .to_string();
            assert!(error.contains("output exceeds"), "{error}");
        }
    }

    #[tokio::test]
    async fn times_out_a_stalled_subprocess() {
        let target = jsonl_target("exec sleep 60");
        let error = dispatch_jsonl(&target, &event(), Duration::from_millis(100))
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
        let target = jsonl_target(&script);
        let error = dispatch_jsonl(&target, &event(), Duration::from_millis(150))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("JSONL backend timed out"), "{error}");

        let raw_pid = std::fs::read_to_string(&pid_file).unwrap();
        let _ = std::fs::remove_file(&pid_file);
        let grandchild_pid: libc::pid_t = raw_pid.trim().parse().unwrap();

        // Give the kernel a brief moment to complete process teardown if needed.
        for _ in 0..20 {
            if !is_running(grandchild_pid) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !is_running(grandchild_pid),
            "grandchild process {grandchild_pid} survived process-group kill"
        );
    }

    /// A killed process that its adoptive parent has not reaped is a zombie, not a survivor.
    #[cfg(unix)]
    fn is_running(pid: libc::pid_t) -> bool {
        let zombie = std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
            stat.rsplit_once(") ")
                .is_some_and(|(_, state)| state.starts_with('Z'))
        });
        // SAFETY: signal 0 only checks whether the process exists.
        !zombie && unsafe { libc::kill(pid, 0) == 0 }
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
                r#"{"messages":[{"text":"synthetic-private-value","chat_id":5.5}]}"#,
            ),
            oversized,
        ]);
        let client = BackendClient::new(http_config(&url), None).unwrap();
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
                .all(|(path, body)| path == "/" && body["id"] == "telegram:1:1")
        );
    }

    fn new_error(config: BackendConfig) -> String {
        format!("{:#}", BackendClient::new(config, None).unwrap_err())
    }

    #[test]
    fn rejects_invalid_backend_settings() {
        let sh = || shell("true");
        for (config, expected) in [
            (BackendConfig::default(), "is required"),
            (
                BackendConfig {
                    url: Some("http://127.0.0.1:8080".to_owned()),
                    ..sh()
                },
                "mutually exclusive",
            ),
            (
                BackendConfig {
                    timeout_seconds: 0,
                    ..sh()
                },
                "between 1 and 900",
            ),
            (
                BackendConfig {
                    timeout_seconds: 901,
                    ..sh()
                },
                "between 1 and 900",
            ),
            (
                BackendConfig {
                    max_concurrency: 0,
                    ..sh()
                },
                "between 1 and 64",
            ),
            (
                BackendConfig {
                    error_reply: Some(" ".to_owned()),
                    ..sh()
                },
                "backend.error_reply",
            ),
            (
                BackendConfig {
                    hmac_secret_env: Some("PATH".to_owned()),
                    ..sh()
                },
                "require backend.url",
            ),
            (
                BackendConfig {
                    env: BTreeMap::from([("A=B".to_owned(), String::new())]),
                    ..sh()
                },
                "backend.env",
            ),
            (
                BackendConfig {
                    inherit_env: false,
                    ..http_config("http://127.0.0.1")
                },
                "require backend.command",
            ),
            (
                BackendConfig {
                    auth_token_env: Some("RELAYKIT_NONEXISTENT_ENV_VAR".to_owned()),
                    ..http_config("http://127.0.0.1")
                },
                "backend.auth_token_env refers to an unset",
            ),
            (
                BackendConfig {
                    auth_token_env: Some("PATH".to_owned()),
                    ..http_config("http://user:synthetic-secret@127.0.0.1")
                },
                "must not contain credentials",
            ),
        ] {
            let error = new_error(config);
            assert!(error.contains(expected), "{error}");
            assert!(!error.contains("synthetic-secret"), "{error}");
        }
    }

    #[tokio::test]
    async fn does_not_follow_backend_redirects() {
        let (target_url, target_server) = http_server(vec![response("200 OK", "{}")]);
        let (url, server) = http_server(vec![format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: {target_url}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )]);
        let client = BackendClient::new(http_config(&url), None).unwrap();
        let error = client.dispatch(&event()).await.unwrap_err().to_string();
        assert!(error.contains("307"), "{error}");
        server.join().unwrap();
        // The target never receives the event.
        drop(target_server);
    }

    #[tokio::test]
    async fn sends_bearer_token_and_hmac_signature_over_the_exact_body() {
        let (url, server) = header_server();
        // PATH is the one variable every test environment sets.
        let secret = env::var("PATH").unwrap();
        let client = BackendClient::new(
            BackendConfig {
                auth_token_env: Some("PATH".to_owned()),
                hmac_secret_env: Some("PATH".to_owned()),
                ..http_config(&url)
            },
            None,
        )
        .unwrap();
        assert!(!format!("{client:?}").contains(&secret));
        client.dispatch(&event()).await.unwrap();
        let request = server.join().unwrap();
        let (head, body) = request.split_once("\r\n\r\n").unwrap();
        let header = |name: &str| {
            head.lines()
                .filter_map(|line| line.split_once(": "))
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.to_owned())
                .unwrap()
        };
        assert_eq!(header("authorization"), format!("Bearer {secret}"));
        assert_eq!(header("content-type"), "application/json");
        let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
        assert_eq!(
            header(SIGNATURE_HEADER),
            signature(&key, &header(TIMESTAMP_HEADER), body.as_bytes())
        );
    }

    /// Captures one raw request, including its headers.
    fn header_server() -> (String, std::thread::JoinHandle<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut buffer = [0; 4096];
            while !request.ends_with(b"\"raw\":{}}") {
                let count = stream.read(&mut buffer).unwrap();
                assert_ne!(count, 0);
                request.extend_from_slice(&buffer[..count]);
            }
            stream
                .write_all(response("204 No Content", "").as_bytes())
                .unwrap();
            String::from_utf8(request).unwrap()
        });
        (url, handle)
    }

    #[test]
    fn signature_matches_a_known_hmac_sha256_vector() {
        // Computed with: printf '1.{}' | openssl dgst -sha256 -hmac key
        let key = hmac::Key::new(hmac::HMAC_SHA256, b"key");
        assert_eq!(
            signature(&key, "1", b"{}"),
            "sha256=1ba6b8171186efc613e8bcc0cbdab2748f24984d7c5a84faa2637afa0e40d224"
        );
    }

    #[tokio::test]
    async fn warns_only_for_plain_http_to_non_loopback_hosts() {
        for (url, warned) in [
            ("http://127.0.0.1:1/", false),
            ("http://[::1]:1/", false),
            ("http://localhost/", false),
            ("https://backend.example/", false),
            ("http://backend.example/synthetic-secret", true),
        ] {
            let (_, logs) =
                capture_logs(async { BackendClient::new(http_config(url), None).unwrap() }).await;
            assert_eq!(logs.contains("unencrypted"), warned, "{url}: {logs}");
            assert!(!logs.contains("synthetic-secret"), "{logs}");
        }
    }

    #[tokio::test]
    async fn controls_subprocess_environment_and_working_directory() {
        let script = r#"cat >/dev/null; printf '{"messages":[{"text":"%s|%s|%s|%s"}]}' "${CARGO_MANIFEST_DIR-unset}" "${CARGO_PKG_NAME-unset}" "${EXTRA-unset}" "$PWD""#;
        let run = async |config: BackendConfig, withheld| {
            let client = BackendClient::new(config, withheld).unwrap();
            let batch = client.dispatch(&event()).await.unwrap();
            batch.messages[0].text.clone()
        };
        let inherited = run(
            BackendConfig {
                cwd: Some("/".into()),
                ..shell(script)
            },
            Some("CARGO_MANIFEST_DIR"),
        )
        .await;
        assert_eq!(inherited, "unset|relaykit|unset|/");

        let env = BTreeMap::from([
            ("EXTRA".to_owned(), "set".to_owned()),
            ("CARGO_MANIFEST_DIR".to_owned(), "explicit".to_owned()),
        ]);
        let isolated = run(
            BackendConfig {
                env,
                inherit_env: false,
                cwd: Some("/".into()),
                ..shell(script)
            },
            Some("CARGO_MANIFEST_DIR"),
        )
        .await;
        assert_eq!(isolated, "explicit|unset|set|/");
    }

    #[test]
    fn accepts_only_the_supported_reply_version() {
        assert!(parse_reply(br#"{"version":1,"messages":[]}"#, "reply").is_ok());
        let error = parse_reply(br#"{"version":2,"messages":[]}"#, "reply").unwrap_err();
        assert!(error.to_string().contains("unsupported protocol version"));
    }
}
