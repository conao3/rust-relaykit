<p align="center">
  <img src="https://raw.githubusercontent.com/conao3/rust-relaykit/master/docs/assets/banner.png" alt="relaykit: a language-neutral communication gateway for AI agents" width="880">
</p>

<p align="center"><strong>A language-neutral communication gateway for AI agents</strong></p>

<p align="center">
  <a href="https://crates.io/crates/relaykit"><img src="https://img.shields.io/crates/v/relaykit" alt="crates.io"></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/conao3/rust-relaykit" alt="License: Apache-2.0"></a>
  <a href="Cargo.toml"><img src="https://img.shields.io/badge/Rust-edition%202024-orange" alt="Rust edition 2024"></a>
  <a href="flake.nix"><img src="https://img.shields.io/badge/Nix-flake-5277C3?logo=nixos&logoColor=white" alt="Nix flake"></a>
  <a href="https://github.com/conao3/rust-relaykit/stargazers"><img src="https://img.shields.io/github/stars/conao3/rust-relaykit?style=flat" alt="GitHub stars"></a>
</p>

<p align="center">
  <a href="#install">Install</a> |
  <a href="#quick-start">Quick start</a> |
  <a href="#configuration">Configuration</a> |
  <a href="#cli">CLI</a> |
  <a href="#backend-event-protocol">Backend protocol</a> |
  <a href="#limitations">Limitations</a> |
  <a href="#development">Development</a>
</p>

# relaykit

**Problem**: Connecting an AI agent to Telegram usually pulls a language-specific bot SDK, long-polling offsets, rate-limit retries, and bot credentials directly into your agent codebase.

**Solution**: Run `relaykit` in front of any HTTP server or stdin/stdout script so your agent needs no platform SDK and only exchanges normalized JSON:

```sh
relaykit gateway start-gateway --config-file relaykit.toml
```

**Before / After**:

```text
# Before: your agent tracks Telegram offsets, 429 retry_after windows, and raw Bot API envelopes
POST https://api.telegram.org/bot<TOKEN>/getUpdates {"offset":941,"timeout":30,"allowed_updates":["message"]}
POST https://api.telegram.org/bot<TOKEN>/sendMessage {"chat_id":-1001,"message_thread_id":20,"reply_parameters":{"message_id":123},"text":"hello back"}

# After: your agent receives one normalized JSON event and returns one JSON reply
<- {"id":"telegram:123","platform":"telegram","chat":{"id":"-1001","kind":"supergroup","title":"Ops","thread_id":"20"},"sender":{"id":"42","username":"alice","display_name":"Alice"},"message":{"id":"123","text":"hello","timestamp":1787518050},"raw":{...}}
-> {"messages":[{"text":"hello back","reply_to_message_id":"123"}]}
```

The name `relaykit` combines `relay` (forwarding chat events and replies across an HTTP or subprocess boundary) with `kit` (a small CLI for validating configuration, running the gateway, and sending outbound messages).

## Architecture

```text
Telegram Bot API
  -> relaykit gateway start-gateway
  -> normalized JSON event
  -> HTTP or JSONL backend
  -> normalized reply JSON
  -> Telegram Bot API
```

You can write the backend in any language that accepts HTTP JSON requests, or as a command that reads one JSON line on stdin and writes one JSON reply on stdout.

## Install

Install the `relaykit` binary from crates.io with Cargo:

```sh
cargo install relaykit
```

Or install and run it with Nix:

```sh
nix profile install github:conao3/rust-relaykit
nix run github:conao3/rust-relaykit -- --version
```

## Quick start

Create `relaykit.toml` for an HTTP backend:

```toml
[telegram]
token_env = "TELEGRAM_BOT_TOKEN"
allowed_chats = ["123456"]

[backend]
url = "http://127.0.0.1:8080/relaykit/events"
```

For a JSONL CLI backend, set `command` instead of `url`:

```toml
[telegram]
token_env = "TELEGRAM_BOT_TOKEN"
allowed_chats = ["123456"]

[backend]
command = ["python3", "agent.py"]
```

`relaykit` spawns one backend process group per event, writes one normalized JSON object plus a newline to stdin, and closes stdin. Write at most one reply JSON object to stdout and exit with status `0`. Send backend logs to stderr, which `relaykit` inherits directly.

Backend stdin JSONL:

```json
{"id":"telegram:123","platform":"telegram","chat":{"id":"123456","kind":"dm","title":null,"thread_id":null},"sender":null,"message":{"id":"123","text":"hello","timestamp":1787518050},"raw":{"message_id":123,"date":1787518050,"chat":{"id":123456,"type":"private"},"text":"hello"}}
```

Backend stdout JSONL:

```json
{"messages":[{"text":"hello back","chat_id":null,"thread_id":null,"reply_to_message_id":"123"}]}
```

To send no reply, write an empty line, `{}` / `{"messages":[]}`, or no output at all. A single final reply line without a trailing newline is also accepted.

Validate the config locally before starting the gateway:

```sh
relaykit gateway validate-config --config-file relaykit.toml
```

Validation checks the TOML syntax and schema, the token resolved from `token` or `token_env`, `poll_timeout_seconds`, and the backend settings. It doesn't contact Telegram or the HTTP backend, execute `backend.command`, or check whether that executable is installed.

Start the gateway:

```sh
relaykit gateway start-gateway --config-file relaykit.toml
```

Send a single outbound Telegram message from the command line:

```sh
relaykit telegram send-message --config-file relaykit.toml --chat-id 123456 --text 'hello from relaykit'
```

## Configuration

Unknown sections and keys are rejected (`deny_unknown_fields`) so typos such as `allowed_chat` fail closed instead of silently widening access. Config diagnostics report key paths, expected types, and line numbers without printing raw values.

| Key | Type | Default | Constraints and precedence |
|---|---|---|---|
| `telegram.token` | `string` (optional) | unset | Bot token (`[A-Za-z0-9:_-]+`). Takes precedence over `telegram.token_env` when non-empty; whitespace-only values fall back to `telegram.token_env`. |
| `telegram.token_env` | `string` (optional) | unset | Environment variable holding the bot token (must not contain `=` or NUL). Used when `telegram.token` is unset or whitespace-only. |
| `telegram.allowed_chats` | `array of strings` | `[]` | Incoming chat ID allowlist. When empty, `relaykit` accepts updates from all chats and logs a startup warning. |
| `telegram.poll_timeout_seconds` | `integer` | `30` | Telegram `getUpdates` long-poll timeout from `0` through `50` seconds (request deadline adds 10 seconds). |
| `backend.url` | `string` (optional) | unset | Absolute `http://` or `https://` endpoint URL. Mutually exclusive with `backend.command`. |
| `backend.command` | `array of strings` (optional) | unset | Executable and arguments (`argv[0]` must be non-empty; no NUL characters). Mutually exclusive with `backend.url`. |

## CLI

The CLI uses the AWS CLI grammar: `relaykit [global options] <command> <subcommand> [--parameter value ...]`.

| Command | Parameters | Output |
|---|---|---|
| `gateway validate-config` | `--config-file` (default `relaykit.toml`) | `{"Valid": true, "Backend": "http"}` (or `"jsonl"`) |
| `gateway start-gateway` | `--config-file` (default `relaykit.toml`) | Runs until `SIGINT`, then prints `{"StoppedBy": "SIGINT"}` |
| `telegram send-message` | `--config-file` (default `relaykit.toml`), `--chat-id`, `--text`, `--thread-id` | `{"ChatId": "...", "ThreadId": null, "MessageId": "..."}` |

- Every parameter is a named `--kebab-case` option. `relaykit` takes no positional arguments; pass `--text=--value` when an inline value starts with `-`.
- Any option value starting with `file://` is replaced with the UTF-8 contents of that file (up to 1 MiB), for example `--text file://message.txt`. Use `file:///dev/stdin` at most once per command to read from inherited standard input.
- Global options: `--output json|text|table` (default `json`), `--debug` (forces `relaykit=debug` on stderr; otherwise `RUST_LOG` is honored when set, defaulting to `relaykit=info`), and `--version`.
- `help` works at every level: `relaykit help`, `relaykit gateway help`, `relaykit telegram help`, `relaykit gateway validate-config help`, and `relaykit telegram send-message help`.
- Exit codes: `0` success, `252` CLI syntax or parameter error, `254` config failure, network failure reaching Telegram, or Telegram API rejection, `255` other internal failures.

## Backend event protocol

`relaykit` posts each normalized event (`snake_case` keys) to `backend.url` or writes it as one JSON line to `backend.command`:

```json
{
  "id": "telegram:123",
  "platform": "telegram",
  "chat": {
    "id": "123456",
    "kind": "dm",
    "title": null,
    "thread_id": null
  },
  "sender": {
    "id": "42",
    "username": "alice",
    "display_name": "Alice"
  },
  "message": {
    "id": "123",
    "text": "hello",
    "timestamp": 1787518050
  },
  "raw": {
    "message_id": 123,
    "date": 1787518050,
    "chat": {
      "id": 123456,
      "type": "private"
    },
    "text": "hello"
  }
}
```

`raw` preserves the original Telegram `message` JSON object untouched (including fields such as `entities`, `photo`, and `reply_to_message`).

The backend returns zero or more replies:

```json
{
  "messages": [
    {
      "text": "hello back",
      "reply_to_message_id": "123"
    }
  ]
}
```

An empty or whitespace-only body, HTTP `204 No Content`, `{}`, or `{"messages": []}` sends no reply. Unknown top-level keys in a reply object log a warning naming only the key names without exposing values.

### Delivery and routing

- Replies default to the source event's `chat.id` and `chat.thread_id`. If a reply specifies a different `chat_id`, the source topic isn't inherited; set `thread_id` explicitly to target a forum topic in that chat. `thread_id` and `reply_to_message_id` must be positive 64-bit integers. `telegram.allowed_chats` filters incoming updates only.
- `getUpdates` items are decoded individually: a malformed message entry is logged by `update_id` and skipped while advancing the offset so a bad item can't stall subsequent updates.
- Poll failures back off exponentially from 2 to 30 seconds and reset after a successful poll. `401 Unauthorized` stops the gateway immediately with exit code `254`. `409 Conflict` logs a dedicated warning when another consumer polls the same bot token. `429 Too Many Requests` honors Telegram's `retry_after` window on polling (capped at 300 seconds) and retries `sendMessage` up to 2 times when `retry_after` is at most 30 seconds.
- On `SIGINT`, `relaykit` interrupts idle polling or backoff sleeps immediately, waits for any in-flight event dispatch and reply delivery to finish, sends one non-blocking `getUpdates` (`timeout = 0`, `limit = 1`) to acknowledge the last processed offset, and prints `{"StoppedBy": "SIGINT"}`.
- Diagnostics and logs omit bot tokens, message text, raw TOML lines, and upstream error `description` strings. Avoid writing secrets to a JSONL backend's stderr.

## Limitations

- Outbound Telegram messages must contain non-whitespace text and fit within 4096 UTF-16 code units. `relaykit` rejects empty or longer messages locally before calling Telegram and doesn't split oversized messages automatically.
- Each HTTP backend request and JSONL subprocess execution has a fixed 30-second deadline and a 1 MiB reply limit. Telegram API responses are capped at 16 MiB, and `file://` CLI parameter files are capped at 1 MiB.
- Events run sequentially in ascending `update_id` order. Non-text Telegram messages without captions arrive with `message.text: null` while keeping all original Telegram fields in `raw`. Non-message updates advance the poll offset without dispatching an event.
- Exit code `254` is returned whenever configuration loading or validation fails, when Telegram cannot be reached over the network, or when Telegram rejects an API call (including `401 Unauthorized` during gateway polling).

## Development

Use the Nix flake for formatting, linting, testing, and building:

```sh
nix fmt -- --ci
nix develop --command make check
nix flake check --show-trace
nix build --no-link
```

## Release

After CI passes on `master`, run [release.yml](.github/workflows/release.yml) with a `patch`, `minor`, or `major` bump. The workflow bumps the crate version, runs the test suite and `cargo publish --locked --dry-run`, pushes the version commit and tag atomically, publishes to crates.io via OIDC Trusted Publishing, and creates a GitHub Release with generated notes.

```sh
gh workflow run release.yml --repo conao3/rust-relaykit --ref master -f version_bump=patch
```

## License

Apache-2.0. See [LICENSE](LICENSE).
