//! Single relay connection for the sync agent.
//!
//! Wraps a nostr-sdk `Client` (single-relay mode) and exposes:
//! - `connect()` — establish the WebSocket connection
//! - `run_event_loop()` — forward relay notifications to a channel
//! - `subscribe_filter()` — send a REQ subscription
//! - `negentropy_sync_diff()` — NIP-77 dry-run reconciliation
//! - `mark_negentropy_unsupported()` / `supports_negentropy()`

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;

use nostr_sdk::prelude::*;
use nostr_sdk::prelude::MachineReadablePrefix;
use tokio::sync::mpsc;

use crate::nostr::builder::SharedDatabase;

// ─────────────────────────────────────────────────────────────────────────────
// Public types
// ─────────────────────────────────────────────────────────────────────────────

/// Why a relay refused to serve our subscription.
///
/// Detected from `CLOSED` messages with machine-readable prefixes (NIP-01 /
/// NIP-42) and from the SDK's `AuthenticationFailed` notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectionReason {
    /// Relay requires NIP-42 authentication (`auth-required:`).
    AuthRequired,
    /// Relay policy blocks our query (`restricted:` or `blocked:`).
    PolicyBlocked,
}

impl std::fmt::Display for RejectionReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RejectionReason::AuthRequired => write!(f, "auth-required"),
            RejectionReason::PolicyBlocked => write!(f, "policy-blocked"),
        }
    }
}

/// Events forwarded from the relay notification loop to the SyncManager.
#[derive(Debug)]
pub enum RelayEvent {
    Event(Box<Event>, SubscriptionId),
    EndOfStoredEvents(SubscriptionId),
    Notice(String),
    /// Relay is reachable but actively rejected our subscription.
    Rejected(RejectionReason),
    Disconnected,
    Shutdown,
}

/// Result of a NIP-77 negentropy dry-run.
pub struct NegentropySyncResult {
    /// Event IDs present on the remote but not locally.
    pub remote_only: Vec<EventId>,
}

// ─────────────────────────────────────────────────────────────────────────────
// RelayConnection
// ─────────────────────────────────────────────────────────────────────────────

/// Manages a single outbound WebSocket connection to an external relay.
#[derive(Clone)]
pub struct RelayConnection {
    url: String,
    client: Client,
    #[allow(dead_code)]
    database: Option<SharedDatabase>,
    /// 0 = unknown, 1 = supported, 2 = confirmed unsupported
    nip77_supported: Arc<AtomicU8>,
    nip77_warning_logged: Arc<AtomicBool>,
}

impl RelayConnection {
    /// Normalise a relay URL: add `wss://` if no scheme is present.
    pub fn normalize_url(url: &str) -> String {
        if url.starts_with("wss://") || url.starts_with("ws://") {
            url.to_string()
        } else {
            format!("wss://{}", url)
        }
    }

    /// Create a connection without a local database (no negentropy support).
    pub fn new(url: String) -> Self {
        let normalized = Self::normalize_url(&url);
        Self {
            url: normalized,
            client: Client::default(),
            database: None,
            nip77_supported: Arc::new(AtomicU8::new(0)),
            nip77_warning_logged: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Create a connection with a local database for negentropy reconciliation.
    pub fn new_with_database(url: String, database: SharedDatabase) -> Self {
        let normalized = Self::normalize_url(&url);
        Self {
            url: normalized,
            client: Client::default(),
            database: Some(database),
            nip77_supported: Arc::new(AtomicU8::new(0)),
            nip77_warning_logged: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Connection lifecycle
    // ─────────────────────────────────────────────────────────────────────────

    /// Add the relay to the client and attempt to connect within `timeout_secs`.
    pub async fn connect(&self, timeout_secs: u64) -> Result<(), String> {
        self.client
            .add_relay(&self.url)
            .await
            .map_err(|e| format!("add_relay {}: {}", self.url, e))?;

        self.client
            .try_connect_relay(&self.url, Duration::from_secs(timeout_secs))
            .await
            .map_err(|e| format!("connect {}: {}", self.url, e))?;

        tracing::info!(url = %self.url, "Connected to relay");
        Ok(())
    }

    /// Disconnect from the relay.
    pub async fn disconnect(&self) {
        self.client.disconnect().await;
        tracing::debug!(url = %self.url, "Disconnected from relay");
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Event loop
    // ─────────────────────────────────────────────────────────────────────────

    /// Run the notification loop, forwarding events to `tx` until the relay
    /// disconnects or the channel is closed.
    pub async fn run_event_loop(self, tx: mpsc::Sender<RelayEvent>) {
        let url = self.url.clone();

        let relay = match self.client.relay(&self.url).await {
            Ok(r) => r,
            Err(e) => {
                tracing::error!(relay = %url, error = %e, "Failed to get relay handle");
                return;
            }
        };

        let mut notifications = relay.notifications();

        loop {
            match notifications.recv().await {
                Ok(notification) => match notification {
                    RelayNotification::Event {
                        event,
                        subscription_id,
                    } => {
                        if tx
                            .send(RelayEvent::Event(Box::new(*event), subscription_id))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    RelayNotification::Message { message } => match message {
                        RelayMessage::EndOfStoredEvents(sub_id) => {
                            if tx
                                .send(RelayEvent::EndOfStoredEvents(sub_id.into_owned()))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        RelayMessage::Notice(msg) => {
                            let lower = msg.to_lowercase();
                            if lower.contains("negentropy")
                                || lower.contains("neg-")
                                || lower.contains("envelope")
                            {
                                self.mark_negentropy_unsupported();
                            }
                            let _ = tx.send(RelayEvent::Notice(msg.to_string())).await;
                        }
                        RelayMessage::Closed { message, .. } => {
                            // Detect machine-readable rejection prefixes on CLOSED messages.
                            if let Some(reason) = rejection_reason_from_closed(&message) {
                                tracing::info!(
                                    relay = %url,
                                    reason = %reason,
                                    message = %message,
                                    "Relay rejected subscription"
                                );
                                let _ = tx.send(RelayEvent::Rejected(reason)).await;
                            }
                            // Always continue — the relay may send more messages or
                            // disconnect cleanly afterward.
                        }
                        _ => {}
                    },
                    RelayNotification::AuthenticationFailed => {
                        // NIP-42: relay sent AUTH challenge but we didn't authenticate.
                        tracing::info!(relay = %url, "Relay requires authentication (NIP-42)");
                        let _ = tx.send(RelayEvent::Rejected(RejectionReason::AuthRequired)).await;
                    }
                    RelayNotification::RelayStatus { status } => match status {
                        RelayStatus::Disconnected | RelayStatus::Terminated => {
                            tracing::info!(relay = %url, "Relay disconnected");
                            let _ = tx.send(RelayEvent::Disconnected).await;
                            break;
                        }
                        _ => {}
                    },
                    RelayNotification::Shutdown => {
                        let _ = tx.send(RelayEvent::Shutdown).await;
                        break;
                    }
                    _ => {}
                },
                Err(_) => break,
            }
        }

        tracing::debug!(relay = %url, "Event loop terminated");
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Subscriptions
    // ─────────────────────────────────────────────────────────────────────────

    /// Send a REQ subscription.
    ///
    /// `auto_close = true` → subscription closes after EOSE (historic sync).
    /// `auto_close = false` → subscription stays open for live events.
    pub async fn subscribe_filter(
        &self,
        filter: Filter,
        auto_close: bool,
    ) -> Result<SubscriptionId, String> {
        let opts = if auto_close {
            Some(SubscribeAutoCloseOptions::default().exit_policy(ReqExitPolicy::ExitOnEOSE))
        } else {
            None
        };

        let output = self
            .client
            .subscribe(filter, opts)
            .await
            .map_err(|e| format!("subscribe on {}: {}", self.url, e))?;

        Ok(output.val)
    }

    /// Unsubscribe from all active subscriptions.
    pub async fn unsubscribe_all(&self) {
        self.client.unsubscribe_all().await;
    }

    // ─────────────────────────────────────────────────────────────────────────
    // NIP-77 negentropy
    // ─────────────────────────────────────────────────────────────────────────

    /// Returns `true` if negentropy should be attempted (unknown or confirmed supported).
    pub fn supports_negentropy(&self) -> bool {
        self.nip77_supported.load(Ordering::Relaxed) != 2
    }

    /// Mark this relay as not supporting NIP-77.
    pub fn mark_negentropy_unsupported(&self) {
        self.nip77_supported.store(2, Ordering::Relaxed);
    }

    /// Perform a NIP-77 dry-run to discover which event IDs are on the remote
    /// but not locally.  Returns `Err` if the relay doesn't support NIP-77.
    pub async fn negentropy_sync_diff(
        &self,
        filter: Filter,
    ) -> Result<NegentropySyncResult, String> {
        let sync_opts = SyncOptions::default().dry_run();

        // Poll for NIP-77 being marked unsupported (via NOTICE) while the sync runs.
        let nip77_status = self.nip77_supported.clone();
        let url = self.url.clone();
        let poll = async move {
            loop {
                if nip77_status.load(Ordering::Relaxed) == 2 {
                    return Err(format!("relay {} does not support NIP-77", url));
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };

        let result = tokio::select! {
            r = poll => r,
            r = self.client.sync(filter, &sync_opts) => {
                match r {
                    Ok(output) if output.failed.is_empty() => {
                        Ok(output.val.remote.into_iter().collect::<Vec<_>>())
                    }
                    Ok(output) => Err(format!("negentropy had failures: {:?}", output.failed)),
                    Err(e) => Err(format!("negentropy failed: {}", e)),
                }
            }
        };

        match result {
            Ok(remote_only) => {
                tracing::debug!(
                    relay = %self.url,
                    remote_only = remote_only.len(),
                    "Negentropy diff complete"
                );
                Ok(NegentropySyncResult { remote_only })
            }
            Err(e) => {
                self.mark_negentropy_unsupported();
                if !self.nip77_warning_logged.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        relay = %self.url,
                        error = %e,
                        "Negentropy diff failed, falling back to REQ+EOSE"
                    );
                }
                Err(e)
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Map a `CLOSED` message string to a [`RejectionReason`], if the prefix
/// indicates the relay is alive but refusing our subscription.
///
/// Returns `None` for prefixes that don't indicate a policy rejection (e.g.
/// `error:`, `rate-limited:`, `duplicate:`).
pub fn rejection_reason_from_closed(message: &str) -> Option<RejectionReason> {
    match MachineReadablePrefix::parse(message) {
        Some(MachineReadablePrefix::AuthRequired) => Some(RejectionReason::AuthRequired),
        Some(MachineReadablePrefix::Restricted) | Some(MachineReadablePrefix::Blocked) => {
            Some(RejectionReason::PolicyBlocked)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejection_reason_auth_required() {
        assert_eq!(
            rejection_reason_from_closed("auth-required: you must authenticate"),
            Some(RejectionReason::AuthRequired)
        );
    }

    #[test]
    fn rejection_reason_restricted() {
        assert_eq!(
            rejection_reason_from_closed("restricted: this relay is private"),
            Some(RejectionReason::PolicyBlocked)
        );
    }

    #[test]
    fn rejection_reason_blocked() {
        assert_eq!(
            rejection_reason_from_closed("blocked: invalid query, must have 'h' tag"),
            Some(RejectionReason::PolicyBlocked)
        );
    }

    #[test]
    fn rejection_reason_none_for_error() {
        assert_eq!(rejection_reason_from_closed("error: internal server error"), None);
    }

    #[test]
    fn rejection_reason_none_for_rate_limited() {
        assert_eq!(rejection_reason_from_closed("rate-limited: slow down"), None);
    }

    #[test]
    fn rejection_reason_none_for_unknown() {
        assert_eq!(rejection_reason_from_closed("something unexpected"), None);
    }

    #[test]
    fn normalize_url_adds_wss() {
        assert_eq!(
            RelayConnection::normalize_url("relay.example.com"),
            "wss://relay.example.com"
        );
    }

    #[test]
    fn normalize_url_preserves_wss() {
        assert_eq!(
            RelayConnection::normalize_url("wss://relay.example.com"),
            "wss://relay.example.com"
        );
    }

    #[test]
    fn normalize_url_preserves_ws() {
        assert_eq!(
            RelayConnection::normalize_url("ws://localhost:8080"),
            "ws://localhost:8080"
        );
    }
}
