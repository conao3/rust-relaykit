<p align="center">
  <img src="docs/assets/banner.png" alt="relaykit, a language-neutral communication gateway for AI agents" width="880">
</p>

<p align="center"><strong>A language-neutral communication gateway for AI agents</strong></p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/github/license/conao3/rust-relaykit" alt="License: Apache-2.0"></a>
  <a href="Cargo.toml"><img src="https://img.shields.io/badge/Rust-edition%202024-orange" alt="Rust edition 2024"></a>
  <a href="https://github.com/conao3/rust-relaykit/stargazers"><img src="https://img.shields.io/github/stars/conao3/rust-relaykit?style=flat" alt="GitHub stars"></a>
</p>

<p align="center">
  <a href="#install">Install</a> |
  <a href="#quick-start">Quick start</a> |
  <a href="#cli">CLI</a> |
  <a href="#backend-event-protocol">Backend protocol</a> |
  <a href="#development">Development</a>
</p>

# relaykit

relaykit connects messaging platforms to an AI agent backend that you write in any language. relaykit and your backend talk through small JSON protocols, so your application depends on no platform SDK.

The first-party platform adapter is Telegram. relaykit polls the Telegram Bot API, sends each message to your backend as a normalized JSON event, and posts your backend's replies back to the chat.

## Architecture

```text
Telegram Bot API
  -> relaykit gateway start-gateway
  -> normalized JSON event
  -> HTTP backend
  -> normalized reply JSON
  -> Telegram Bot API
```

You can write the backend in any language that receives HTTP JSON. A command that reads and writes JSON lines on stdin and stdout also works as a backend.

## Install

relaykit is a Rust crate with one binary, `relaykit`. Build and install it with Cargo:

```sh
cargo install relaykit
```

## Quick start

Create a config file:

```toml
[telegram]
token_env = "TELEGRAM_BOT_TOKEN"

[backend]
url = "http://127.0.0.1:8080/relaykit/events"
```

For a JSONL CLI backend, set `command` instead of `url`:

```toml
[telegram]
token_env = "TELEGRAM_BOT_TOKEN"

[backend]
command = ["python3", "agent.py"]
```

relaykit starts one backend process per event, writes one normalized JSON object plus a newline to stdin, then closes stdin. Write at most one reply object to stdout and then exit successfully. Send diagnostics to stderr, which relaykit inherits without filtering.

Backend stdin JSONL:

```json
{"id":"telegram:123","platform":"telegram","chat":{"id":"123456","kind":"dm","title":null,"thread_id":null},"sender":null,"message":{"id":"123","text":"hello","timestamp":1787518050},"raw":{}}
```

Backend stdout JSONL:

```json
{"messages":[{"text":"hello back","chat_id":null,"thread_id":null,"reply_to_message_id":"123"}]}
```

To send no reply, the backend writes an empty line or no output. A single final reply without a newline is also accepted.

Validate the config locally before starting the gateway:

```sh
relaykit gateway validate-config --config-file relaykit.toml
```

Validation checks the TOML, the token value resolved from the config or environment, the poll timeout, and the backend settings. It does not contact Telegram or the HTTP backend, run the configured command, or check whether that executable exists. It cannot verify that a token is accepted by Telegram.

Run relaykit:

```sh
relaykit gateway start-gateway --config-file relaykit.toml
```

Send an outbound Telegram message from the command line:

```sh
relaykit telegram send-message --config-file relaykit.toml --chat-id 123456 --text 'hello from relaykit'
```

## CLI

The CLI takes input in the AWS CLI grammar: `relaykit [global options] <command> <subcommand> [--parameter value ...]`.

| Command | Parameters | Output |
|---|---|---|
| `gateway validate-config` | `--config-file` (default `relaykit.toml`) | `{"Valid": true, "Backend": "http"}` (or `"jsonl"`) |
| `gateway start-gateway` | `--config-file` (default `relaykit.toml`) | Runs until SIGINT, then prints `{"StoppedBy": "SIGINT"}` |
| `telegram send-message` | `--config-file` (default `relaykit.toml`), `--chat-id`, `--text`, `--thread-id` | `{"ChatId": "...", "ThreadId": null, "MessageId": "..."}` |

- Each parameter is a named `--kebab-case` option. relaykit takes no positional arguments.
- relaykit replaces a value starting with `file://` with the content of that file (for example `--text file://message.txt`). Read stdin with `file:///dev/stdin`.
- Global options: `--output json|text|table` (default `json`), `--debug` (debug logs on stderr), `--version`.
- `help` works at each level: `relaykit help`, `relaykit telegram help`, `relaykit telegram send-message help`.
- `gateway start-gateway` runs as a long-lived process. It writes its logs to stderr and prints its result when it stops.
- Exit codes: `0` success, `252` syntax or parameter error, `254` relaykit cannot read the config, the config is incomplete, or Telegram rejected the call, `255` other failures.

## Backend event protocol

relaykit posts a normalized event to the configured backend URL:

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
  "raw": { }
}
```

The backend may return replies in the response body:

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

An empty or whitespace-only body, `204 No Content`, or an empty `messages` list means no reply. HTTP backends must use an absolute HTTP or HTTPS URL. The HTTP backend request and the JSONL subprocess each have a 30-second deadline. A backend reply may be at most 1 MiB (including framing bytes).

### Delivery and routing

- By default a reply goes to the event's chat and topic. If the backend supplies a different `chat_id`, the event's topic is not reused. Specify `thread_id` to target a topic in the new chat. Topic IDs and reply message IDs must be positive integers; invalid IDs cause a delivery error instead of silently sending without the requested topic or reply. `telegram.allowed_chats` filters *incoming* updates only.
- Failed Telegram polls retry with a delay that grows from 2 to 30 seconds and resets after a successful poll. The `telegram.poll_timeout_seconds` setting accepts 0 through 50 seconds (default 30); the request deadline allows another 10 seconds.
- A failed backend call or reply is logged and relaykit moves on to the next update. It does not automatically retry the failed event or send later replies from the same batch after a delivery failure. This avoids replaying operations with uncertain outcomes. relaykit keeps the poll offset in memory and acknowledges it on the next poll; restart or interruption before acknowledgement can still lead to redelivery.
- relaykit's diagnostics omit raw argument values and upstream response bodies. Do not write secrets to a JSONL backend's stderr.

## Development

Use the Nix dev shell for Rust tooling:

```sh
nix flake check --show-trace
nix develop -c cargo fmt --check
nix develop -c cargo check
nix develop -c cargo clippy --all-targets -- -D warnings
nix develop -c cargo test
```

## Release

After CI passes on `master`, run [release.yml](.github/workflows/release.yml)
with a `patch`, `minor`, or `major` bump. The workflow verifies the package,
pushes the version commit and tag together, publishes to crates.io using
OIDC Trusted Publishing, and creates a GitHub Release with generated notes.

```sh
gh workflow run release.yml --repo conao3/rust-relaykit --ref master -f version_bump=patch
```

## License

Apache-2.0. See [LICENSE](LICENSE).
