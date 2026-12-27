# Configuration and CLI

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

## Configuration reference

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
| `backend.hmac_secret_env` | `string` (optional) | unset | Environment variable holding the key for [request signatures](protocol.md#request-signatures). Requires `backend.url`. |
| `backend.command` | `array of strings` (optional) | unset | Executable and arguments (`argv[0]` must be non-empty; no NUL characters). Mutually exclusive with `backend.url`. |
| `backend.env` | `table of strings` | `{}` | Environment variables set for `backend.command`. |
| `backend.inherit_env` | `boolean` | `true` | Pass the environment of `relaykit` to `backend.command`. When `false`, only `PATH` and `backend.env` are passed. |
| `backend.cwd` | `string` (optional) | unset | Working directory of `backend.command`. Use an absolute executable path or a name on `PATH` with it. |
| `backend.timeout_seconds` | `integer` | `30` | Deadline for one backend request or subprocess, from `1` through `900` seconds. |
| `backend.max_concurrency` | `integer` | `1` | Events processed at the same time, from `1` through `64`. |
| `backend.error_reply` | `string` (optional) | unset | Text sent to the source chat when the backend fails or times out. |

`backend.command` does not inherit the variables named by `telegram.token_env`, `slack.token_env`, or `slack.signing_secret_env`. Explicit `backend.env` entries take precedence.

Validation (`relaykit gateway validate-config`) checks the TOML syntax and schema, the token resolved from `token` or `token_env`, the backend secrets named by `auth_token_env` and `hmac_secret_env`, and the range of every setting. It doesn't contact Telegram or the HTTP backend, read `telegram.state_file`, execute `backend.command`, or check whether that executable is installed.

## CLI

The CLI uses the AWS CLI grammar: `relaykit [global options] <command> <subcommand> [--parameter value ...]`.

| Command | Parameters | Output |
|---|---|---|
| `gateway validate-config` | `--config-file` (default `relaykit.toml`) | `{"Valid": true, "Backend": "http"}` (or `"jsonl"`) |
| `gateway start-gateway` | `--config-file` (default `relaykit.toml`) | Runs until `SIGINT` or `SIGTERM`, then prints `{"StoppedBy": "SIGINT"}` (or `"SIGTERM"`) |
| `telegram send-message` | `--config-file` (default `relaykit.toml`), `--chat-id`, `--text`, `--thread-id`, `--reply-to-message-id`, `--parse-mode HTML\|MarkdownV2\|Markdown`, `--disable-notification` | `{"ChatId": "...", "ThreadId": null, "MessageId": "..."}` |
| `telegram get-me` | `--config-file` (default `relaykit.toml`) | `{"Id": "...", "Username": "...", "FirstName": "...", "CanJoinGroups": true, "CanReadAllGroupMessages": false}` |

`telegram` commands need only the `[telegram]` section; `[backend]` is optional for them.

- Every parameter is a named `--kebab-case` option. `relaykit` takes no positional arguments; pass `--text=--value` when an inline value starts with `-`.
- Any option value starting with `file://` is replaced with the UTF-8 contents of that file (up to 1 MiB), for example `--text file://message.txt`. Use `file:///dev/stdin` at most once per command to read from inherited standard input.
- Pass `--no-paramfile` or set `RELAYKIT_NO_PARAMFILE=1` to keep `file://` values literal. Use it whenever `--text` holds untrusted input. An empty value, `0`, or `false` leaves expansion on.
- Global options: `--output json|text|table` (default `json`), `--debug` (forces `relaykit=debug` on stderr; otherwise `RUST_LOG` is honored when set, defaulting to `relaykit=info`), `--no-paramfile`, and `--version`.
- `help` works at every level: `relaykit help`, `relaykit gateway help`, `relaykit telegram help`, and every subcommand, such as `relaykit telegram send-message help`.
- Exit codes: `0` success, `252` CLI syntax or parameter error, `254` config failure, network failure reaching Telegram, or Telegram API rejection, `255` other internal failures.
