# ngit-indexer

A Nostr relay that indexes Git repositories from across the Nostr network, similar to how [purplepag.es](https://purplepag.es) indexes user profiles.

## Purpose

`ngit-indexer` is a specialised Nostr relay that crawls the Nostr network to discover and index Git repository announcements (kind 30617) and User GRASP Lists (kind 10317). It serves as a discovery layer for Nostr-native Git repositories, helping clients find repositories and learn which relays hold the related data.

### The Problem

Nostr Git repositories are distributed across many relays. A client wanting to discover repositories must either:
- Know the specific relay a repository lives on, or
- Blast queries to many relays hoping to find it

There is no central index — analogous to how early Nostr had no way to look up a user's profile without knowing their home relay.

### The Solution

`ngit-indexer` solves this by:

1. **Accepting** repository announcements (kind 30617) and User GRASP Lists (kind 10317) from any publisher
2. **Syncing** these events proactively from repository relays discovered via the relay hints in those events
3. **Serving** as a read-optimised discovery relay that clients can query to find repositories

Clients can query `ngit-indexer` with filters like `{"kinds": [30617], "#d": ["my-repo"]}` or `{"kinds": [30617], "authors": ["<pubkey>"]}` to discover repositories without needing to know which relay they live on.

## Architecture

### Accepted Event Kinds

The relay is intentionally narrow — it only accepts two event kinds:

| Kind  | Name                    | Purpose                                                    |
|-------|-------------------------|------------------------------------------------------------|
| 30617 | Repository Announcement | NIP-34 Git repository metadata (name, clone URLs, relays) |
| 10317 | User GRASP List         | User's list of preferred GRASP relay servers               |

All other event kinds are rejected. This keeps the relay focused and storage-efficient.

### Why These Two Kinds?

**Kind 30617 (Repository Announcement)** is the core of Nostr Git. It contains:
- Repository identity (owner pubkey + identifier)
- Clone URLs for fetching git data
- Relay hints for where to find related events (state, PRs, issues)

**Kind 10317 (User GRASP List)** is a user's declaration of which GRASP relays they use. This is valuable for discovery because:
- It reveals which relays a user's repositories live on
- It enables the sync system to discover new repository relays to crawl

### Sync (Coming Soon)

A sync agent will be added that:
1. Subscribes to incoming kind 30617 events to extract relay hints
2. Connects to those relays to fetch more kind 30617 and kind 10317 events
3. Recursively discovers new relays from newly found announcements
4. Uses NIP-77 negentropy for efficient set reconciliation where available

This mirrors the approach used in [ngit-grasp](https://gitworkshop.dev/danconwaydev.com/ngit-grasp) for syncing repository data, adapted for index-level discovery rather than full repository data.

## Comparison to purplepag.es

| Feature              | purplepag.es          | ngit-indexer                      |
|----------------------|-----------------------|-----------------------------------|
| Indexes              | User profiles (0)     | Git repos (30617) + GRASP lists (10317) |
| Discovery mechanism  | Crawls relays for profiles | Crawls relays for repo announcements |
| Use case             | Find users            | Find Git repositories             |
| Write policy         | Accept kind 0 only    | Accept kind 30617 + 10317 only    |

## Configuration

Configuration is via environment variables or CLI flags (CLI takes precedence):

| Variable              | Flag                    | Default                              | Description                          |
|-----------------------|-------------------------|--------------------------------------|--------------------------------------|
| `BIND_ADDRESS`        | `--bind-address`        | `0.0.0.0:3000`                       | Address to listen on                 |
| `RELAY_DATA_PATH`     | `--relay-data-path`     | `./data/relay`                       | LMDB database directory              |
| `DATABASE_BACKEND`    | `--database-backend`    | `lmdb`                               | `lmdb` or `memory`                   |
| `RELAY_DOMAIN`        | `--relay-domain`        | (empty)                              | Hosting domain; used to build the default NIP-11 name (`<domain> git nostr indexer`) |
| `RELAY_NAME`          | `--relay-name`          | `<domain> git nostr indexer` or `git nostr indexer` | NIP-11 relay name (overrides domain-derived default) |
| `RELAY_DESCRIPTION`   | `--relay-description`   | (see below)                          | NIP-11 relay description             |
| `RELAY_PUBKEY`        | `--relay-pubkey`        | (empty)                              | NIP-11 operator pubkey (hex or npub) |
| `RELAY_CONTACT`       | `--relay-contact`       | (empty)                              | NIP-11 operator contact              |
| `MAX_CONNECTIONS`     | `--max-connections`     | unlimited                            | Max concurrent WebSocket connections (defers to OS/infrastructure limits when unset) |
| `LOG_LEVEL`           | `--log-level`           | `info`                               | Tracing log level                    |

## Running

```bash
# With defaults (in-memory database, port 3000)
cargo run

# With LMDB persistence
DATABASE_BACKEND=lmdb RELAY_DATA_PATH=./data cargo run

# Or via CLI flags
cargo run -- --database-backend lmdb --relay-data-path ./data --bind-address 0.0.0.0:3000
```

## NIP-11 Relay Information

The relay serves NIP-11 relay information at the root URL when requested with `Accept: application/nostr+json`. The information document advertises:
- Supported NIPs: 1, 11, 77
- Accepted kinds: 30617, 10317
- Relay name, description, pubkey, and contact

## Related Projects

- [ngit-grasp](https://gitworkshop.dev/danconwaydev.com/ngit-grasp) — Full GRASP relay implementation with Git hosting
- [ngit](https://gitworkshop.dev/npub15qydau2hjma6ngxkl2cyar74wzyjshvl65za5k5rl69264ar2exs5cyejr/ngit) — CLI for Nostr-native Git workflows
- [NIP-34](https://nips.nostr.com/34) — Git stuff over Nostr specification
- [GRASP](https://gitworkshop.dev/danconwaydev.com/grasp) — Git Relays Authorized via Signed-Nostr Proofs
