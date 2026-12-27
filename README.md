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
  <a href="#quick-start">Quick Start</a> |
  <a href="#before-and-after">Before and After</a> |
  <a href="#architecture">Architecture</a> |
  <a href="#highlights">Highlights</a> |
  <a href="#documentation">Documentation</a> |
  <a href="#license">License</a>
</p>

# relaykit

Connecting an AI agent to Telegram, Discord, or Slack usually pulls platform-specific bot SDKs, long-polling offsets, webhook signature verification, rate-limit retries, and bot tokens directly into your agent codebase.

`relaykit` runs in front of any HTTP server or stdin/stdout script so your agent needs zero platform SDKs and exchanges only normalized v1 JSON events and replies ([relay-event.v1.schema.json](schemas/relay-event.v1.schema.json), [relay-reply.v1.schema.json](schemas/relay-reply.v1.schema.json)).

## Quick Start

Install from crates.io (or with Nix via `nix profile install github:conao3/rust-relaykit`):

```sh
cargo install relaykit
```

Create `relaykit.toml` pointing to an HTTP endpoint (or set `command = ["python3", "agent.py"]` for a JSONL subprocess backend):

```toml
[telegram]
token_env = "TELEGRAM_BOT_TOKEN"
allowed_chats = ["123456"]

[backend]
url = "http://127.0.0.1:8080/relaykit/events"
```

Validate the configuration locally and start the gateway:

```sh
relaykit gateway validate-config --config-file relaykit.toml
relaykit gateway start-gateway --config-file relaykit.toml
```

Send a one-off outbound Telegram message from the CLI:

```sh
relaykit telegram send-message --config-file relaykit.toml --chat-id 123456 --text 'hello from relaykit'
```

## Before and After

```text
# Before: your agent tracks Telegram offsets, 429 retry_after windows, and raw Bot API envelopes
POST https://api.telegram.org/bot<TOKEN>/getUpdates {"offset":941,"timeout":30,"allowed_updates":["message"]}
POST https://api.telegram.org/bot<TOKEN>/sendMessage {"chat_id":-1001,"message_thread_id":20,"reply_parameters":{"message_id":123},"text":"hello back"}

# After: your agent receives one normalized JSON event and returns one JSON reply
<- {"version":1,"id":"telegram:-1001:123","platform":"telegram","update_id":"941","update_type":"message","chat":{"id":"-1001","kind":"supergroup","title":"Ops","username":null,"thread_id":"20"},"sender":{"id":"42","username":"alice","display_name":"Alice","is_bot":false},"message":{"id":"123","text":"hello","timestamp":1787518050},"raw":{...}}
-> {"messages":[{"text":"hello back","reply_to_message_id":"123"}]}
```

## Architecture

```text
Telegram Bot API, Discord interactions, or Slack Events API
  -> relaykit gateway start-gateway
  -> normalized JSON event
  -> HTTP or JSONL backend
  -> normalized reply JSON
  -> Telegram Bot API, Discord interaction webhook, or Slack Web API
```

## Highlights

- **Three chat platforms, one contract:** Supports Telegram Bot API long-polling, Discord interactions (Ed25519 signature verification), and Slack Events API (HMAC-SHA256 verification).
- **Any backend language:** Deliver events to an HTTP endpoint (with optional Bearer token and HMAC-SHA256 request signatures) or spawn a JSONL stdin/stdout command per event.
- **Fail-closed configuration and secret hygiene:** Rejects unknown TOML keys (`deny_unknown_fields`), strips platform tokens from subprocess environments, and keeps secrets out of logs.
- **Safe delivery controls:** Handles 429 backoff, message chunking (4096 UTF-16 code units on Telegram, 2000 on Discord), per-chat ordering, offset state persistence, and clean `SIGINT`/`SIGTERM` shutdown.
- **Formally checked core:** `lean/` holds Lean 4 proofs for reply routing, polling offsets, identifier validation, and table layout verified against Rust test vectors in CI.

## Documentation

- [Configuration and CLI](docs/configuration.md): Discord interactions and Slack Events API setup, full `relaykit.toml` configuration table, CLI subcommands, global flags, and exit codes.
- [Protocol, Delivery, and Development](docs/protocol.md): v1 event and reply JSON formats, HMAC request signatures, Telegram delivery and routing behavior, limitations, Lean 4 verification, and release workflow.

## License

Apache-2.0. See [LICENSE](LICENSE).
