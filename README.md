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
<- {"version":1,"id":"telegram:-1001:123","platform":"telegram","update_id":"941","update_type":"message","chat":{"id":"-1001","kind":"supergroup","title":"Ops","username":null,"thread_id":"20"},"sender":{"id":"42","username":"alice","display_name":"Alice","is_bot":false},"message":{"id":"123","text":"hello","timestamp":1787518050},"raw":{...}}
-> {"messages":[{"text":"hello back","reply_to_message_id":"123"}]}
```

The name `relaykit` combines `relay` (forwarding chat events and replies across an HTTP or subprocess boundary) with `kit` (a small CLI for validating configuration, running the gateway, and sending outbound messages).

## Architecture

```text
Telegram Bot API, Discord interactions, or Slack Events API
  -> relaykit gateway start-gateway
  -> normalized JSON event
  -> HTTP or JSONL backend
  -> normalized reply JSON
  -> Telegram Bot API, Discord interaction webhook, or Slack Web API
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
{"version":1,"id":"telegram:123456:123","platform":"telegram","update_id":"941","update_type":"message","chat":{"id":"123456","kind":"dm","title":null,"username":"alice","thread_id":null},"sender":null,"message":{"id":"123","text":"hello","timestamp":1787518050},"raw":{"message_id":123,"date":1787518050,"chat":{"id":123456,"type":"private"},"text":"hello"}}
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

Validation checks the TOML syntax and schema, the token resolved from `token` or `token_env`, the backend secrets named by `auth_token_env` and `hmac_secret_env`, and the range of every setting. It doesn't contact Telegram or the HTTP backend, read `telegram.state_file`, execute `backend.command`, or check whether that executable is installed.

Start the gateway:

```sh
relaykit gateway start-gateway --config-file relaykit.toml
```

Send a single outbound Telegram message from the command line:

```sh
relaykit telegram send-message --config-file relaykit.toml --chat-id 123456 --text 'hello from relaykit'
```

`telegram` commands need only the `[telegram]` section; `[backend]` is optional for them.

## Discord and Slack webhooks

Choose exactly one platform section per gateway. Keep the same `[backend]` settings for all platforms. Run `relaykit gateway validate-config` and then `relaykit gateway start-gateway` with the same `--config-file`.

Publish an HTTPS URL through a local reverse proxy. Buffer requests and forward them to the loopback listener as HTTP/1.1 `POST /` with one `Content-Length`, preserving the body bytes and signature headers. The listener accepts up to 16 KiB of headers and 1 MiB of JSON per connection. It checks the signature and a five-minute timestamp window before decoding JSON. Keep the system clock synchronized.

### Discord interactions

Set the application's Interactions Endpoint URL to the public URL. Copy the 64 hexadecimal digits of the application's public key from the developer portal and register a slash command with a string option named `text`.

```toml
[discord]
listen = "127.0.0.1:8090"
public_key = "<application public key>"

[backend]
url = "http://127.0.0.1:8080/relaykit/events"
```

The gateway verifies Ed25519 signatures, answers Discord pings, and defers application commands before calling the backend. The event ID is `discord:{interaction_id}`. Both `update_id` and `message.id` contain the interaction ID. The command name supplies the text when the `text` option is absent. The gateway removes the interaction token from `raw`.

A thread's channel ID becomes `chat.thread_id`. The parent channel supplies `chat.id` when available. Replies stay in the interaction's channel or thread. A conflicting thread ID drops the reply, and `reply_to_message_id` has no effect. The gateway edits the deferred response, then sends follow-ups in chunks of up to 2000 UTF-16 code units with mentions disabled. An empty batch clears the deferred response. Allow time for delivery within Discord's 15-minute interaction token lifetime.

### Slack Events API

Install the app with `chat:write` and the history scopes for your message subscriptions. Set the bot token and signing secret in the named environment variables. Use the public URL as the Event Subscriptions Request URL and subscribe to the relevant message events, such as `message.channels` or `message.im`.

```toml
[slack]
listen = "127.0.0.1:8091"
token_env = "SLACK_BOT_TOKEN"
signing_secret_env = "SLACK_SIGNING_SECRET"

[backend]
command = ["python3", "agent.py"]
```

The gateway verifies Slack's HMAC-SHA256 signature, answers URL verification, and relays ordinary message events. Bot messages and messages with a subtype are ignored. The event ID is `slack:{event_id}`, `update_id` is the Slack event ID, and `raw` contains the inner event. The gateway preserves `ts` and `thread_ts` as strings in `message.id` and `chat.thread_id`. For `chat.postMessage`, the first available value among the reply's `thread_id`, the source thread, and `reply_to_message_id` selects the thread root. Omit all three for a channel post. HTTP 429 responses permit two retries with a valid `Retry-After` of up to 60 seconds.

Both webhooks use `update_type: "message"` and restrict replies to the source chat. They acknowledge before backend processing and remember up to 16,384 event IDs for ten minutes in memory. Up to 128 acknowledged events can wait or run at once. A full queue or a full cache returns HTTP 503 for new events, which are not remembered and can be sent again. Use the event ID for backend deduplication across restarts. A crash can lose acknowledged work. Set `backend.max_concurrency = 1` for serial processing. Higher values can process events from the same thread concurrently.

## Configuration

Unknown sections and keys are rejected (`deny_unknown_fields`) so typos such as `allowed_chat` fail closed instead of silently widening access. Config diagnostics report key paths, expected types, and line numbers without printing raw values.

| Key | Type | Default | Constraints and precedence |
|---|---|---|---|
| `telegram.token` | `string` (optional) | unset | Bot token (`[A-Za-z0-9:_-]+`). Takes precedence over `telegram.token_env` when non-empty; whitespace-only values fall back to `telegram.token_env`. |
| `telegram.token_env` | `string` (optional) | unset | Environment variable holding the bot token (must not contain `=` or NUL). Used when `telegram.token` is unset or whitespace-only. |
| `telegram.allowed_chats` | `array of strings` | `[]` | Incoming chat ID allowlist. When empty, `relaykit` accepts updates from all chats and logs a startup warning. |
| `telegram.allowed_reply_chats` | `array of strings` | `[]` | Chats other than the source chat that a backend reply may target with `chat_id`. Replies to any other chat are dropped and logged. |
| `telegram.poll_timeout_seconds` | `integer` | `30` | Telegram `getUpdates` long-poll timeout from `0` through `50` seconds (request deadline adds 10 seconds). |
| `telegram.update_types` | `array of strings` | `["message"]` | Update types to receive: `message`, `edited_message`, `channel_post`, `edited_channel_post`. |
| `telegram.forward_non_text` | `boolean` | `true` | Forward messages that have neither text nor a caption. |
| `telegram.ignore_bots` | `boolean` | `false` | Drop messages sent by bot accounts. |
| `telegram.typing_indicator` | `boolean` | `false` | Show the typing indicator in the source chat while the backend runs. |
| `telegram.split_long_messages` | `boolean` | `true` | Split backend replies longer than 4096 UTF-16 code units. When `false`, such replies are rejected. |
| `telegram.drop_pending_updates` | `boolean` | `false` | Discard updates that queued up before the gateway started. |
| `telegram.max_event_age_seconds` | `integer` (optional) | unset | Drop messages older than this when they are received. Edits use the edit time. |
| `telegram.state_file` | `string` (optional) | unset | JSON file that persists the polling offset. Its directory must exist, and only one gateway may use it. |
| `backend.url` | `string` (optional) | unset | Absolute `http://` or `https://` endpoint URL. Mutually exclusive with `backend.command`. Plain `http://` to a non-loopback host logs a warning. Redirects are not followed. |
| `backend.auth_token_env` | `string` (optional) | unset | Environment variable whose value is sent as `Authorization: Bearer <value>`. Requires `backend.url`. |
| `backend.hmac_secret_env` | `string` (optional) | unset | Environment variable holding the key for [request signatures](#request-signatures). Requires `backend.url`. |
| `backend.command` | `array of strings` (optional) | unset | Executable and arguments (`argv[0]` must be non-empty; no NUL characters). Mutually exclusive with `backend.url`. |
| `backend.env` | `table of strings` | `{}` | Environment variables set for `backend.command`. |
| `backend.inherit_env` | `boolean` | `true` | Pass the environment of `relaykit` to `backend.command`. When `false`, only `PATH` and `backend.env` are passed. |
| `backend.cwd` | `string` (optional) | unset | Working directory of `backend.command`. Use an absolute executable path or a name on `PATH` with it. |
| `backend.timeout_seconds` | `integer` | `30` | Deadline for one backend request or subprocess, from `1` through `900` seconds. |
| `backend.max_concurrency` | `integer` | `1` | Events processed at the same time, from `1` through `64`. |
| `backend.error_reply` | `string` (optional) | unset | Text sent to the source chat when the backend fails or times out. |

`backend.command` does not inherit the variables named by `telegram.token_env`, `slack.token_env`, or `slack.signing_secret_env`. Explicit `backend.env` entries take precedence.

## CLI

The CLI uses the AWS CLI grammar: `relaykit [global options] <command> <subcommand> [--parameter value ...]`.

| Command | Parameters | Output |
|---|---|---|
| `gateway validate-config` | `--config-file` (default `relaykit.toml`) | `{"Valid": true, "Backend": "http"}` (or `"jsonl"`) |
| `gateway start-gateway` | `--config-file` (default `relaykit.toml`) | Runs until `SIGINT` or `SIGTERM`, then prints `{"StoppedBy": "SIGINT"}` (or `"SIGTERM"`) |
| `telegram send-message` | `--config-file` (default `relaykit.toml`), `--chat-id`, `--text`, `--thread-id`, `--reply-to-message-id`, `--parse-mode HTML\|MarkdownV2\|Markdown`, `--disable-notification` | `{"ChatId": "...", "ThreadId": null, "MessageId": "..."}` |
| `telegram get-me` | `--config-file` (default `relaykit.toml`) | `{"Id": "...", "Username": "...", "FirstName": "...", "CanJoinGroups": true, "CanReadAllGroupMessages": false}` |

- Every parameter is a named `--kebab-case` option. `relaykit` takes no positional arguments; pass `--text=--value` when an inline value starts with `-`.
- Any option value starting with `file://` is replaced with the UTF-8 contents of that file (up to 1 MiB), for example `--text file://message.txt`. Use `file:///dev/stdin` at most once per command to read from inherited standard input.
- Pass `--no-paramfile` or set `RELAYKIT_NO_PARAMFILE=1` to keep `file://` values literal. Use it whenever `--text` holds untrusted input. An empty value, `0`, or `false` leaves expansion on.
- Global options: `--output json|text|table` (default `json`), `--debug` (forces `relaykit=debug` on stderr; otherwise `RUST_LOG` is honored when set, defaulting to `relaykit=info`), `--no-paramfile`, and `--version`.
- `help` works at every level: `relaykit help`, `relaykit gateway help`, `relaykit telegram help`, and every subcommand, such as `relaykit telegram send-message help`.
- Exit codes: `0` success, `252` CLI syntax or parameter error, `254` config failure, network failure reaching Telegram, or Telegram API rejection, `255` other internal failures.

## Backend event protocol

`relaykit` posts each normalized event (`snake_case` keys) to `backend.url` or writes it as one JSON line to `backend.command`:

```json
{
  "version": 1,
  "id": "telegram:123456:123",
  "platform": "telegram",
  "update_id": "941",
  "update_type": "message",
  "chat": {
    "id": "123456",
    "kind": "dm",
    "title": null,
    "username": "alice",
    "thread_id": null
  },
  "sender": {
    "id": "42",
    "username": "alice",
    "display_name": "Alice",
    "is_bot": false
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

- `version` is the protocol version. New properties can appear within version 1, so ignore properties you don't know.
For Telegram events, the following rules apply. For other platforms, see [Discord and Slack webhooks](#discord-and-slack-webhooks).

- `id` is unique per event: `telegram:{chat_id}:{message_id}`, with `:edit:{update_id}` appended for edits. Use it as an idempotency key.
- `update_type` is one of the `telegram.update_types` values. `sender` is `null` for channel posts.
- `raw` preserves the original Telegram message JSON object untouched (including fields such as `entities`, `photo`, and `reply_to_message`).

The backend returns zero or more replies:

```json
{
  "version": 1,
  "messages": [
    {
      "text": "hello back",
      "reply_to_message_id": "123"
    }
  ]
}
```

`version` is optional. `chat_id`, `thread_id`, and `reply_to_message_id` accept a string or an integer.

An empty or whitespace-only body, HTTP `204 No Content`, `{}`, or `{"messages": []}` sends no reply. Unknown top-level keys in a reply object log a warning naming only the key names without exposing values.

The JSON Schemas are the public contract: [relay-event.v1.schema.json](schemas/relay-event.v1.schema.json) and [relay-reply.v1.schema.json](schemas/relay-reply.v1.schema.json). The crate ships only the `relaykit` binary and has no Rust library API.

### Request signatures

With `backend.hmac_secret_env`, each HTTP request carries two headers:

- `X-Relaykit-Timestamp`: Unix time in seconds when the request was signed.
- `X-Relaykit-Signature`: `sha256=` followed by the lowercase hex HMAC-SHA256 of `<timestamp>.<raw request body>`.

Recompute the signature over the raw body, compare it in constant time, and reject old timestamps.

### Telegram delivery and routing

- Replies default to the source event's `chat.id` and `chat.thread_id`. If a reply specifies a different `chat_id`, the source topic isn't inherited; set `thread_id` explicitly to target a forum topic in that chat. `thread_id` and `reply_to_message_id` must be positive 64-bit integers. `telegram.allowed_chats` filters incoming updates only; `telegram.allowed_reply_chats` controls replies to other chats.
- Replies longer than 4096 UTF-16 code units are split at the last newline in each window, then the last whitespace, then a character boundary. Only the first part carries `reply_to_message_id`.
- Events from one chat, or one forum topic, run in order. With `backend.max_concurrency` above `1`, different chats and topics run at the same time.
- Each event is delivered at most once: its offset is claimed, and written to `telegram.state_file` when set, before the backend runs. A crash can lose events that were received but not finished.
- A state file older than 6 days is ignored because Telegram can restart update IDs after a week without updates. A state file from another bot stops the gateway with exit code `254`.
- `getUpdates` items are decoded individually: a malformed message entry is logged by `update_id` and skipped while advancing the offset so a bad item can't stall subsequent updates.
- Poll failures back off exponentially from 2 to 30 seconds and reset after a successful poll. `401 Unauthorized` stops the gateway immediately with exit code `254`. `409 Conflict` logs a dedicated warning when another consumer polls the same bot token. `429 Too Many Requests` honors Telegram's `retry_after` window on polling (capped at 300 seconds) and retries `sendMessage` up to 2 times when `retry_after` is at most 30 seconds.
- On `SIGINT` or `SIGTERM`, `relaykit` interrupts idle polling or backoff sleeps immediately, finishes in-flight events and any received events that Telegram won't deliver again, sends one non-blocking `getUpdates` (`timeout = 0`, `limit = 1`) to acknowledge the last processed offset, and exits with status `0`. Allow at least `backend.timeout_seconds` before a supervisor kills the process.
- Diagnostics and logs omit bot tokens, message text, raw TOML lines, and upstream error `description` strings. Avoid writing secrets to a JSONL backend's stderr.

## Limitations

- Outbound Telegram messages must contain non-whitespace text and fit within 4096 UTF-16 code units. `relaykit` rejects empty messages locally. `telegram send-message` also rejects longer text, unless `--parse-mode` is set, in which case Telegram applies the limit after parsing the markup.
- Each backend reply is limited to 1 MiB. Telegram API responses are capped at 16 MiB, and `file://` CLI parameter files are capped at 1 MiB.
- Non-text Telegram messages without captions arrive with `message.text: null` while keeping all original Telegram fields in `raw`. Update types outside `telegram.update_types` advance the poll offset without dispatching an event.
- Exit code `254` is returned whenever configuration loading or validation fails, when Telegram cannot be reached over the network, or when Telegram rejects an API call (including `401 Unauthorized` during gateway polling).

## Development

Use the Nix flake for formatting, linting, testing, and building:

```sh
nix fmt -- --ci
nix develop --command make check
nix flake check --show-trace
nix build --no-link
```

`lean/` holds Lean 4 specifications with proofs for reply routing, polling offsets, identifier validation, and table layout. `make check` builds the proofs and replays the vectors they generate against the Rust code. After changing a specification, run `make lean-vectors`.

## Release

After CI passes on `master`, run [release.yml](.github/workflows/release.yml) with a `patch`, `minor`, or `major` bump. The workflow bumps the crate version, runs the test suite and `cargo publish --locked --dry-run`, pushes the version commit and tag atomically, publishes to crates.io via OIDC Trusted Publishing, and creates a GitHub Release with generated notes.

```sh
gh workflow run release.yml --repo conao3/rust-relaykit --ref master -f version_bump=patch
```

## License

Apache-2.0. See [LICENSE](LICENSE).
