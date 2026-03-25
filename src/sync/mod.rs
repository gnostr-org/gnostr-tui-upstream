//! Proactive sync agent for ngit-indexer.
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

pub mod health;
pub mod relay_connection;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use nostr_sdk::prelude::*;
use tokio::sync::{broadcast, mpsc, Mutex, RwLock};
use ::url::Url;

use crate::config::Config;
use crate::nostr::builder::{validate_announcement_format, SharedDatabase};
use nostr_relay_builder::prelude::LocalRelay;

use health::{create_health_tracker, HealthState, RelayHealthTracker};
use relay_connection::{RelayConnection, RelayEvent, RejectionReason};

/// Shared counter map: relay URL → (announcements, grasp_lists, deletions).
/// Written by per-relay sync tasks, read by the HTTP handler.
pub type RelayCounters = Arc<RwLock<HashMap<String, (u32, u32, u32)>>>;

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

/// Number of events per REQ page during historic sync (non-negentropy path).
const PAGE_SIZE: usize = 500;

/// Timeout for initial relay connection attempts.
const CONNECT_TIMEOUT_SECS: u64 = 10;

/// How often the reconnect timer checks for relays that are ready to retry.
const HEALTH_CHECK_INTERVAL_SECS: u64 = 10;

/// Kinds we index and sync (announcements + GRASP lists).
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

struct StatusNote {
    relay_url: String,
    status: SyncStatus,
}

// ─────────────────────────────────────────────────────────────────────────────
// Relay state
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SyncStatus {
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

/// Display priority for sorting relay groups: lower number = higher priority.
pub fn status_sort_key(status: SyncStatus, health: HealthState) -> u8 {
    match status {
        SyncStatus::Live => 0,
        SyncStatus::HistoricSync => 1,
        SyncStatus::Connecting => 2,
        SyncStatus::Disconnected => match health {
            HealthState::Healthy | HealthState::Disconnected => 3,
            HealthState::Degraded => 4,
            HealthState::Rejected => 5,
            HealthState::Dead => 6,
        },
    }
}

/// A point-in-time snapshot of a single relay's sync state, for display purposes.
#[derive(Debug, Clone)]
pub struct RelayStats {
    pub url: String,
    pub status: SyncStatus,
    pub health: HealthState,
    pub announcements: u32,
    pub grasp_lists: u32,
    pub deletions: u32,
}

impl RelayStats {
    /// Total event count (announcements + grasp lists + deletions).
    pub fn event_count(&self) -> u32 {
        self.announcements + self.grasp_lists + self.deletions
    }

    /// Sort key: primary = status priority, secondary = event count descending.
    pub fn sort_key(&self) -> (u8, std::cmp::Reverse<u32>) {
        (status_sort_key(self.status, self.health), std::cmp::Reverse(self.event_count()))
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// SyncManager
// ─────────────────────────────────────────────────────────────────────────────

/// Manages proactive synchronisation with external relays.
pub struct SyncManager {
    database: SharedDatabase,
    local_relay: LocalRelay,
    blacklist: HashSet<String>,
    /// relay URL → connection state
    relay_states: HashMap<String, RelayState>,
    /// relay URL → active connection handle
    connections: HashMap<String, RelayConnection>,
    /// relay URL → pending sub_ids for the current historic-sync page
    pending_subs: HashMap<String, HashSet<SubscriptionId>>,
    disconnect_tx: Option<mpsc::Sender<DisconnectNote>>,
    eose_tx: Option<mpsc::Sender<EoseNote>>,
    status_tx: Option<mpsc::Sender<StatusNote>>,
    /// Shared counter map written by per-relay tasks, readable without locking SyncManager.
    counters: RelayCounters,
    /// Exponential backoff and dead-relay detection.
    health_tracker: Arc<RelayHealthTracker>,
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
            blacklist,
            relay_states: HashMap::new(),
            connections: HashMap::new(),
            pending_subs: HashMap::new(),
            disconnect_tx: None,
            eose_tx: None,
            status_tx: None,
            counters: Arc::new(RwLock::new(HashMap::new())),
            health_tracker: create_health_tracker(),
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
        let (status_tx, mut status_rx) = mpsc::channel::<StatusNote>(256);

        {
            let mut m = manager.lock().await;
            m.disconnect_tx = Some(disconnect_tx);
            m.eose_tx = Some(eose_tx);
            m.status_tx = Some(status_tx);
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
                Some(note) = status_rx.recv() => {
                    let mut m = manager.lock().await;
                    m.handle_status_update(&note.relay_url, note.status);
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
    // Stats
    // ─────────────────────────────────────────────────────────────────────────

    /// Return the shared counter map so the HTTP server can read it without
    /// locking the SyncManager.
    pub fn counters(&self) -> RelayCounters {
        self.counters.clone()
    }

    /// Return a snapshot of all relay states for display on the landing page.
    /// Merges connection status from `relay_states` with live counters.
    pub async fn relay_stats(&self) -> Vec<RelayStats> {
        let counts = self.counters.read().await;
        let mut stats: Vec<RelayStats> = self
            .relay_states
            .iter()
            .map(|(url, state)| {
                let (announcements, grasp_lists, deletions) =
                    counts.get(url).copied().unwrap_or((0, 0, 0));
                let health = self.health_tracker.get_state(url);
                RelayStats {
                    url: url.clone(),
                    status: state.status,
                    health,
                    announcements,
                    grasp_lists,
                    deletions,
                }
            })
            .collect();
        stats.sort_by_key(|r| r.sort_key());
        stats
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Relay set management
    // ─────────────────────────────────────────────────────────────────────────

    /// Add a relay to the state map if it is not blacklisted and not already
    /// known.  Returns `true` if the relay was newly added.
    fn ensure_relay(&mut self, url: &str) -> bool {
        let normalised = normalise_relay_url(url);
        if let Some(reason) = should_skip_relay(&normalised) {
            tracing::debug!(relay = %normalised, reason, "Skipping relay");
            return false;
        }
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
        let status_tx = self.status_tx.clone().expect("status_tx set");
        let local_relay = self.local_relay.clone();
        let url_owned = url.to_string();
        let database = self.database.clone();
        let counters = self.counters.clone();
        let health_tracker = self.health_tracker.clone();

        tokio::spawn(async move {
            run_relay_sync(
                conn,
                url_owned,
                local_relay,
                database,
                counters,
                health_tracker,
                disconnect_tx,
                eose_tx,
                status_tx,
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
        tracing::info!(relay = %url, "Relay disconnected; reconnect timer will retry with backoff");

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

    fn handle_status_update(&mut self, url: &str, status: SyncStatus) {
        if let Some(state) = self.relay_states.get_mut(url) {
            state.status = status;
            if status == SyncStatus::Live {
                state.historic_done = true;
            }
        }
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

/// Outcome of a single REQ+EOSE historic sync pass.
#[derive(Debug, PartialEq, Eq)]
enum SyncOutcome {
    /// All pages fetched successfully.
    Complete,
    /// Relay actively rejected the subscription (auth / policy).
    Rejected(RejectionReason),
    /// Connection dropped unexpectedly before EOSE.
    Disconnected,
}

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
    counters: RelayCounters,
    health_tracker: Arc<RelayHealthTracker>,
    disconnect_tx: mpsc::Sender<DisconnectNote>,
    _eose_tx: mpsc::Sender<EoseNote>,
    status_tx: mpsc::Sender<StatusNote>,
) {
    // ── Connect ────────────────────────────────────────────────────────────
    if let Err(e) = conn.connect(CONNECT_TIMEOUT_SECS).await {
        tracing::warn!(relay = %url, error = %e, "Failed to connect");
        health_tracker.record_failure(&url);
        let _ = disconnect_tx.send(DisconnectNote { relay_url: url }).await;
        return;
    }

    // Do not record success yet — wait until historic sync completes.  If the
    // relay requires auth or closes the connection immediately after our first
    // REQ, we want the failure streak to accumulate so the relay eventually
    // goes Dead rather than being retried indefinitely.

    let _ = status_tx
        .send(StatusNote {
            relay_url: url.clone(),
            status: SyncStatus::HistoricSync,
        })
        .await;

    // ── Spawn event loop ───────────────────────────────────────────────────
    let (event_tx, mut event_rx) = mpsc::channel::<RelayEvent>(256);
    let conn_for_loop = conn.clone();
    tokio::spawn(async move {
        conn_for_loop.run_event_loop(event_tx).await;
    });

    // ── Historic sync (REQ+EOSE only — negentropy disabled for accurate counts) ──

    // Filter 1: repository announcements and GRASP lists.
    let announce_filter = Filter::new().kinds(
        SYNC_KINDS
            .iter()
            .map(|k| Kind::from(*k))
            .collect::<Vec<_>>(),
    );

    // Filter 2: NIP-09 deletion requests targeting kind 30617 announcements.
    // Using #k tag so we only pull deletions relevant to announcements, not
    // unrelated kind 5 events from the relay.
    let deletion_filter = Filter::new()
        .kind(Kind::EventDeletion)
        .custom_tag(SingleLetterTag::lowercase(Alphabet::K), "30617");

    // Reset counters for this relay before historic sync so the count reflects
    // exactly what we see during this sync session.
    {
        let mut map = counters.write().await;
        map.insert(url.clone(), (0, 0, 0));
    }

    let announce_outcome = run_req_eose_sync(&conn, &url, announce_filter.clone(), &local_relay, &database, &counters, &mut event_rx)
        .await;

    // Propagate rejection / disconnect before attempting the deletion phase.
    let deletion_outcome = match announce_outcome {
        SyncOutcome::Complete => {
            run_req_eose_sync(&conn, &url, deletion_filter.clone(), &local_relay, &database, &counters, &mut event_rx)
                .await
        }
        other => other,
    };

    match deletion_outcome {
        SyncOutcome::Complete => {
            // Historic sync completed successfully — the relay is usable.
            health_tracker.record_success(&url);
        }
        SyncOutcome::Rejected(reason) => {
            tracing::info!(relay = %url, %reason, "Historic sync rejected; relay is reachable but won't serve us");
            health_tracker.record_rejection(&url);
            let _ = disconnect_tx
                .send(DisconnectNote { relay_url: url })
                .await;
            return;
        }
        SyncOutcome::Disconnected => {
            tracing::info!(relay = %url, "Historic sync interrupted by disconnect; recording failure");
            health_tracker.record_failure(&url);
            let _ = disconnect_tx
                .send(DisconnectNote { relay_url: url })
                .await;
            return;
        }
    }

    let _ = status_tx
        .send(StatusNote {
            relay_url: url.clone(),
            status: SyncStatus::Live,
        })
        .await;

    // ── Live subscriptions ─────────────────────────────────────────────────
    for (filter, label) in [
        (announce_filter, "announcements/lists"),
        (deletion_filter, "deletion requests"),
    ] {
        match conn.subscribe_filter(filter, false).await {
            Ok(sub_id) => {
                tracing::info!(relay = %url, sub_id = %sub_id, label, "Live subscription active");
            }
            Err(e) => {
                tracing::warn!(relay = %url, error = %e, label, "Failed to create live subscription");
            }
        }
    }

    // ── Drain live events ──────────────────────────────────────────────────
    let mut clean_shutdown = false;
    while let Some(event) = event_rx.recv().await {
        match event {
            RelayEvent::Event(ev, _sub_id) => {
                save_event(&local_relay, &database, &url, &counters, *ev).await;
            }
            RelayEvent::Shutdown => {
                clean_shutdown = true;
                break;
            }
            RelayEvent::Disconnected => break,
            _ => {}
        }
    }

    // Record the disconnect in the health tracker so the reconnect timer
    // knows whether to apply backoff or just mark it disconnected.
    if clean_shutdown {
        health_tracker.record_disconnect(&url);
    } else {
        health_tracker.record_failure(&url);
    }

    let _ = disconnect_tx
        .send(DisconnectNote {
            relay_url: url.clone(),
        })
        .await;
    tracing::info!(relay = %url, "Relay sync task ended");
}

// ─────────────────────────────────────────────────────────────────────────────
// REQ+EOSE historic sync with pagination
// ─────────────────────────────────────────────────────────────────────────────

/// Fetch all historic events using REQ+EOSE, paginating via `until` when a
/// page returns `PAGE_SIZE` or more events.
///
/// Returns a [`SyncOutcome`] indicating whether the sync completed, was
/// rejected by the relay (auth / policy), or was interrupted by a disconnect.
async fn run_req_eose_sync(
    conn: &RelayConnection,
    url: &str,
    base_filter: Filter,
    local_relay: &LocalRelay,
    database: &SharedDatabase,
    counters: &RelayCounters,
    event_rx: &mut mpsc::Receiver<RelayEvent>,
) -> SyncOutcome {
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
                return SyncOutcome::Disconnected;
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
                    save_event(local_relay, database, url, counters, *ev).await;
                }
                Some(RelayEvent::EndOfStoredEvents(s)) if s == sub_id => break,
                Some(RelayEvent::Rejected(reason)) => {
                    tracing::info!(relay = %url, %reason, "REQ+EOSE sync rejected by relay");
                    return SyncOutcome::Rejected(reason);
                }
                Some(RelayEvent::Disconnected) | Some(RelayEvent::Shutdown) | None => {
                    tracing::info!(relay = %url, total, "REQ+EOSE sync interrupted by disconnect");
                    return SyncOutcome::Disconnected;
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
    SyncOutcome::Complete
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

/// Normalise a relay URL: lowercase and strip trailing slashes.
fn normalise_relay_url(url: &str) -> String {
    url.to_lowercase().trim_end_matches('/').to_string()
}

/// Returns `Some(reason)` if the relay URL should be skipped, `None` if it is acceptable.
///
/// Skipped cases:
/// - Fails to parse as a valid URL
/// - Scheme is not `wss://`
/// - Contains a query string (e.g. `?broadcast=true`)
/// - `.onion` hostname (Tor hidden services — not reachable from a clearnet indexer)
/// - `localhost`, `127.0.0.1`, or `::1` loopback address
fn should_skip_relay(url: &str) -> Option<&'static str> {
    let parsed = match Url::parse(url) {
        Ok(u) => u,
        Err(_) => return Some("invalid URL"),
    };
    if parsed.scheme() != "wss" {
        return Some("not a wss:// URL");
    }
    if parsed.query().is_some() {
        return Some("URL contains query parameters");
    }
    let host_str = parsed.host_str().unwrap_or("");
    // A comma in the host means the value is a comma-separated list, not a URL.
    if host_str.contains(',') {
        return Some("invalid host (comma-separated list?)");
    }
    if host_str.ends_with(".onion") {
        return Some(".onion address");
    }
    // Use the parsed Host enum so IPv6 addresses are matched without brackets.
    match parsed.host() {
        Some(::url::Host::Domain(h)) if h == "localhost" => return Some("loopback address"),
        Some(::url::Host::Ipv4(ip)) if ip.is_loopback() => return Some("loopback address"),
        Some(::url::Host::Ipv6(ip)) if ip.is_loopback() => return Some("loopback address"),
        _ => {}
    }
    None
}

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

/// Validate, save, and count an event received from an external relay.
///
/// Validation is applied directly from the event rather than via the write
/// policy (which exists for WebSocket clients).  Only kinds 30617, 10317, and
/// 5 (deletion) are accepted; kind 30617 must also pass NIP-34 format checks.
///
/// The per-relay counter is incremented for every event that passes validation,
/// regardless of whether it was already in the database — this gives an accurate
/// count of what the relay is serving.
async fn save_event(
    local_relay: &LocalRelay,
    database: &SharedDatabase,
    relay_url: &str,
    counters: &RelayCounters,
    event: Event,
) {
    // Handle kind 5 deletion requests before the is_announcement classification.
    if event.kind == Kind::EventDeletion {
        // NIP-09: process deletion requests targeting kind 30617 announcements.
        apply_deletion_request(database, relay_url, &event).await;
        // Store the deletion event so it can suppress re-acceptance of the
        // deleted announcement if it arrives again later.
        match database.save_event(&event).await {
            Ok(_) => {
                // Count the deletion request.
                {
                    let mut map = counters.write().await;
                    let entry = map.entry(relay_url.to_string()).or_insert((0, 0, 0));
                    entry.2 += 1;
                }
                local_relay.notify_event(event);
            }
            Err(e) => {
                tracing::debug!(
                    relay = %relay_url,
                    event_id = %event.id,
                    error = %e,
                    "Failed to save deletion event"
                );
            }
        }
        return;
    }

    let is_announcement = match event.kind {
        Kind::GitRepoAnnouncement => {
            if let Err(reason) = validate_announcement_format(&event) {
                tracing::debug!(
                    relay = %relay_url,
                    event_id = %event.id,
                    reason = %reason,
                    "Dropping malformed kind 30617 announcement"
                );
                return;
            }
            true
        }
        k if k == Kind::from(10317u16) => false,
        _ => {
            // Unexpected kind — the filter should prevent this, but be defensive.
            tracing::debug!(
                relay = %relay_url,
                event_id = %event.id,
                kind = event.kind.as_u16(),
                "Dropping unexpected event kind from sync"
            );
            return;
        }
    };

    // Increment the counter for this relay regardless of DB dedup status.
    {
        let mut map = counters.write().await;
        let entry = map.entry(relay_url.to_string()).or_insert((0, 0, 0));
        if is_announcement {
            entry.0 += 1;
        } else {
            entry.1 += 1;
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

/// Process a NIP-09 kind 5 deletion request.
///
/// Finds any kind 30617 announcements in the local database that are targeted
/// by this deletion event (via `e` or `a` tags) and removes them, provided:
/// - The deletion event's pubkey matches the announcement's pubkey (author-only).
/// - For `a`-tag references, the announcement's `created_at` is ≤ the deletion
///   event's `created_at` (per NIP-09 semantics).
async fn apply_deletion_request(database: &SharedDatabase, relay_url: &str, deletion: &Event) {
    let author = &deletion.pubkey;
    let deletion_created_at = deletion.created_at.as_secs();

    for tag in deletion.tags.iter() {
        let parts = tag.as_slice();
        if parts.len() < 2 {
            continue;
        }
        match parts[0].as_str() {
            "e" => {
                // Specific event ID reference.
                let target_id_hex = &parts[1];
                let Ok(target_id) = EventId::from_hex(target_id_hex) else {
                    continue;
                };
                let filter = Filter::new()
                    .kind(Kind::GitRepoAnnouncement)
                    .id(target_id)
                    .author(*author);
                match database.query(filter).await {
                    Ok(events) => {
                        for ev in events.iter() {
                            tracing::info!(
                                relay = %relay_url,
                                event_id = %ev.id,
                                author = %author.to_hex(),
                                "Deletion request: removing kind 30617 announcement by event ID"
                            );
                            if let Err(e) = database.delete(Filter::new().id(ev.id)).await {
                                tracing::warn!(
                                    relay = %relay_url,
                                    event_id = %ev.id,
                                    error = %e,
                                    "Failed to delete announcement"
                                );
                            }
                        }
                    }
                    Err(e) => {
                        tracing::debug!(relay = %relay_url, error = %e, "DB query failed during deletion");
                    }
                }
            }
            "a" => {
                // Addressable coordinate: `<kind>:<pubkey>:<d-identifier>`.
                let coord = &parts[1];
                let coord_parts: Vec<&str> = coord.splitn(3, ':').collect();
                if coord_parts.len() != 3 || coord_parts[0] != "30617" {
                    continue;
                }
                let coord_pubkey_hex = coord_parts[1];
                let identifier = coord_parts[2];

                // Coordinate pubkey must match the deletion author.
                if coord_pubkey_hex != author.to_hex() {
                    tracing::debug!(
                        relay = %relay_url,
                        coord_pubkey = %coord_pubkey_hex,
                        deletion_author = %author.to_hex(),
                        "Ignoring deletion: coordinate pubkey does not match deletion author"
                    );
                    continue;
                }

                let filter = Filter::new()
                    .kind(Kind::GitRepoAnnouncement)
                    .author(*author)
                    .identifier(identifier);
                match database.query(filter).await {
                    Ok(events) => {
                        for ev in events.iter() {
                            // Per NIP-09: only delete versions created at or before
                            // the deletion event's timestamp.
                            if ev.created_at.as_secs() <= deletion_created_at {
                                tracing::info!(
                                    relay = %relay_url,
                                    event_id = %ev.id,
                                    identifier = %identifier,
                                    author = %author.to_hex(),
                                    "Deletion request: removing kind 30617 announcement by coordinate"
                                );
                                if let Err(e) = database.delete(Filter::new().id(ev.id)).await {
                                    tracing::warn!(
                                        relay = %relay_url,
                                        event_id = %ev.id,
                                        error = %e,
                                        "Failed to delete announcement"
                                    );
                                }
                            } else {
                                tracing::debug!(
                                    relay = %relay_url,
                                    event_id = %ev.id,
                                    identifier = %identifier,
                                    "Ignoring deletion: announcement is newer than deletion request"
                                );
                            }
                        }
                    }
                    Err(e) => {
                        tracing::debug!(relay = %relay_url, error = %e, "DB query failed during deletion");
                    }
                }
            }
            _ => {}
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Reconnect timer
// ─────────────────────────────────────────────────────────────────────────────

/// Background task that periodically reconnects disconnected relays.
///
/// Checks every [`HEALTH_CHECK_INTERVAL_SECS`] seconds.  For each relay that
/// is `Disconnected` it asks the health tracker whether the backoff period has
/// elapsed before spawning a new connection.  Dead relays (24 h+ of failures)
/// are retried once per day; healthy/degraded relays use exponential backoff.
pub async fn run_reconnect_timer(
    manager: Arc<Mutex<SyncManager>>,
    mut shutdown_rx: broadcast::Receiver<()>,
) {
    let interval = Duration::from_secs(HEALTH_CHECK_INTERVAL_SECS);
    loop {
        tokio::select! {
            _ = tokio::time::sleep(interval) => {
                let mut m = manager.lock().await;
                let candidates: Vec<String> = m
                    .relay_states
                    .iter()
                    .filter(|(_, s)| s.status == SyncStatus::Disconnected)
                    .map(|(url, _)| url.clone())
                    .collect();

                for url in candidates {
                    if m.health_tracker.should_attempt(&url) {
                        let state = m.health_tracker.get_state(&url);
                        if state == health::HealthState::Dead {
                            tracing::info!(relay = %url, "Retrying dead relay (once-per-day attempt)");
                        }
                        m.spawn_connection(&url).await;
                    } else if let Some(remaining) = m.health_tracker.remaining_backoff(&url) {
                        tracing::debug!(
                            relay = %url,
                            backoff_secs = remaining.as_secs(),
                            "Relay in backoff, skipping reconnect"
                        );
                    }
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

    // ── normalise_relay_url ───────────────────────────────────────────────────

    #[test]
    fn normalise_strips_trailing_slash() {
        assert_eq!(
            normalise_relay_url("wss://relay.example.com/"),
            "wss://relay.example.com"
        );
    }

    #[test]
    fn normalise_strips_multiple_trailing_slashes() {
        assert_eq!(
            normalise_relay_url("wss://relay.example.com///"),
            "wss://relay.example.com"
        );
    }

    #[test]
    fn normalise_lowercases() {
        assert_eq!(
            normalise_relay_url("wss://Relay.Example.COM/"),
            "wss://relay.example.com"
        );
    }

    #[test]
    fn normalise_no_scheme_added() {
        // No scheme should be left as-is (will be rejected by should_skip_relay).
        assert_eq!(normalise_relay_url("relay.example.com"), "relay.example.com");
    }

    // ── should_skip_relay ─────────────────────────────────────────────────────

    #[test]
    fn skip_invalid_url() {
        // Comma-separated list is not a valid URL.
        assert!(should_skip_relay(
            "wss://relay.ngit.dev,wss://gitnostr.com,wss://relay.damus.io"
        )
        .is_some());
        assert!(should_skip_relay("not a url at all").is_some());
    }

    #[test]
    fn skip_no_scheme() {
        assert!(should_skip_relay("relay.example.com").is_some());
    }

    #[test]
    fn skip_ws_scheme() {
        assert!(should_skip_relay("ws://relay.example.com").is_some());
        assert!(should_skip_relay("ws://relay.example.com:8080").is_some());
    }

    #[test]
    fn skip_query_parameters() {
        assert!(should_skip_relay(
            "wss://filter.nostr.wine/npub1abc?broadcast=true"
        )
        .is_some());
        assert!(should_skip_relay("wss://relay.example.com/?foo=bar").is_some());
    }

    #[test]
    fn skip_onion_address() {
        assert!(should_skip_relay("wss://abcdefg.onion").is_some());
    }

    #[test]
    fn skip_localhost() {
        assert!(should_skip_relay("wss://localhost").is_some());
        assert!(should_skip_relay("wss://localhost:8080").is_some());
        assert!(should_skip_relay("wss://127.0.0.1").is_some());
        assert!(should_skip_relay("wss://127.0.0.1:7777").is_some());
        assert!(should_skip_relay("wss://[::1]").is_some());
        assert!(should_skip_relay("wss://[::1]:7777").is_some());
    }

    #[test]
    fn allow_normal_relay() {
        assert!(should_skip_relay("wss://relay.example.com").is_none());
        assert!(should_skip_relay("wss://relay.example.com:443").is_none());
    }
}
