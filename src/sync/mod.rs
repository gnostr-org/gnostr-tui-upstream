//! Proactive sync agent for ngit-index.
//!
//! ## Overview
//!
//! The [`SyncManager`] runs as a background task.  It:
//!
//! 1. Loads all existing kind 30617 / 10317 events from the local database on
//!    startup and extracts relay hints from them.
//! 2. Subscribes to the local relay for new kind 30617 / 10317 events so that
//!    relay hints discovered via user-submitted events are picked up in real time.
//! 3. For each discovered relay URL (not blacklisted) it:
//!    a. Connects.
//!    b. Attempts a NIP-77 negentropy dry-run to find missing event IDs, then
//!       fetches them with a REQ subscription.
//!    c. Falls back to REQ+EOSE with pagination when negentropy is unsupported.
//!    d. Keeps a live (no-limit) subscription open after historic sync completes.
//! 4. Saves every received event to the local relay (which applies the write
//!    policy and broadcasts to connected WebSocket clients).

pub mod relay_connection;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use nostr_sdk::prelude::*;
use tokio::sync::{broadcast, mpsc, Mutex};

use crate::config::Config;
use crate::nostr::builder::{IndexWritePolicy, SharedDatabase};
use nostr_relay_builder::prelude::LocalRelay;

use relay_connection::{RelayConnection, RelayEvent};

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

/// Number of events per REQ page during historic sync (non-negentropy path).
const PAGE_SIZE: usize = 500;

/// Timeout for initial relay connection attempts.
const CONNECT_TIMEOUT_SECS: u64 = 10;

/// Delay before retrying a failed relay connection.
const RECONNECT_DELAY_SECS: u64 = 60;

/// Kinds we index and sync.
const SYNC_KINDS: [u16; 2] = [30617, 10317];

// ─────────────────────────────────────────────────────────────────────────────
// Internal notifications
// ─────────────────────────────────────────────────────────────────────────────

struct DisconnectNote {
    relay_url: String,
}

struct EoseNote {
    relay_url: String,
    sub_id: SubscriptionId,
}

// ─────────────────────────────────────────────────────────────────────────────
// Relay state
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum SyncStatus {
    #[default]
    Disconnected,
    Connecting,
    HistoricSync,
    Live,
}

#[derive(Debug, Default)]
struct RelayState {
    status: SyncStatus,
    /// Smallest `created_at` seen during the current historic-sync page.
    min_created_at: Option<Timestamp>,
    /// Events received for the current REQ+EOSE page.
    page_event_count: usize,
    /// Whether historic sync has completed at least once.
    historic_done: bool,
}

// ─────────────────────────────────────────────────────────────────────────────
// SyncManager
// ─────────────────────────────────────────────────────────────────────────────

/// Manages proactive synchronisation with external relays.
pub struct SyncManager {
    database: SharedDatabase,
    local_relay: LocalRelay,
    write_policy: IndexWritePolicy,
    blacklist: HashSet<String>,
    /// relay URL → connection state
    relay_states: HashMap<String, RelayState>,
    /// relay URL → active connection handle
    connections: HashMap<String, RelayConnection>,
    /// relay URL → pending sub_ids for the current historic-sync page
    pending_subs: HashMap<String, HashSet<SubscriptionId>>,
    disconnect_tx: Option<mpsc::Sender<DisconnectNote>>,
    eose_tx: Option<mpsc::Sender<EoseNote>>,
}

impl SyncManager {
    pub fn new(database: SharedDatabase, local_relay: LocalRelay, config: &Config) -> Self {
        let blacklist = config.blacklisted_relays();
        if !blacklist.is_empty() {
            tracing::info!(count = blacklist.len(), "Relay blacklist loaded");
        }
        Self {
            database,
            local_relay,
            write_policy: IndexWritePolicy,
            blacklist,
            relay_states: HashMap::new(),
            connections: HashMap::new(),
            pending_subs: HashMap::new(),
            disconnect_tx: None,
            eose_tx: None,
        }
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Public entry point
    // ─────────────────────────────────────────────────────────────────────────

    /// Run the sync agent.  Blocks until `shutdown_rx` fires.
    pub async fn run(
        manager: Arc<Mutex<Self>>,
        bind_address: String,
        bootstrap_relay: Option<String>,
        mut shutdown_rx: broadcast::Receiver<()>,
    ) {
        let (disconnect_tx, mut disconnect_rx) = mpsc::channel::<DisconnectNote>(64);
        let (eose_tx, mut eose_rx) = mpsc::channel::<EoseNote>(256);

        {
            let mut m = manager.lock().await;
            m.disconnect_tx = Some(disconnect_tx);
            m.eose_tx = Some(eose_tx);
        }

        // ── 1. Seed relay set from existing DB events ──────────────────────
        {
            let mut m = manager.lock().await;
            let relay_urls = m.collect_relay_urls_from_db().await;
            tracing::info!(count = relay_urls.len(), "Relay URLs seeded from database");
            for url in relay_urls {
                m.ensure_relay(&url);
            }
        }

        // ── 2. Add bootstrap relay if configured ───────────────────────────
        if let Some(ref url) = bootstrap_relay {
            let mut m = manager.lock().await;
            m.ensure_relay(url);
        }

        // ── 3. Connect to all known relays ─────────────────────────────────
        {
            let urls: Vec<String> = {
                let m = manager.lock().await;
                m.relay_states.keys().cloned().collect()
            };
            for url in urls {
                let mut m = manager.lock().await;
                m.spawn_connection(&url).await;
            }
        }

        // ── 4. Self-subscription to local relay for new events ─────────────
        let own_url = format!("ws://{}", bind_address);
        let (new_relay_tx, mut new_relay_rx) = mpsc::channel::<String>(64);
        {
            let manager_clone = manager.clone();
            let shutdown_rx2 = {
                let m = manager.lock().await;
                // We need a fresh receiver — get the sender from the manager's
                // shutdown channel.  We pass it in from the caller instead.
                drop(m);
                // We'll spawn the self-subscriber below using the channel we already have.
                // Use a oneshot-style approach: clone shutdown_rx before the main loop.
                None::<broadcast::Receiver<()>>
            };
            let _ = manager_clone; // suppress unused warning
            let _ = shutdown_rx2;
        }

        // Spawn self-subscriber as a separate task
        let db_clone = {
            let m = manager.lock().await;
            m.database.clone()
        };
        let new_relay_tx_clone = new_relay_tx.clone();
        tokio::spawn(async move {
            run_self_subscriber(own_url, db_clone, new_relay_tx_clone).await;
        });

        // ── 5. Main event loop ─────────────────────────────────────────────
        loop {
            tokio::select! {
                Some(note) = disconnect_rx.recv() => {
                    let mut m = manager.lock().await;
                    m.handle_disconnect(&note.relay_url).await;
                }
                Some(note) = eose_rx.recv() => {
                    let mut m = manager.lock().await;
                    m.handle_eose(&note.relay_url, note.sub_id).await;
                }
                Some(url) = new_relay_rx.recv() => {
                    let mut m = manager.lock().await;
                    if m.ensure_relay(&url) {
                        // New relay — connect immediately
                        m.spawn_connection(&url).await;
                    }
                }
                _ = shutdown_rx.recv() => {
                    tracing::info!("SyncManager received shutdown signal");
                    break;
                }
            }
        }

        // Disconnect all active connections
        let conns: Vec<RelayConnection> = {
            let mut m = manager.lock().await;
            m.connections.drain().map(|(_, c)| c).collect()
        };
        for conn in conns {
            conn.disconnect().await;
        }
        tracing::info!("SyncManager stopped");
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Relay set management
    // ─────────────────────────────────────────────────────────────────────────

    /// Add a relay to the state map if it is not blacklisted and not already
    /// known.  Returns `true` if the relay was newly added.
    fn ensure_relay(&mut self, url: &str) -> bool {
        let normalised = RelayConnection::normalize_url(url).to_lowercase();
        if self.blacklist.contains(&normalised) {
            tracing::debug!(relay = %normalised, "Skipping blacklisted relay");
            return false;
        }
        if self.relay_states.contains_key(&normalised) {
            return false;
        }
        tracing::info!(relay = %normalised, "Discovered new relay to sync");
        self.relay_states.insert(normalised, RelayState::default());
        true
    }

    /// Query the local database for all 30617 / 10317 events and collect the
    /// relay URLs mentioned in their tags.
    async fn collect_relay_urls_from_db(&self) -> HashSet<String> {
        let mut urls = HashSet::new();
        let filter = Filter::new().kinds(
            SYNC_KINDS
                .iter()
                .map(|k| Kind::from(*k))
                .collect::<Vec<_>>(),
        );
        match self.database.query(filter).await {
            Ok(events) => {
                for event in events.iter() {
                    for url in extract_relay_urls(event) {
                        urls.insert(url);
                    }
                }
            }
            Err(e) => {
                tracing::error!(error = %e, "Failed to query database for relay URLs");
            }
        }
        urls
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Connection lifecycle
    // ─────────────────────────────────────────────────────────────────────────

    /// Spawn a connection task for `url`.  Does nothing if the relay is already
    /// connecting or connected.
    async fn spawn_connection(&mut self, url: &str) {
        let state = match self.relay_states.get_mut(url) {
            Some(s) => s,
            None => return,
        };
        if state.status != SyncStatus::Disconnected {
            return;
        }
        state.status = SyncStatus::Connecting;

        let conn = RelayConnection::new_with_database(url.to_string(), self.database.clone());
        self.connections.insert(url.to_string(), conn.clone());

        let disconnect_tx = self.disconnect_tx.clone().expect("disconnect_tx set");
        let eose_tx = self.eose_tx.clone().expect("eose_tx set");
        let local_relay = self.local_relay.clone();
        let url_owned = url.to_string();
        let database = self.database.clone();
        let write_policy = self.write_policy.clone();

        tokio::spawn(async move {
            run_relay_sync(
                conn,
                url_owned,
                local_relay,
                database,
                write_policy,
                disconnect_tx,
                eose_tx,
            )
            .await;
        });
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Event handlers
    // ─────────────────────────────────────────────────────────────────────────

    async fn handle_disconnect(&mut self, url: &str) {
        self.connections.remove(url);
        self.pending_subs.remove(url);
        if let Some(state) = self.relay_states.get_mut(url) {
            state.status = SyncStatus::Disconnected;
            state.min_created_at = None;
            state.page_event_count = 0;
        }
        tracing::info!(relay = %url, "Relay disconnected; will retry in {}s", RECONNECT_DELAY_SECS);

        // Schedule reconnect
        let url_owned = url.to_string();
        // We can't hold &mut self across an await, so we use a channel message
        // with a delay.  The new_relay_rx channel is used for this purpose.
        // Instead, we spawn a task that sends back via a dedicated channel.
        // For simplicity we just re-use the disconnect_tx to re-trigger after delay.
        // Actually: we need to call spawn_connection again.  We do this by sending
        // a "reconnect" message via a separate mechanism.
        //
        // Simplest approach: spawn a task that sleeps then sends a fake "new relay"
        // notification.  We wire this through the same new_relay_tx that the
        // self-subscriber uses.  But we don't have that channel here.
        //
        // Alternative: just spawn a task that sleeps and then calls spawn_connection
        // via the manager Arc.  We don't have the Arc here either.
        //
        // We'll handle this by re-using the disconnect channel: after the delay,
        // send a DisconnectNote with the same URL — the handler will see status
        // is Disconnected and call spawn_connection.
        //
        // Actually the cleanest solution: the main loop checks for Disconnected
        // relays on a timer.  Let's add a reconnect timer channel.
        let _ = url_owned; // handled by the periodic reconnect timer in run()
    }

    async fn handle_eose(&mut self, url: &str, sub_id: SubscriptionId) {
        if let Some(subs) = self.pending_subs.get_mut(url) {
            subs.remove(&sub_id);
        }
        // If no more pending subs, historic sync for this relay is done.
        let done = self
            .pending_subs
            .get(url)
            .map(|s| s.is_empty())
            .unwrap_or(true);
        if done {
            if let Some(state) = self.relay_states.get_mut(url) {
                if state.status == SyncStatus::HistoricSync {
                    state.status = SyncStatus::Live;
                    state.historic_done = true;
                    tracing::info!(relay = %url, "Historic sync complete, now in live mode");
                }
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Per-relay sync task
// ─────────────────────────────────────────────────────────────────────────────

/// Runs the full sync lifecycle for a single relay in its own task.
///
/// 1. Connect.
/// 2. Historic sync (negentropy → REQ+EOSE with pagination).
/// 3. Live subscription.
/// 4. Forward events to the local relay.
/// 5. Notify the SyncManager on disconnect.
async fn run_relay_sync(
    conn: RelayConnection,
    url: String,
    local_relay: LocalRelay,
    database: SharedDatabase,
    write_policy: IndexWritePolicy,
    disconnect_tx: mpsc::Sender<DisconnectNote>,
    _eose_tx: mpsc::Sender<EoseNote>,
) {
    // ── Connect ────────────────────────────────────────────────────────────
    if let Err(e) = conn.connect(CONNECT_TIMEOUT_SECS).await {
        tracing::warn!(relay = %url, error = %e, "Failed to connect");
        let _ = disconnect_tx.send(DisconnectNote { relay_url: url }).await;
        return;
    }

    // ── Spawn event loop ───────────────────────────────────────────────────
    let (event_tx, mut event_rx) = mpsc::channel::<RelayEvent>(256);
    let conn_for_loop = conn.clone();
    tokio::spawn(async move {
        conn_for_loop.run_event_loop(event_tx).await;
    });

    // ── Historic sync ──────────────────────────────────────────────────────
    let filter = Filter::new().kinds(
        SYNC_KINDS
            .iter()
            .map(|k| Kind::from(*k))
            .collect::<Vec<_>>(),
    );

    let historic_done = if conn.supports_negentropy() {
        run_negentropy_sync(
            &conn,
            &url,
            filter.clone(),
            &local_relay,
            &database,
            &write_policy,
            &mut event_rx,
        )
        .await
    } else {
        false
    };

    if !historic_done {
        // Fall back to REQ+EOSE with pagination
        run_req_eose_sync(
            &conn,
            &url,
            filter.clone(),
            &local_relay,
            &database,
            &write_policy,
            &mut event_rx,
        )
        .await;
    }

    // ── Live subscription ──────────────────────────────────────────────────
    match conn.subscribe_filter(filter, false).await {
        Ok(sub_id) => {
            tracing::info!(relay = %url, sub_id = %sub_id, "Live subscription active");
        }
        Err(e) => {
            tracing::warn!(relay = %url, error = %e, "Failed to create live subscription");
        }
    }

    // ── Drain live events ──────────────────────────────────────────────────
    while let Some(event) = event_rx.recv().await {
        match event {
            RelayEvent::Event(ev, _sub_id) => {
                save_event(&local_relay, &database, &write_policy, &url, *ev).await;
            }
            RelayEvent::Disconnected | RelayEvent::Shutdown => break,
            _ => {}
        }
    }

    let _ = disconnect_tx
        .send(DisconnectNote {
            relay_url: url.clone(),
        })
        .await;
    tracing::info!(relay = %url, "Relay sync task ended");
}

// ─────────────────────────────────────────────────────────────────────────────
// Negentropy historic sync
// ─────────────────────────────────────────────────────────────────────────────

/// Attempt NIP-77 negentropy sync.  Returns `true` if it succeeded (even if
/// there were zero missing events), `false` if negentropy is unsupported.
async fn run_negentropy_sync(
    conn: &RelayConnection,
    url: &str,
    filter: Filter,
    local_relay: &LocalRelay,
    database: &SharedDatabase,
    write_policy: &IndexWritePolicy,
    event_rx: &mut mpsc::Receiver<RelayEvent>,
) -> bool {
    let result = match conn.negentropy_sync_diff(filter).await {
        Ok(r) => r,
        Err(_) => return false,
    };

    if result.remote_only.is_empty() {
        tracing::info!(relay = %url, "Negentropy: already in sync");
        return true;
    }

    tracing::info!(
        relay = %url,
        missing = result.remote_only.len(),
        "Negentropy: fetching missing events"
    );

    // Fetch missing events in chunks of 300
    for chunk in result.remote_only.chunks(300) {
        let id_filter = Filter::new().ids(chunk.iter().copied());
        let sub_id = match conn.subscribe_filter(id_filter, true).await {
            Ok(id) => id,
            Err(e) => {
                tracing::warn!(relay = %url, error = %e, "Failed to subscribe for missing IDs");
                continue;
            }
        };

        // Drain until EOSE for this sub
        loop {
            match event_rx.recv().await {
                Some(RelayEvent::Event(ev, _)) => {
                    save_event(local_relay, database, write_policy, url, *ev).await;
                }
                Some(RelayEvent::EndOfStoredEvents(s)) if s == sub_id => break,
                Some(RelayEvent::Disconnected) | Some(RelayEvent::Shutdown) | None => {
                    return true; // disconnected mid-sync — caller will reconnect
                }
                _ => {}
            }
        }
    }

    true
}

// ─────────────────────────────────────────────────────────────────────────────
// REQ+EOSE historic sync with pagination
// ─────────────────────────────────────────────────────────────────────────────

/// Fetch all historic events using REQ+EOSE, paginating via `until` when a
/// page returns `PAGE_SIZE` or more events.
async fn run_req_eose_sync(
    conn: &RelayConnection,
    url: &str,
    base_filter: Filter,
    local_relay: &LocalRelay,
    database: &SharedDatabase,
    write_policy: &IndexWritePolicy,
    event_rx: &mut mpsc::Receiver<RelayEvent>,
) {
    let mut until: Option<Timestamp> = None;
    let mut total = 0usize;

    loop {
        let mut filter = base_filter.clone().limit(PAGE_SIZE);
        if let Some(ts) = until {
            filter = filter.until(ts);
        }

        let sub_id = match conn.subscribe_filter(filter, true).await {
            Ok(id) => id,
            Err(e) => {
                tracing::warn!(relay = %url, error = %e, "REQ+EOSE subscribe failed");
                return;
            }
        };

        let mut page_count = 0usize;
        let mut min_ts: Option<Timestamp> = None;

        loop {
            match event_rx.recv().await {
                Some(RelayEvent::Event(ev, _)) => {
                    let ts = ev.created_at;
                    min_ts = Some(match min_ts {
                        Some(m) if ts < m => ts,
                        Some(m) => m,
                        None => ts,
                    });
                    page_count += 1;
                    save_event(local_relay, database, write_policy, url, *ev).await;
                }
                Some(RelayEvent::EndOfStoredEvents(s)) if s == sub_id => break,
                Some(RelayEvent::Disconnected) | Some(RelayEvent::Shutdown) | None => {
                    tracing::info!(relay = %url, total, "REQ+EOSE sync interrupted by disconnect");
                    return;
                }
                _ => {}
            }
        }

        total += page_count;
        tracing::debug!(relay = %url, page_count, total, "REQ+EOSE page complete");

        if page_count < PAGE_SIZE {
            // Last page — done
            break;
        }

        // More pages: set `until` to the oldest event we saw
        until = min_ts;
        if until.is_none() {
            break;
        }
    }

    tracing::info!(relay = %url, total, "REQ+EOSE historic sync complete");
}

// ─────────────────────────────────────────────────────────────────────────────
// Self-subscriber
// ─────────────────────────────────────────────────────────────────────────────

/// Subscribe to the local relay and forward newly discovered relay URLs to
/// the SyncManager via `new_relay_tx`.
async fn run_self_subscriber(
    own_url: String,
    _database: SharedDatabase,
    new_relay_tx: mpsc::Sender<String>,
) {
    let client = Client::default();
    if let Err(e) = client.add_relay(&own_url).await {
        tracing::error!(url = %own_url, error = %e, "Self-subscriber: failed to add own relay");
        return;
    }
    client.connect().await;

    let filter = Filter::new().kinds(
        SYNC_KINDS
            .iter()
            .map(|k| Kind::from(*k))
            .collect::<Vec<_>>(),
    );

    if let Err(e) = client.subscribe(filter, None).await {
        tracing::error!(error = %e, "Self-subscriber: failed to subscribe");
        return;
    }

    tracing::info!(url = %own_url, "Self-subscriber started");

    let mut notifications = client.notifications();
    loop {
        match notifications.recv().await {
            Ok(RelayPoolNotification::Event { event, .. }) => {
                for url in extract_relay_urls(&event) {
                    let _ = new_relay_tx.send(url).await;
                }
            }
            Ok(RelayPoolNotification::Shutdown) => break,
            Err(_) => break,
            _ => {}
        }
    }

    tracing::info!("Self-subscriber stopped");
}

// ─────────────────────────────────────────────────────────────────────────────
// Helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Extract relay WebSocket URLs from a 30617 / 10317 event's tags.
///
/// Sources:
/// - `relays` tag: `["relays", "wss://...", ...]`
/// - `clone` tag: `["clone", "https://host/repo.git", ...]` → converted to `wss://host`
fn extract_relay_urls(event: &Event) -> HashSet<String> {
    let mut urls = HashSet::new();
    for tag in event.tags.iter() {
        let parts = tag.as_slice();
        if parts.is_empty() {
            continue;
        }
        match parts[0].as_str() {
            "relays" => {
                for url in parts.iter().skip(1) {
                    let s = url.to_string();
                    if s.starts_with("wss://") || s.starts_with("ws://") {
                        urls.insert(s);
                    }
                }
            }
            "clone" => {
                for clone_url in parts.iter().skip(1) {
                    if let Some(relay_url) = clone_to_relay_url(clone_url) {
                        urls.insert(relay_url);
                    }
                }
            }
            _ => {}
        }
    }
    urls
}

/// Convert an HTTP(S) clone URL to a WebSocket relay URL.
fn clone_to_relay_url(clone_url: &str) -> Option<String> {
    let (scheme, rest) = if let Some(r) = clone_url.strip_prefix("https://") {
        ("wss://", r)
    } else if let Some(r) = clone_url.strip_prefix("http://") {
        ("ws://", r)
    } else {
        return None;
    };
    let host_port = rest.split('/').next()?;
    Some(format!("{}{}", scheme, host_port))
}

/// Save an event to the local database and broadcast it to WebSocket subscribers.
///
/// We save directly to the database (bypassing the write policy) because events
/// arriving via sync have already been validated by the remote relay and we trust
/// the database to deduplicate.  We still only sync the accepted kinds (30617 /
/// 10317) so the intent of the write policy is preserved.
async fn save_event(
    local_relay: &LocalRelay,
    database: &SharedDatabase,
    write_policy: &IndexWritePolicy,
    relay_url: &str,
    event: Event,
) {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use nostr_relay_builder::prelude::{PolicyResult, WritePolicy};

    let dummy_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);

    match write_policy.admit_event(&event, &dummy_addr).await {
        PolicyResult::Accept => {}
        PolicyResult::Reject(reason) => {
            tracing::debug!(
                relay = %relay_url,
                event_id = %event.id,
                reason = %reason,
                "Synced event rejected by write policy"
            );
            return;
        }
    }

    match database.save_event(&event).await {
        Ok(_) => {
            // Broadcast to connected WebSocket clients so they see the new event
            // and so the self-subscriber can pick up new relay hints.
            local_relay.notify_event(event);
        }
        Err(e) => {
            tracing::debug!(
                relay = %relay_url,
                event_id = %event.id,
                error = %e,
                "Failed to save synced event"
            );
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Reconnect timer
// ─────────────────────────────────────────────────────────────────────────────

/// Background task that periodically reconnects disconnected relays.
pub async fn run_reconnect_timer(
    manager: Arc<Mutex<SyncManager>>,
    mut shutdown_rx: broadcast::Receiver<()>,
) {
    let interval = Duration::from_secs(RECONNECT_DELAY_SECS);
    loop {
        tokio::select! {
            _ = tokio::time::sleep(interval) => {
                let mut m = manager.lock().await;
                let disconnected: Vec<String> = m
                    .relay_states
                    .iter()
                    .filter(|(_, s)| s.status == SyncStatus::Disconnected)
                    .map(|(url, _)| url.clone())
                    .collect();
                for url in disconnected {
                    m.spawn_connection(&url).await;
                }
            }
            _ = shutdown_rx.recv() => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clone_to_relay_url_https() {
        assert_eq!(
            clone_to_relay_url("https://git.example.com/user/repo.git"),
            Some("wss://git.example.com".to_string())
        );
    }

    #[test]
    fn clone_to_relay_url_http() {
        assert_eq!(
            clone_to_relay_url("http://localhost:3000/repo.git"),
            Some("ws://localhost:3000".to_string())
        );
    }

    #[test]
    fn clone_to_relay_url_unsupported() {
        assert_eq!(clone_to_relay_url("git://example.com/repo.git"), None);
        assert_eq!(clone_to_relay_url("ssh://git@example.com/repo.git"), None);
    }
}
