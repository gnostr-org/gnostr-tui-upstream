/// Nostr Relay Builder
///
/// Configures a LocalRelay that only accepts:
/// - Kind 30617 (Repository Announcement, NIP-34)
/// - Kind 10317 (User GRASP List)
///
/// All other event kinds are rejected. This keeps the relay focused as a
/// discovery index rather than a general-purpose relay.
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use nostr_lmdb::NostrLMDB;
use nostr_relay_builder::prelude::*;

use crate::config::{Config, DatabaseBackend};

/// Type alias for the shared database used by the relay
pub type SharedDatabase = Arc<dyn NostrDatabase>;

/// Write policy that only admits kind 30617 and kind 10317 events.
///
/// Kind 30617 — Repository Announcement (NIP-34): core index content.
/// Kind 10317 — User GRASP List: reveals which relays a user's repos live on,
///              enabling the sync agent to discover new repository relays.
#[derive(Clone, Debug)]
pub struct IndexWritePolicy;

impl WritePolicy for IndexWritePolicy {
    fn admit_event<'a>(
        &'a self,
        event: &'a Event,
        _addr: &'a SocketAddr,
    ) -> BoxedFuture<'a, PolicyResult> {
        Box::pin(async move {
            match event.kind {
                Kind::GitRepoAnnouncement => {
                    tracing::debug!(
                        event_id = %event.id.to_hex(),
                        author = %event.pubkey.to_hex(),
                        "Accepted kind 30617 repository announcement"
                    );
                    PolicyResult::Accept
                }
                k if k == Kind::from(10317u16) => {
                    tracing::debug!(
                        event_id = %event.id.to_hex(),
                        author = %event.pubkey.to_hex(),
                        "Accepted kind 10317 user GRASP list"
                    );
                    PolicyResult::Accept
                }
                _ => {
                    tracing::debug!(
                        event_id = %event.id.to_hex(),
                        kind = event.kind.as_u16(),
                        "Rejected event: only kinds 30617 and 10317 are accepted"
                    );
                    PolicyResult::Reject(format!(
                        "this relay only accepts kind 30617 (repository announcements) and kind 10317 (user GRASP lists), got kind {}",
                        event.kind.as_u16()
                    ))
                }
            }
        })
    }
}

/// Result of creating a relay — includes the relay and database handle
pub struct RelayWithDatabase {
    pub relay: LocalRelay,
    pub database: SharedDatabase,
}

/// Create a configured LocalRelay that indexes repository announcements
pub async fn create_relay(config: &Config) -> Result<RelayWithDatabase> {
    tracing::info!("Configuring ngit-index relay...");

    let database: SharedDatabase = match config.database_backend {
        DatabaseBackend::Memory => {
            tracing::info!("Using in-memory database (no persistence)");
            Arc::new(MemoryDatabase::with_opts(MemoryDatabaseOptions {
                events: true,
                max_events: Some(1_000_000),
            }))
        }
        DatabaseBackend::Lmdb => {
            let db_path = Path::new(&config.relay_data_path);
            tracing::info!("Using LMDB backend at: {}", db_path.display());
            std::fs::create_dir_all(db_path).map_err(|e| {
                anyhow::anyhow!(
                    "Failed to create LMDB directory {}: {}",
                    db_path.display(),
                    e
                )
            })?;
            Arc::new(NostrLMDB::open(db_path).map_err(|e| {
                anyhow::anyhow!(
                    "Failed to open LMDB database at {}: {}",
                    db_path.display(),
                    e
                )
            })?)
        }
    };

    let builder = RelayBuilder::default()
        .database(database.clone())
        .write_policy(IndexWritePolicy)
        .rate_limit(RateLimit {
            max_reqs: 500,
            notes_per_minute: 60,
        })
        .max_connections(config.max_connections as usize);

    let relay = LocalRelay::new(builder);

    tracing::info!("Relay configured: accepting kinds 30617 and 10317 only");

    Ok(RelayWithDatabase { relay, database })
}
