use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
};

use serde_json::{Value, json};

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
    let help = relaykit()
        .args(["gateway", "validate-config", "help"])
        .output()
        .unwrap();
    assert_eq!(help.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&help.stdout).contains("Validate configuration"));
}

#[test]
fn file_values_remain_literal_and_are_not_logged_in_debug_mode() {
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
}
