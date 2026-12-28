# AGENTS.md

Repository guidelines and invariants for AI agents and contributors working on `relaykit`.

## Purpose and Scope

`relaykit` is a language-neutral communication gateway for AI agents. The first-party platform adapter polls the Telegram Bot API, converts incoming messages into normalized JSON events, forwards each event to an HTTP endpoint or a per-event JSONL subprocess, and posts returned replies back to Telegram.

## Architecture and Modules

- `src/main.rs`: Crate root of the binary-only package (no library API), Clap CLI tree, AWS CLI preprocessing hook, `RUST_LOG`-preserving `EnvFilter` setup, `TelegramError` exit-code classification, and `BrokenPipe`-safe `stdout` writes.
- `src/grammar.rs`: AWS CLI argument preprocessing (`file://` value expansion capped at 1 MiB, single-consumption inherited file-descriptor read for `file:///dev/stdin`, `--no-paramfile` / `RELAYKIT_NO_PARAMFILE` opt-out detected before any file is read, and trailing `help` rewriting at every command level).
- `src/output.rs`: `json`, `text` (TSV), and `table` renderers with ANSI CSI / control-character sanitization and Unicode width alignment.
- `src/error.rs`: Exit-code mapping (`0` success, `252` syntax or parameter error, `254` configuration, target, or Telegram rejection, `255` unexpected internal failure).
- `src/config.rs`: Strict `#[serde(deny_unknown_fields)]` schema (`Config`, `TelegramConfig`, `BackendConfig`), 2-stage TOML diagnostics that report key paths, types, and line numbers without exposing values, optional `[backend]` for `telegram` commands, and bot token validation. Every key is listed in both the struct and the `TELEGRAM_KEYS` / `BACKEND_KEYS` tables.
- `src/protocol.rs`: Normalized `snake_case` JSON protocol structs (`RelayEvent`, `RelayReplyBatch`, `RelayReply`), protocol version, and string-or-integer reply IDs.
- `schemas/`: JSON Schemas of the event and reply, which are the public contract. Tests check them against the structs and the `docs/protocol.md` examples.
- `src/telegram.rs`: Typed `TelegramError` (`thiserror`), 10-second connect timeout, 16 MiB response limit, element-level `getUpdates` decoding that preserves the original `message` object in `RelayEvent.raw` and isolates malformed items by `update_id`, non-blocking `acknowledge_offset`, UTF-16-aware `split_message`, and outbound length / non-empty checks.
- `src/backend.rs`: HTTP and JSONL subprocess transports (configurable deadline up to 900 seconds, 1 MiB reply limit, no HTTP redirects, optional bearer token and HMAC-SHA256 request signature, subprocess environment control that always withholds the `telegram.token_env` variable, Unix process-group isolation with `killpg` teardown, Linux `PR_SET_PDEATHSIG` + parent-PID check, early-exit `BrokenPipe` tolerance on exit code `0`, and secret-safe warnings for unknown top-level reply keys).
- `src/serve.rs`: `SIGINT` / `SIGTERM` cooperative shutdown (`run` and `run_until`), event filters, per-chat or per-topic ordered `Schedule` with bounded concurrency, reply-chat allowlist, typing indicator, and error reply. Shutdown completes active and already acknowledged events, acknowledges the final `offset` via `getUpdates(timeout=0, limit=1)`, exits fatally on `401 Unauthorized`, honors `429 retry_after` on polling and `sendMessage`, and rate-limits disallowed-chat warnings with a bounded tracker.
- `src/webhook.rs`: Loopback-only HTTP server for one signed POST per connection, the `Frontend` trait, event ID deduplication, separate limits on open connections and acknowledged events (HTTP 503 when full), retry after accept errors, and shutdown that completes acknowledged events.
- `src/discord.rs`: Discord interactions frontend (Ed25519 verification, deferred response, and interaction webhook replies). The interaction token stays out of the backend event.
- `src/slack.rs`: Slack Events API frontend (HMAC-SHA256 verification, URL verification, and `chat.postMessage` replies with bounded `Retry-After` retries).
- `src/state.rs`: `telegram.state_file` offset store (atomic replace, bot ID check, 6-day expiry).
- `lean/`: Lean 4 specifications and proofs of reply routing, offset claims, identifier validation, and table widths. `lean/Vectors.lean` prints `tests/fixtures/lean-vectors.json`, which `src/conformance.rs` replays against the Rust code; regenerate it with `make lean-vectors`.

## Protocol, CLI, and Safety Invariants

- **CLI Grammar and Case Boundary**: Follow the AWS CLI style (`relaykit [global options] <command> <subcommand> [--parameter value ...]`) with named `--kebab-case` options and no positional arguments. CLI report objects use `PascalCase` keys; backend event and reply JSON payloads use `snake_case` keys.
- **Secret and Payload Hygiene**: Never include bot tokens, request URLs containing tokens, raw TOML source lines, message text, or upstream error `description` strings in error messages or logs.
- **At-Most-Once Delivery**: Claim and persist an offset before the backend sees the event, and never replay a claimed update.
- **Protocol Compatibility**: Adding an event property keeps protocol version 1. Removing or changing one requires a new version and a new schema file.
- **Production Endpoint Boundary**: Keep the Telegram client bound to `https://api.telegram.org`. Do not add runtime flags, config keys, or environment variables that redirect production Telegram traffic to arbitrary servers; use `#[cfg(test)]` `TelegramClient::local_fixture` in tests.
- **Language and Typography**: Write all code, comments, tests, commit messages, and documentation in English using `relaykit` (lowercase, without language prefixes) as the display name. Never introduce `U+30FB`, `U+00B7`, or `U+2014`.

## Verification Commands

Run all checks inside the Nix development environment (limit parallelism on shared hosts with `CARGO_BUILD_JOBS=4`, `RUST_TEST_THREADS=4`, and `--max-jobs 2 --cores 2`):

```sh
nix fmt -- --ci
CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nix develop --command make check
nix flake check --show-trace --max-jobs 2 --cores 2
nix build --no-link --max-jobs 2 --cores 2
```

## Release

After CI passes on `master`, dispatch `.github/workflows/release.yml` (`version_bump` = `patch`, `minor`, or `major`). The workflow updates `Cargo.toml` and `Cargo.lock`, runs the test suite and `cargo publish --locked --dry-run`, pushes the version commit and annotated tag atomically, publishes to crates.io via OIDC Trusted Publishing, and creates a GitHub Release with generated notes.
