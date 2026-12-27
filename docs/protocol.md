# Protocol, Delivery, and Development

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
- For Telegram events, the rules below apply. For Discord and Slack, see [Discord and Slack webhooks](configuration.md#discord-and-slack-webhooks).
- `id` is unique per event: `telegram:{chat_id}:{message_id}`, with `:edit:{update_id}` appended for edits. Use it as an idempotency key.
- `update_type` is one of the `telegram.update_types` values. `sender` is `null` for channel posts.
- `raw` preserves the original Telegram message JSON object untouched (including fields such as `entities`, `photo`, and `reply_to_message`).

For a JSONL CLI backend (`backend.command`), `relaykit` spawns one backend process group per event, writes one normalized JSON object plus a newline to stdin, and closes stdin. Write at most one reply JSON object to stdout and exit with status `0`. Send backend logs to stderr, which `relaykit` inherits directly.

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

An empty or whitespace-only body, HTTP `204 No Content`, `{}`, or `{"messages": []}` sends no reply. A single final reply line without a trailing newline is also accepted for JSONL backends. Unknown top-level keys in a reply object log a warning naming only the key names without exposing values.

The JSON Schemas are the public contract: [relay-event.v1.schema.json](../schemas/relay-event.v1.schema.json) and [relay-reply.v1.schema.json](../schemas/relay-reply.v1.schema.json). The crate ships only the `relaykit` binary and has no Rust library API.

## Request signatures

With `backend.hmac_secret_env`, each HTTP request carries two headers:

- `X-Relaykit-Timestamp`: Unix time in seconds when the request was signed.
- `X-Relaykit-Signature`: `sha256=` followed by the lowercase hex HMAC-SHA256 of `<timestamp>.<raw request body>`.

Recompute the signature over the raw body, compare it in constant time, and reject old timestamps.

## Telegram delivery and routing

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

After CI passes on `master`, run [release.yml](../.github/workflows/release.yml) with a `patch`, `minor`, or `major` bump. The workflow bumps the crate version, runs the test suite and `cargo publish --locked --dry-run`, pushes the version commit and tag atomically, publishes to crates.io via OIDC Trusted Publishing, and creates a GitHub Release with generated notes.

```sh
gh workflow run release.yml --repo conao3/rust-relaykit --ref master -f version_bump=patch
```
