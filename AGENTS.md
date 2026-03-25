# AGENTS.md — ngit-indexer

Guidelines for AI agents (and humans) working on this codebase.

## Project overview

`ngit-indexer` is a specialised Nostr relay that crawls the network to index Git repository announcements (kind 30617) and User GRASP Lists (kind 10317). It is **not** a general-purpose relay. Its value is in being a narrow, high-quality discovery index — keep it that way.

## Build and test

```bash
cargo build          # compile
cargo test           # run all unit tests (38 tests, all in-process, fast)
cargo clippy         # lint
cargo fmt            # format
```

All tests are pure unit tests with no external dependencies. They must pass before any commit.

## Codebase layout

```
src/
  main.rs              — entry point: parse config, create relay, start sync agent
  config.rs            — Config struct (clap + env vars); all tunable knobs live here
  lib.rs               — crate root; re-exports for integration use
  nostr/
    builder.rs         — IndexWritePolicy, validate_announcement_format,
                         announcement_lists_as_grasp_server, create_relay()
    mod.rs
  sync/
    mod.rs             — SyncManager, per-relay sync tasks, self-subscriber,
                         reconnect timer, relay URL helpers
    relay_connection.rs — low-level WebSocket relay connection abstraction
    health.rs          — RelayHealthTracker: exponential backoff, dead relay detection
  http/
    mod.rs             — HTTP handler: NIP-11 relay info + HTML landing page
nix/
  module.nix           — NixOS module (multi-instance systemd services)
  example-configuration.nix
```

## Key invariants — do not break these

### 1. Only three event kinds are ever stored
Kinds 30617, 10317, and 5. This is enforced in two places that must stay in sync:
- `IndexWritePolicy::admit_event` in `src/nostr/builder.rs` — gates WebSocket submissions
- `save_event` in `src/sync/mod.rs` — gates events arriving from external relays

If you add a new accepted kind, update **both** places, the config table in `README.md`, and the NIP-11 supported kinds list in `src/http/mod.rs`.

### 2. Kind 30617 format validation is applied everywhere
`validate_announcement_format` in `src/nostr/builder.rs` is called from both the write policy and the sync agent's `save_event`. Malformed announcements must never reach the database. Do not bypass this check.

### 3. The GRASP-server rejection check requires `RELAY_DOMAIN` to be set
`announcement_lists_as_grasp_server` only runs when `Config.relay_domain` is `Some`. Without it the check is silently skipped — this is intentional for local/dev use but must be set in production.

### 4. Relay URL normalisation happens before deduplication
`normalise_relay_url` (lowercase + strip trailing slashes) is called in `ensure_relay` before inserting into `relay_states`. Any new code that handles relay URLs should normalise first.

### 5. Counters count what the remote relay serves, not what we store
Per-relay event counters in `RelayCounters` are incremented for every event that passes validation, regardless of whether it was already in the database. This is intentional — the count reflects the remote relay's content, not our dedup state.

## Adding a new config option

1. Add the field to `Config` in `src/config.rs` with `#[arg(long, env = "VAR_NAME")]`
2. Add a row to the configuration table in `README.md`
3. If it affects the NixOS module, add a corresponding option in `nix/module.nix` and wire it into `mkService`

## Sync agent design notes

- `SyncManager` owns the relay state map and is protected by a `Mutex`. Per-relay tasks communicate back via mpsc channels (`disconnect_tx`, `eose_tx`, `status_tx`) to avoid holding the lock across awaits.
- The self-subscriber connects to the local relay over WebSocket (`ws://127.0.0.1:<port>`) to receive newly submitted events and extract relay hints from them. This is how user-submitted events feed new relays into the sync set.
- The reconnect timer (`run_reconnect_timer`) runs independently and polls `health_tracker.should_attempt` every 10 seconds. Do not add reconnect logic elsewhere.
- Historic sync uses REQ+EOSE with `until`-based pagination (page size 500). NIP-77 negentropy is intentionally disabled for now to keep event counts accurate.

## Relay URL filtering rules

The sync agent skips relay URLs that:
- Are not valid URLs
- Do not use the `wss://` scheme (plain `ws://` is also skipped)
- Contain query parameters (e.g. `?broadcast=true`)
- Use `.onion` hostnames (Tor hidden services are unreachable from a clearnet indexer)
- Are loopback addresses (`localhost`, `127.0.0.1`, `::1`)
- Are in the configured `RELAY_BLACKLIST`

These rules live in `should_skip_relay` in `src/sync/mod.rs` and have comprehensive unit tests. If you change the rules, update the tests.

## NIP-09 deletion semantics

- Kind 5 events are accepted from WebSocket clients and synced from external relays.
- `apply_deletion_request` in `src/sync/mod.rs` processes them: it deletes matching kind 30617 events from the database, enforcing author-match and (for `a`-tag references) timestamp ordering per NIP-09.
- Deletion events are stored so they can suppress re-acceptance of deleted announcements if they arrive again later.

## What this relay is not

- Not a GRASP server — it does not host git data or serve NIP-34 state events
- Not a general-purpose relay — rejecting non-indexed kinds is a feature, not a bug
- Not authoritative — Nostr is decentralised; parts of the network may never be reached, so clients should treat results as a useful hint, not a complete or authoritative list
