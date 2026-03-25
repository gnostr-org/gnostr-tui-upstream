# Changelog

## v1.0.0 — 2026-03-25

Initial release.

### What's included

- **Nostr relay** accepting only kind 30617 (Repository Announcement), kind 10317 (User GRASP List), and kind 5 (NIP-09 Deletion Request). All other kinds are rejected.
- **Announcement validation** — kind 30617 events are checked against NIP-34 format rules before storage. Malformed events are rejected with a descriptive reason.
- **GRASP-server rejection** — announcements that list the indexer's own domain as both a clone host and a relay (the GRASP-01 hosted-repo signal) are rejected, keeping the index clean.
- **Background sync agent** — crawls relay hints extracted from stored events to proactively discover and index announcements across the network. Supports full historic sync with `until`-based pagination and keeps live subscriptions open after EOSE.
- **Relay health tracker** — exponential backoff for failed connections; relays with 24+ hours of continuous failures are retried once per day. Rejected relays (auth/policy) are tracked separately from dead ones.
- **NIP-09 deletion** — kind 5 events are applied per NIP-09 semantics: author-match enforced, `a`-tag deletions respect timestamp ordering.
- **Relay URL filtering** — skips non-`wss://` URLs, URLs with query parameters, `.onion` hostnames, and loopback addresses.
- **NIP-11 relay info** — served at the root URL for `Accept: application/nostr+json` requests.
- **HTML landing page** — shows live relay sync status, per-relay event counts, and deletion request breakdown, with relays grouped by status in collapsible sections.
- **NixOS module** — `nix/module.nix` supports multi-instance deployments as hardened systemd services.
- **Configuration** — all knobs exposed via environment variables and CLI flags; `.env` file support via `dotenvy`.
