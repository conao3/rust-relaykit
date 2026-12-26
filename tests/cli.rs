use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
};

use serde_json::{Value, json};
use unicode_width::UnicodeWidthStr;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static SEQUENCE: AtomicUsize = AtomicUsize::new(0);
        loop {
            let path = std::env::temp_dir().join(format!(
                "relaykit-test-{}-{}",
                std::process::id(),
                SEQUENCE.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("could not create test directory: {error}"),
            }
        }
    }

    fn path(&self) -> PathBuf {
        self.0.join("relaykit.toml")
    }

    fn write(&self, text: &str) {
        fs::write(self.path(), text).unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn relaykit() -> Command {
    Command::new(env!("CARGO_BIN_EXE_relaykit"))
}

fn validate(path: &Path, token: Option<&str>, format: &str) -> Output {
    let mut command = relaykit();
    if let Some(token) = token {
        command.env("RELAYKIT_TEST_TOKEN", token);
    } else {
        command.env_remove("RELAYKIT_TEST_TOKEN");
    }
    command
        .env("RUST_LOG", "trace")
        .args([
            "gateway",
            "validate-config",
            "--debug",
            "--output",
            format,
            "--config-file",
        ])
        .arg(path)
        .output()
        .unwrap()
}

#[test]
fn validates_http_and_jsonl_without_contacting_or_starting_either_backend() {
    let fixture = Fixture::new();
    for (backend, mode) in [
        (
            r#"url = "http://127.0.0.1:1/opaque?secret=synthetic-marker""#,
            "http",
        ),
        (
            r#"command = ["./missing-test-backend", "synthetic-marker"]"#,
            "jsonl",
        ),
    ] {
        fixture.write(&format!(
            "[telegram]\ntoken_env = 'RELAYKIT_TEST_TOKEN'\n[backend]\n{backend}\n"
        ));
        let result = validate(&fixture.path(), Some("synthetic-marker"), "json");
        assert_eq!(result.status.code(), Some(0));
        assert_eq!(
            serde_json::from_slice::<Value>(&result.stdout).unwrap(),
            json!({"Valid": true, "Backend": mode})
        );
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(stderr.contains("parsed arguments"), "{stderr}");
        assert!(!stderr.contains("synthetic-marker"), "{stderr}");

        let result = validate(&fixture.path(), Some("synthetic-marker"), "text");
        assert_eq!(result.status.code(), Some(0));
        assert_eq!(
            String::from_utf8(result.stdout).unwrap(),
            format!("True\t{mode}\n")
        );

        let table_result = validate(&fixture.path(), Some("synthetic-marker"), "table");
        assert_eq!(table_result.status.code(), Some(0));
        let table_out = String::from_utf8(table_result.stdout).unwrap();
        let lines: Vec<&str> = table_out.lines().collect();
        assert!(lines.len() >= 5, "{table_out}");
        assert!(lines.last().unwrap().starts_with('+'));
        let widths: Vec<usize> = lines.iter().map(|line| line.width()).collect();
        assert!(
            widths.windows(2).all(|pair| pair[0] == pair[1]),
            "{table_out}"
        );
    }
}

#[test]
fn reports_invalid_configuration_without_printing_sensitive_values() {
    let fixture = Fixture::new();
    let result = validate(&fixture.path(), None, "json");
    assert_eq!(result.status.code(), Some(254));
    assert!(String::from_utf8_lossy(&result.stderr).contains("failed to read config file"));
    for (config, token, expected) in [
        (
            "[telegram]\ntoken = 'synthetic-marker",
            None,
            "invalid TOML config",
        ),
        (
            "[telegram]\ntoken = 'synthetic-marker'\nallowed_chat = ['123']\n[backend]\ncommand = ['sh']",
            None,
            "unknown key 'telegram.allowed_chat'",
        ),
        (
            "[telegram]\ntoken = 'synthetic-marker'",
            None,
            "missing required section [backend]",
        ),
        (
            "[telegram]\ntoken_env = 'RELAYKIT_TEST_TOKEN'\n[backend]\ncommand = ['sh']",
            None,
            "unset environment variable",
        ),
        (
            "[telegram]\ntoken_env = 'RELAYKIT_TEST_TOKEN'\n[backend]\ncommand = ['sh']",
            Some(""),
            "Telegram token is empty or contains invalid characters",
        ),
        (
            "[telegram]\ntoken = 'synthetic-marker/unsafe'\n[backend]\ncommand = ['sh']",
            None,
            "Telegram token is empty or contains invalid characters",
        ),
        (
            "[telegram]\ntoken = 'synthetic-marker'\npoll_timeout_seconds = 51\n[backend]\ncommand = ['sh']",
            None,
            "telegram.poll_timeout_seconds",
        ),
        (
            "[telegram]\ntoken = 'synthetic-marker'\n[backend]\nurl = 'file:///synthetic-marker'",
            None,
            "backend.url must be an absolute HTTP or HTTPS URL",
        ),
        (
            "[telegram]\ntoken = 'synthetic-marker'\n[backend]\ncommand = [' ']",
            None,
            "nonempty executable",
        ),
        (
            "[telegram]\ntoken = 'synthetic-marker'\n[backend]\ncommand = ['sh']\nurl = 'http://127.0.0.1'",
            None,
            "mutually exclusive",
        ),
    ] {
        fixture.write(config);
        let result = validate(&fixture.path(), token, "json");
        assert_eq!(result.status.code(), Some(254));
        assert!(result.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(stderr.contains(expected), "{stderr}");
        assert!(!stderr.contains("synthetic-marker"), "{stderr}");
    }
}

#[test]
fn cli_accepts_negative_chat_ids_and_rejects_invalid_thread_ids_before_loading_config() {
    let fixture = Fixture::new();
    let send = |thread_id| {
        relaykit()
            .args([
                "telegram",
                "send-message",
                "--chat-id",
                "-1001",
                "--text",
                "Hello",
                "--thread-id",
                thread_id,
                "--config-file",
            ])
            .arg(fixture.path())
            .output()
            .unwrap()
    };
    assert_eq!(send("bad").status.code(), Some(252));
    assert_eq!(send("0").status.code(), Some(252));
    assert_eq!(send("1").status.code(), Some(254));
}

#[test]
fn supports_help_at_every_command_level_and_version_flag() {
    let version = relaykit().arg("--version").output().unwrap();
    assert_eq!(version.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&version.stdout).starts_with("relaykit "),
        "{:?}",
        version.stdout
    );

    for args in [
        &["help"][..],
        &["gateway", "help"][..],
        &["telegram", "help"][..],
        &["gateway", "validate-config", "help"][..],
        &["telegram", "send-message", "help"][..],
        &["telegram", "get-me", "help"][..],
    ] {
        let out = relaykit().args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "failed for {args:?}");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("Usage:"),
            "missing Usage for {args:?}"
        );
        assert!(out.stderr.is_empty(), "unexpected stderr for {args:?}");
    }

    // `help` in an option value slot remains a literal string rather than triggering `--help`.
    let fixture = Fixture::new();
    let literal_help = relaykit()
        .args([
            "telegram",
            "send-message",
            "--chat-id",
            "1",
            "--text",
            "help",
            "--config-file",
        ])
        .arg(fixture.path())
        .output()
        .unwrap();
    assert_eq!(literal_help.status.code(), Some(254));
}

#[test]
fn file_values_and_piped_stdin_remain_literal_and_bounded() {
    let fixture = Fixture::new();
    let file = fixture.0.join("message.txt");
    fs::write(&file, "--synthetic-private-message\n").unwrap();
    let file_argument = format!("file://{}", file.display());
    let result = relaykit()
        .args([
            "--debug",
            "telegram",
            "send-message",
            "--chat-id",
            "1",
            "--text",
            &file_argument,
            "--config-file",
        ])
        .arg(fixture.path())
        .output()
        .unwrap();
    // Reaching the deliberately absent config proves that Clap accepted the
    // file content as the message, not as a second option.
    assert_eq!(result.status.code(), Some(254));
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(stderr.contains("failed to read config file"), "{stderr}");
    assert!(!stderr.contains("synthetic-private-message"), "{stderr}");

    // Single `file:///dev/stdin` reads from the inherited pipe without leaking payload.
    let mut piped = relaykit()
        .args([
            "--debug",
            "telegram",
            "send-message",
            "--chat-id",
            "1",
            "--text",
            "file:///dev/stdin",
            "--config-file",
        ])
        .arg(fixture.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    piped
        .stdin
        .take()
        .unwrap()
        .write_all(b"--synthetic-stdin-payload")
        .unwrap();
    let piped_out = piped.wait_with_output().unwrap();
    assert_eq!(piped_out.status.code(), Some(254));
    let piped_stderr = String::from_utf8_lossy(&piped_out.stderr);
    assert!(
        piped_stderr.contains("failed to read config file"),
        "{piped_stderr}"
    );
    assert!(
        !piped_stderr.contains("synthetic-stdin-payload"),
        "{piped_stderr}"
    );

    // Specifying `file:///dev/stdin` twice in one command fails with exit code 252.
    let mut twice = relaykit()
        .args([
            "telegram",
            "send-message",
            "--chat-id",
            "file:///dev/stdin",
            "--text",
            "file:///dev/stdin",
            "--config-file",
        ])
        .arg(fixture.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    twice.stdin.take().unwrap().write_all(b"123").unwrap();
    let twice_out = twice.wait_with_output().unwrap();
    assert_eq!(twice_out.status.code(), Some(252));

    // Oversized (> 1 MiB) paramfile fails with exit code 252.
    let big_file = fixture.0.join("oversized.txt");
    fs::write(&big_file, vec![b'x'; 1024 * 1024 + 1]).unwrap();
    let big_arg = format!("file://{}", big_file.display());
    let big_out = relaykit()
        .args([
            "telegram",
            "send-message",
            "--chat-id",
            "1",
            "--text",
            &big_arg,
            "--config-file",
        ])
        .arg(fixture.path())
        .output()
        .unwrap();
    assert_eq!(big_out.status.code(), Some(252));
}

#[test]
fn respects_explicit_rust_log_and_exits_cleanly_on_closed_stdout_pipe() {
    let fixture = Fixture::new();
    fixture.write("[telegram]\ntoken = '12345:valid_TOKEN'\n[backend]\ncommand = ['true']\n");

    let explicit_log = relaykit()
        .env("RUST_LOG", "relaykit=debug")
        .args(["gateway", "validate-config", "--config-file"])
        .arg(fixture.path())
        .output()
        .unwrap();
    assert_eq!(explicit_log.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&explicit_log.stderr).contains("parsed arguments"),
        "expected debug log when RUST_LOG=relaykit=debug without --debug"
    );

    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let broken_pipe = relaykit()
        .env_remove("RUST_LOG")
        .args([
            "gateway",
            "validate-config",
            "--output",
            "table",
            "--config-file",
        ])
        .arg(fixture.path())
        .stdout(Stdio::from(writer))
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert_eq!(broken_pipe.status.code(), Some(0));
    assert!(
        broken_pipe.stderr.is_empty(),
        "unexpected stderr on closed stdout: {}",
        String::from_utf8_lossy(&broken_pipe.stderr)
    );
}

/// Sends every request to a closed local port, so no test reaches Telegram.
fn offline(command: &mut Command) -> &mut Command {
    for name in ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"] {
        command.env(name, "http://127.0.0.1:1");
    }
    command.env_remove("NO_PROXY").env_remove("no_proxy")
}

#[test]
fn telegram_commands_do_not_need_a_backend_section() {
    let fixture = Fixture::new();
    fixture.write("[telegram]\ntoken = '1:synthetic-marker'\n");
    for args in [
        &["telegram", "get-me"][..],
        &[
            "telegram",
            "send-message",
            "--chat-id",
            "1",
            "--text",
            "<b>hi</b>",
            "--reply-to-message-id",
            "5",
            "--parse-mode",
            "HTML",
            "--disable-notification",
        ][..],
    ] {
        let result = offline(&mut relaykit())
            .args(args)
            .arg("--config-file")
            .arg(fixture.path())
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(254));
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(stderr.contains("connection failed"), "{stderr}");
        assert!(!stderr.contains("synthetic-marker"), "{stderr}");
    }
}

#[test]
fn no_paramfile_flag_and_variable_keep_file_values_literal() {
    let fixture = Fixture::new();
    let run = |flag: bool, variable: Option<&str>| {
        let mut command = relaykit();
        command.env_remove("RELAYKIT_NO_PARAMFILE");
        if let Some(value) = variable {
            command.env("RELAYKIT_NO_PARAMFILE", value);
        }
        command.args([
            "telegram",
            "send-message",
            "--chat-id",
            "1",
            "--text",
            "file:///nonexistent/relaykit",
        ]);
        if flag {
            command.arg("--no-paramfile");
        }
        command
            .arg("--config-file")
            .arg(fixture.path())
            .output()
            .unwrap()
            .status
            .code()
    };
    // 252 is a failed file read; 254 is the absent config, reached with the literal value.
    assert_eq!(run(false, None), Some(252));
    assert_eq!(run(false, Some("0")), Some(252));
    assert_eq!(run(false, Some("1")), Some(254));
    assert_eq!(run(true, None), Some(254));
}

#[cfg(unix)]
#[test]
fn stops_cleanly_and_reports_the_signal() {
    use std::io::{BufRead, BufReader};
    let fixture = Fixture::new();
    let discord = format!(
        "[discord]\nlisten='127.0.0.1:0'\npublic_key='{}'",
        "ff".repeat(32)
    );
    for platform in ["[telegram]\ntoken = '1:synthetic-marker'", &discord] {
        fixture.write(&format!("{platform}\n[backend]\ncommand = ['true']\n"));
        for signal in ["INT", "TERM"] {
            let mut child = offline(&mut relaykit())
                .env("RUST_LOG", "relaykit=info")
                .args(["gateway", "start-gateway", "--config-file"])
                .arg(fixture.path())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let mut stderr = BufReader::new(child.stderr.take().unwrap());
            let mut line = String::new();
            while !line.contains("gateway started") {
                line.clear();
                assert_ne!(stderr.read_line(&mut line).unwrap(), 0);
            }
            let killed = Command::new("sh")
                .args(["-c", &format!("kill -{signal} {}", child.id())])
                .status()
                .unwrap();
            assert!(killed.success());
            std::io::copy(&mut stderr, &mut std::io::sink()).unwrap();
            let output = child.wait_with_output().unwrap();
            assert_eq!(output.status.code(), Some(0));
            assert_eq!(
                serde_json::from_slice::<Value>(&output.stdout).unwrap(),
                json!({"StoppedBy": format!("SIG{signal}")})
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn webhook_gateway_survives_descriptor_exhaustion() {
    use std::{
        io::{BufRead, BufReader, Read},
        net::TcpStream,
        time::Duration,
    };
    struct Gateway(std::process::Child);
    impl Drop for Gateway {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let fixture = Fixture::new();
    fixture.write(&format!(
        "[discord]\nlisten='127.0.0.1:0'\npublic_key='{}'\n[backend]\ncommand = ['true']\n",
        "ff".repeat(32)
    ));
    let mut gateway = Gateway(
        Command::new("sh")
            .args(["-c", "ulimit -n 24; exec \"$@\"", "sh"])
            .arg(env!("CARGO_BIN_EXE_relaykit"))
            .args(["gateway", "start-gateway", "--config-file"])
            .arg(fixture.path())
            .env("RUST_LOG", "relaykit=info")
            .env("NO_COLOR", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut stderr = BufReader::new(gateway.0.stderr.take().unwrap());
    let mut wait_for = |expected: &str| {
        let mut line = String::new();
        while !line.contains(expected) {
            line.clear();
            assert_ne!(stderr.read_line(&mut line).unwrap(), 0, "{expected}");
        }
        line
    };
    let line = wait_for("gateway started");
    let address = line.split_once("listen=").unwrap().1.trim();
    let idle: Vec<_> = (0..24)
        .map(|_| TcpStream::connect(address).unwrap())
        .collect();
    wait_for("failed to accept webhook connection");
    drop(idle);

    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .write_all(b"POST / HTTP/1.1\r\nContent-Length: 0\r\n\r\n")
        .unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    assert!(reply.starts_with("HTTP/1.1 401"), "{reply}");
    assert!(gateway.0.try_wait().unwrap().is_none());
}

#[test]
fn validates_webhook_frontends_offline_and_rejects_mixed_platforms() {
    let fixture = Fixture::new();
    let discord = format!(
        "[discord]\nlisten='127.0.0.1:8080'\npublic_key='{}'",
        "ff".repeat(32)
    );
    let slack = "[slack]\nlisten='127.0.0.1:8081'\ntoken_env='RELAYKIT_TEST_TOKEN'\nsigning_secret_env='RELAYKIT_TEST_TOKEN'";
    for (config, code) in [
        (discord.clone(), 0),
        (slack.into(), 0),
        (format!("{discord}\n{slack}"), 254),
        (discord.replace("127.0.0.1", "0.0.0.0"), 254),
        (discord.replace(&"ff".repeat(32), "synthetic-marker"), 254),
        (format!("{slack}\nextra='synthetic-marker'"), 254),
    ] {
        fixture.write(&format!(
            "{config}\n[backend]\ncommand=['missing-backend']\n"
        ));
        let result = validate(&fixture.path(), Some("synthetic-marker"), "json");
        assert_eq!(result.status.code(), Some(code));
        assert!(!String::from_utf8_lossy(&result.stderr).contains("synthetic-marker"));
    }
}
