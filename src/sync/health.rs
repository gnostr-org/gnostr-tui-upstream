//! Relay health tracking with exponential backoff and dead relay detection.
//!
//! ## Health states
//!
//! - **Healthy** — connected, no recent failures, proven stable
//! - **Disconnected** — not connected, no recent failures
//! - **Degraded** — connection failures present; retrying with exponential backoff
//! - **Dead** — 24 h+ of continuous failures; retried once per day
//! - **Rejected** — relay is reachable but actively refuses our queries (auth-required, policy-blocked)
//!
//! Adapted from ngit-grasp's `sync/health.rs`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::DashMap;

/// Hours of continuous failures before a relay is considered dead.
const DEAD_THRESHOLD_HOURS: u64 = 24;

/// How often dead relays are retried (once per 24 h).
const DEAD_RETRY_INTERVAL_HOURS: u64 = 24;

/// How often rejected relays are retried (once per 7 days).
/// Policy changes are rare; no point hammering them.
const REJECTED_RETRY_INTERVAL_HOURS: u64 = 168;

/// Default base backoff in seconds (first failure waits this long).
pub const DEFAULT_BASE_BACKOFF_SECS: u64 = 5;

/// Default maximum backoff cap in seconds (1 hour).
pub const DEFAULT_MAX_BACKOFF_SECS: u64 = 3600;

/// Minimum time a relay must stay connected after failures before being
/// considered fully healthy again (5 minutes).
const STABILITY_PERIOD_SECS: u64 = 300;

// ─────────────────────────────────────────────────────────────────────────────
// HealthState
// ─────────────────────────────────────────────────────────────────────────────

/// Health state of a relay connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealthState {
    Healthy,
    Disconnected,
    Degraded,
    Dead,
    /// Relay is reachable but actively refuses our queries.
    ///
    /// Examples: NIP-42 auth-required, restricted/blocked policy.
    /// Retried infrequently — the relay is unlikely to change its policy soon.
    Rejected,
}

impl std::fmt::Display for HealthState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HealthState::Healthy => write!(f, "healthy"),
            HealthState::Disconnected => write!(f, "disconnected"),
            HealthState::Degraded => write!(f, "degraded"),
            HealthState::Dead => write!(f, "dead"),
            HealthState::Rejected => write!(f, "rejected"),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// RelayHealth (per-relay data)
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default)]
pub struct RelayHealth {
    pub connected: bool,
    pub consecutive_failures: u32,
    pub first_failure_time: Option<Instant>,
    pub last_failure_time: Option<Instant>,
    pub last_success_time: Option<Instant>,
    /// Earliest time the next connection attempt should be made.
    pub next_retry_at: Option<Instant>,
    /// Set when the relay actively rejected our subscription (auth / policy).
    /// Cleared on a successful historic sync.
    pub rejected: bool,
}

impl RelayHealth {
    /// Compute the current health state from stored data.
    pub fn state(&self) -> HealthState {
        // Rejected takes priority — the relay is reachable but won't serve us.
        if self.rejected {
            return HealthState::Rejected;
        }

        let now = Instant::now();

        // Dead: 24 h+ of continuous failures.
        if let Some(first) = self.first_failure_time {
            if now.duration_since(first) >= Duration::from_secs(DEAD_THRESHOLD_HOURS * 3600) {
                return HealthState::Dead;
            }
        }

        // Degraded: active failure streak.
        if self.consecutive_failures > 0 {
            return HealthState::Degraded;
        }

        // Degraded: in stability period after recovery.
        if let (Some(last_success), Some(last_failure)) =
            (self.last_success_time, self.last_failure_time)
        {
            if last_success > last_failure {
                let since_recovery = now.duration_since(last_success);
                if since_recovery < Duration::from_secs(STABILITY_PERIOD_SECS) {
                    return HealthState::Degraded;
                }
            }
        }

        if self.connected {
            HealthState::Healthy
        } else {
            HealthState::Disconnected
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// RelayHealthTracker
// ─────────────────────────────────────────────────────────────────────────────

/// Thread-safe tracker for relay connection health.
#[derive(Debug)]
pub struct RelayHealthTracker {
    health: DashMap<String, RelayHealth>,
    base_backoff_secs: u64,
    max_backoff_secs: u64,
}

impl RelayHealthTracker {
    pub fn new(base_backoff_secs: u64, max_backoff_secs: u64) -> Self {
        Self {
            health: DashMap::new(),
            base_backoff_secs,
            max_backoff_secs,
        }
    }

    pub fn with_defaults() -> Self {
        Self::new(DEFAULT_BASE_BACKOFF_SECS, DEFAULT_MAX_BACKOFF_SECS)
    }

    /// The base backoff duration — useful for sizing connection timeouts.
    pub fn base_backoff_secs(&self) -> u64 {
        self.base_backoff_secs
    }

    // ── State transitions ─────────────────────────────────────────────────────

    /// Record a successful historic sync.  Clears all failure and rejection state.
    pub fn record_success(&self, relay_url: &str) {
        let now = Instant::now();
        let mut entry = self.health.entry(relay_url.to_string()).or_default();
        let h = entry.value_mut();

        let old_state = h.state();

        h.connected = true;
        h.consecutive_failures = 0;
        h.first_failure_time = None;
        h.last_failure_time = None;
        h.last_success_time = Some(now);
        h.next_retry_at = None;
        h.rejected = false;

        if old_state != HealthState::Healthy && old_state != HealthState::Disconnected {
            tracing::info!(relay = %relay_url, was = %old_state, "Relay recovered");
        }
    }

    /// Record that the relay actively rejected our subscription.
    ///
    /// Sets the `Rejected` health state and schedules a retry after
    /// [`REJECTED_RETRY_INTERVAL_HOURS`] — policy changes are rare.
    pub fn record_rejection(&self, relay_url: &str) {
        let now = Instant::now();
        let mut entry = self.health.entry(relay_url.to_string()).or_default();
        let h = entry.value_mut();

        let was_already_rejected = h.rejected;
        h.connected = false;
        h.rejected = true;
        h.next_retry_at = Some(now + Duration::from_secs(REJECTED_RETRY_INTERVAL_HOURS * 3600));

        if !was_already_rejected {
            tracing::warn!(
                relay = %relay_url,
                retry_hours = REJECTED_RETRY_INTERVAL_HOURS,
                "Relay rejected our subscription — will retry in {} h",
                REJECTED_RETRY_INTERVAL_HOURS
            );
        }
    }

    /// Record a connection failure.  Applies exponential backoff; transitions
    /// to Dead after 24 h of continuous failures.
    pub fn record_failure(&self, relay_url: &str) {
        let now = Instant::now();
        let mut entry = self.health.entry(relay_url.to_string()).or_default();
        let h = entry.value_mut();

        let old_state = h.state();

        h.connected = false;

        if h.first_failure_time.is_none() {
            h.first_failure_time = Some(now);
        }
        h.consecutive_failures = h.consecutive_failures.saturating_add(1);
        h.last_failure_time = Some(now);

        let failure_duration = now.duration_since(h.first_failure_time.unwrap());
        let dead_threshold = Duration::from_secs(DEAD_THRESHOLD_HOURS * 3600);

        if failure_duration >= dead_threshold {
            // Dead: retry once per day.
            h.next_retry_at =
                Some(now + Duration::from_secs(DEAD_RETRY_INTERVAL_HOURS * 3600));

            if old_state != HealthState::Dead {
                tracing::warn!(
                    relay = %relay_url,
                    failures = h.consecutive_failures,
                    "Relay marked dead after 24 h of failures — will retry once per day"
                );
            }
        } else {
            // Degraded: exponential backoff.
            let backoff = Self::backoff_duration(
                h.consecutive_failures,
                self.base_backoff_secs,
                self.max_backoff_secs,
            );
            let new_retry = now + backoff;
            h.next_retry_at = Some(h.next_retry_at.unwrap_or(new_retry).max(new_retry));

            if old_state != HealthState::Degraded {
                tracing::warn!(relay = %relay_url, backoff_secs = backoff.as_secs(), "Relay degraded");
            } else {
                tracing::debug!(
                    relay = %relay_url,
                    failure = h.consecutive_failures,
                    backoff_secs = backoff.as_secs(),
                    "Relay failure"
                );
            }
        }
    }

    /// Record that the relay has disconnected (without a new failure streak).
    /// Use this when a previously-healthy relay drops its connection cleanly.
    pub fn record_disconnect(&self, relay_url: &str) {
        if let Some(mut entry) = self.health.get_mut(relay_url) {
            entry.value_mut().connected = false;
        }
    }

    // ── Queries ───────────────────────────────────────────────────────────────

    /// Returns `true` if a connection attempt should be made now.
    pub fn should_attempt(&self, relay_url: &str) -> bool {
        match self.health.get(relay_url) {
            None => true, // never seen — always try
            Some(entry) => {
                let h = entry.value();
                match h.next_retry_at {
                    None => true,
                    Some(next) => Instant::now() >= next,
                }
            }
        }
    }

    pub fn get_state(&self, relay_url: &str) -> HealthState {
        self.health
            .get(relay_url)
            .map(|e| e.value().state())
            .unwrap_or(HealthState::Disconnected)
    }

    pub fn is_dead(&self, relay_url: &str) -> bool {
        self.get_state(relay_url) == HealthState::Dead
    }

    /// Remaining backoff duration, or `None` if no backoff is active.
    pub fn remaining_backoff(&self, relay_url: &str) -> Option<Duration> {
        let entry = self.health.get(relay_url)?;
        let next = entry.value().next_retry_at?;
        let now = Instant::now();
        if now >= next {
            None
        } else {
            Some(next - now)
        }
    }

    // ── Internal helpers ──────────────────────────────────────────────────────

    /// Exponential backoff: `base * 2^(failures-1)`, capped at `max`.
    pub fn backoff_duration(consecutive_failures: u32, base_secs: u64, max_secs: u64) -> Duration {
        let secs = base_secs
            .saturating_mul(2u64.saturating_pow(consecutive_failures.saturating_sub(1)));
        Duration::from_secs(secs.min(max_secs))
    }
}

/// Convenience constructor returning an `Arc`-wrapped tracker.
pub fn create_health_tracker() -> Arc<RelayHealthTracker> {
    Arc::new(RelayHealthTracker::with_defaults())
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_relay_should_attempt() {
        let t = RelayHealthTracker::with_defaults();
        assert!(t.should_attempt("wss://new.example.com"));
    }

    #[test]
    fn success_clears_failures() {
        let t = RelayHealthTracker::with_defaults();
        let url = "wss://relay.example.com";
        t.record_failure(url);
        t.record_failure(url);
        assert_eq!(t.get_state(url), HealthState::Degraded);
        t.record_success(url);
        // After success the relay is connected but in stability period → Degraded
        // (unless stability period has passed, which it hasn't in a unit test).
        // The important thing is consecutive_failures is 0.
        let h = t.health.get(url).unwrap();
        assert_eq!(h.consecutive_failures, 0);
    }

    #[test]
    fn backoff_increases_exponentially() {
        let base = 5u64;
        let max = 3600u64;
        assert_eq!(RelayHealthTracker::backoff_duration(1, base, max), Duration::from_secs(5));
        assert_eq!(RelayHealthTracker::backoff_duration(2, base, max), Duration::from_secs(10));
        assert_eq!(RelayHealthTracker::backoff_duration(3, base, max), Duration::from_secs(20));
        assert_eq!(RelayHealthTracker::backoff_duration(4, base, max), Duration::from_secs(40));
    }

    #[test]
    fn backoff_capped_at_max() {
        assert_eq!(
            RelayHealthTracker::backoff_duration(30, 5, 3600),
            Duration::from_secs(3600)
        );
    }

    #[test]
    fn failure_blocks_immediate_retry() {
        let t = RelayHealthTracker::with_defaults();
        let url = "wss://relay.example.com";
        t.record_failure(url);
        assert!(!t.should_attempt(url));
        assert!(t.remaining_backoff(url).is_some());
    }

    #[test]
    fn degraded_state_after_failure() {
        let t = RelayHealthTracker::with_defaults();
        let url = "wss://relay.example.com";
        t.record_failure(url);
        assert_eq!(t.get_state(url), HealthState::Degraded);
        assert!(!t.is_dead(url));
    }

    #[test]
    fn rejected_state_after_rejection() {
        let t = RelayHealthTracker::with_defaults();
        let url = "wss://auth.example.com";
        t.record_rejection(url);
        assert_eq!(t.get_state(url), HealthState::Rejected);
        // Should not be retried immediately.
        assert!(!t.should_attempt(url));
        assert!(t.remaining_backoff(url).is_some());
    }

    #[test]
    fn success_clears_rejected_flag() {
        let t = RelayHealthTracker::with_defaults();
        let url = "wss://auth.example.com";
        t.record_rejection(url);
        assert_eq!(t.get_state(url), HealthState::Rejected);
        t.record_success(url);
        let h = t.health.get(url).unwrap();
        assert!(!h.rejected);
    }

    #[test]
    fn rejected_takes_priority_over_failure_streak() {
        let t = RelayHealthTracker::with_defaults();
        let url = "wss://auth.example.com";
        // Simulate: relay was degraded, then we detected a rejection.
        t.record_failure(url);
        t.record_rejection(url);
        assert_eq!(t.get_state(url), HealthState::Rejected);
    }
}
