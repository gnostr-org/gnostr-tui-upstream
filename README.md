# ngit-indexer

A Nostr relay that indexes Git repositories from across the Nostr network, similar to how [purplepag.es](https://purplepag.es) indexes user profiles.

## Purpose

`ngit-indexer` is a specialised Nostr relay that crawls the Nostr network to discover and index Git repository announcements (kind 30617) and User GRASP Lists (kind 10317). It aids discovery of Nostr-native Git repositories, helping clients find repositories and learn which relays hold the related data.

### The Problem

Nostr Git repositories are distributed across many relays. A client wanting to discover repositories must either:
- Know the specific relay a repository lives on, or
- Blast queries to many relays hoping to find it

### The Solution

`ngit-indexer` helps by:

1. **Accepting** repository announcements (kind 30617), User GRASP Lists (kind 10317), and NIP-09 deletion requests (kind 5) from any publisher
2. **Syncing** these events proactively from repository relays discovered via the relay hints in those events
3. **Serving** as a read-optimised relay that clients can query as a starting point for repository discovery

Clients can query `ngit-indexer` with filters like `{"kinds": [30617], "#d": ["my-repo"]}` or `{"kinds": [30617], "authors": ["<pubkey>"]}` to find repositories without needing to know which relay they live on. Because Nostr is a decentralised protocol, no single indexer can guarantee complete coverage — treat results as a useful hint rather than an authoritative list.

## Architecture

### Accepted Event Kinds

The relay is intentionally narrow — it only accepts three event kinds:

| Kind  | Name                    | Purpose                                                    |
|-------|-------------------------|------------------------------------------------------------|
| 30617 | Repository Announcement | NIP-34 Git repository metadata (name, clone URLs, relays) |
| 10317 | User GRASP List         | User's list of preferred GRASP relay servers               |
| 5     | Deletion Request        | NIP-09 deletion requests targeting kind 30617 announcements |

All other event kinds are rejected. This keeps the relay focused and storage-efficient.

### Why These Kinds?

**Kind 30617 (Repository Announcement)** is the core of Nostr Git. It contains:
- Repository identity (owner pubkey + identifier)
- Clone URLs for fetching git data
- Relay hints for where to find related events (state, PRs, issues)

**Kind 10317 (User GRASP List)** is a user's declaration of which GRASP relays they use. This is valuable for discovery because:
- It reveals which relays a user's repositories live on
- It enables the sync system to discover new repository relays to crawl

**Kind 5 (Deletion Request)** allows repository owners to retract announcements. The indexer applies NIP-09 semantics: only the original author can delete their own events, and `a`-tag deletions only apply to versions created at or before the deletion timestamp.

### Announcement Validation

Kind 30617 events are validated against NIP-34 format rules before being stored. Events that fail validation are rejected with a descriptive error:

- Must have a `d` tag (repository identifier)
- Must use a single `clone` tag with multiple values (not multiple `clone` tags)
- Must use a single `relays` tag with multiple values (not multiple `relays` tags)
- Must not list this indexer's domain as both a clone host and a relay — that is the GRASP-01 signal for a hosted repository, and this relay is a discovery index, not a GRASP server

### Sync Agent

The background sync agent crawls the Nostr network to proactively discover and index events:

1. On startup, loads all existing kind 30617 / 10317 events from the local database and extracts relay hints from them
2. Subscribes to the local relay for new kind 30617 / 10317 events so relay hints from user-submitted events are picked up in real time
3. For each discovered relay URL it:
   - Connects and performs a full historic sync via REQ+EOSE with pagination
   - Fetches both announcements/GRASP lists and NIP-09 deletion requests targeting kind 30617
   - Keeps a live subscription open after historic sync completes
4. Applies exponential backoff for failed connections; relays with 24+ hours of continuous failures are retried once per day

**Relay URL filtering:** The sync agent skips relay URLs that are not `wss://`, contain query parameters, use `.onion` hostnames (Tor hidden services are not reachable from a clearnet indexer), or are loopback addresses.

## Comparison to purplepag.es

| Feature              | purplepag.es          | ngit-indexer                      |
|----------------------|-----------------------|-----------------------------------|
| Indexes              | User profiles (0)     | Git repos (30617) + GRASP lists (10317) |
| Discovery mechanism  | Crawls relays for profiles | Crawls relays for repo announcements |
| Use case             | Find users            | Find Git repositories             |
| Write policy         | Accept kind 0 only    | Accept kind 30617 + 10317 + 5 only |

## Configuration

Configuration is via environment variables or CLI flags (CLI takes precedence). A `.env` file in the working directory is loaded automatically if present.

| Variable              | Flag                    | Default                              | Description                          |
|-----------------------|-------------------------|--------------------------------------|--------------------------------------|
| `BIND_ADDRESS`        | `--bind-address`        | `0.0.0.0:3000`                       | Address to listen on                 |
| `RELAY_DATA_PATH`     | `--relay-data-path`     | `./data/relay`                       | LMDB database directory              |
| `DATABASE_BACKEND`    | `--database-backend`    | `lmdb`                               | `lmdb` or `memory`                   |
| `RELAY_DOMAIN`        | `--relay-domain`        | (empty)                              | Hosting domain; used to build the default NIP-11 name (`<domain> git nostr indexer`) and to reject announcements that mistakenly list this indexer as a GRASP server |
| `RELAY_NAME`          | `--relay-name`          | `<domain> git nostr indexer` or `git nostr indexer` | NIP-11 relay name (overrides domain-derived default) |
| `RELAY_DESCRIPTION`   | `--relay-description`   | (see below)                          | NIP-11 relay description             |
| `RELAY_PUBKEY`        | `--relay-pubkey`        | (empty)                              | NIP-11 operator pubkey (hex or npub) |
| `RELAY_CONTACT`       | `--relay-contact`       | (empty)                              | NIP-11 operator contact              |
| `MAX_CONNECTIONS`     | `--max-connections`     | unlimited                            | Max concurrent WebSocket connections (defers to OS/infrastructure limits when unset) |
| `BOOTSTRAP_RELAY`     | `--bootstrap-relay`     | (empty)                              | Relay URL to seed the initial sync from (e.g. `wss://relay.damus.io`) |
| `RELAY_BLACKLIST`     | `--relay-blacklist`     | (empty)                              | Comma-separated relay URLs to never sync from |
| `SYNC_DISABLED`       | `--sync-disabled`       | `false`                              | Disable the background sync agent (relay still accepts events normally) |
| `LOG_LEVEL`           | `--log-level`           | `info`                               | Tracing log level (`trace`, `debug`, `info`, `warn`, `error`, or a filter expression like `ngit_indexer=debug,hyper=info`) |

## Running

```bash
# With defaults (LMDB database, port 3000)
cargo run

# With in-memory database (no persistence)
DATABASE_BACKEND=memory cargo run

# With LMDB persistence and a bootstrap relay
DATABASE_BACKEND=lmdb RELAY_DATA_PATH=./data BOOTSTRAP_RELAY=wss://relay.damus.io cargo run

# Or via CLI flags
cargo run -- --database-backend lmdb --relay-data-path ./data --bind-address 0.0.0.0:3000
```

## NIP-11 Relay Information

The relay serves NIP-11 relay information at the root URL when requested with `Accept: application/nostr+json`. The information document advertises:
- Supported NIPs: 1, 9, 11
- Accepted kinds: 30617, 10317, 5
- Relay name, description, pubkey, and contact

## NixOS Deployment

A NixOS module is provided in `nix/module.nix` for production deployments. Multiple instances can be configured with different ports and data directories; each runs as a separate hardened systemd service.

```nix
# In your flake.nix inputs:
inputs.ngit-indexer.url = "github:DanConwayDev/ngit-indexer";

# In your NixOS configuration:
imports = [ inputs.ngit-indexer.nixosModules.default ];

services.ngit-indexer.production = {
  enable = true;
  relayDomain = "indexer.example.com";
  bindAddress = "127.0.0.1";
  port = 3000;
  dataDir = "/persistent/ngit-indexer";
  bootstrapRelay = "wss://relay.damus.io";
  relayPubkey = "npub1...";
  relayContact = "admin@example.com";
};
```

See `nix/example-configuration.nix` for a full example including a Caddy reverse proxy and multi-instance setup.

## Related Projects

- [ngit-grasp](https://gitworkshop.dev/danconwaydev.com/ngit-grasp) — Full GRASP relay implementation with Git hosting
- [ngit](https://gitworkshop.dev/npub15qydau2hjma6ngxkl2cyar74wzyjshvl65za5k5rl69264ar2exs5cyejr/ngit) — CLI for Nostr-native Git workflows
- [NIP-34](https://nips.nostr.com/34) — Git stuff over Nostr specification
- [GRASP](https://gitworkshop.dev/danconwaydev.com/grasp) — Git Relays Authorized via Signed-Nostr Proofs
