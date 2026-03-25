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
///
/// When `domain` is set, kind 30617 announcements that list the indexer's own
/// domain in their `relays` tag are rejected — this relay is a discovery index,
/// not a GRASP relay, so listing it as one is incorrect.
#[derive(Clone, Debug)]
pub struct IndexWritePolicy {
    /// The domain this indexer is hosted on, used to reject announcements that
    /// mistakenly list it as a GRASP relay. `None` disables the check.
    pub domain: Option<String>,
}

/// Validate the format of a kind 30617 repository announcement per NIP-34.
///
/// Returns `Ok(())` if the event is well-formed, or `Err(reason)` describing
/// the first formatting violation found.
pub fn validate_announcement_format(event: &Event) -> Result<(), String> {
    // Must have a 'd' tag (identifier)
    let has_identifier = event.tags.iter().any(|t| t.kind() == TagKind::d());
    if !has_identifier {
        return Err("missing required 'd' tag (identifier)".to_string());
    }

    // NIP-34: clone URLs belong in a single 'clone' tag with multiple values,
    // not spread across multiple 'clone' tags.
    let clone_tag_count = event
        .tags
        .iter()
        .filter(|t| matches!(t.kind(), TagKind::Clone))
        .count();
    if clone_tag_count > 1 {
        return Err(format!(
            "multiple 'clone' tags found ({}); correct format is a single 'clone' tag with multiple values",
            clone_tag_count
        ));
    }

    // NIP-34: relay URLs belong in a single 'relays' tag with multiple values,
    // not spread across multiple 'relays' tags.
    let relays_tag_count = event
        .tags
        .iter()
        .filter(|t| matches!(t.kind(), TagKind::Relays))
        .count();
    if relays_tag_count > 1 {
        return Err(format!(
            "multiple 'relays' tags found ({}); correct format is a single 'relays' tag with multiple values",
            relays_tag_count
        ));
    }

    Ok(())
}

/// Check whether a kind 30617 event lists `domain` as a GRASP server — i.e. the
/// domain appears in **both** the `clone` tag and the `relays` tag, which is the
/// GRASP-01 signal that the announcement is hosted on that service.
///
/// Uses the same trailing-slash-tolerant substring match as ngit-grasp's
/// `RepositoryAnnouncement::lists_service`.
pub fn announcement_lists_as_grasp_server(event: &Event, domain: &str) -> bool {
    let domain_trimmed = domain.trim_end_matches('/');

    let in_clone = event
        .tags
        .iter()
        .filter(|t| matches!(t.kind(), TagKind::Clone))
        .flat_map(|t| t.clone().to_vec().into_iter().skip(1))
        .any(|url| url.trim_end_matches('/').contains(domain_trimmed));

    let in_relays = event
        .tags
        .iter()
        .filter(|t| matches!(t.kind(), TagKind::Relays))
        .flat_map(|t| t.clone().to_vec().into_iter().skip(1))
        .any(|url| url.trim_end_matches('/').contains(domain_trimmed));

    in_clone && in_relays
}

impl WritePolicy for IndexWritePolicy {
    fn admit_event<'a>(
        &'a self,
        event: &'a Event,
        _addr: &'a SocketAddr,
    ) -> BoxedFuture<'a, PolicyResult> {
        Box::pin(async move {
            match event.kind {
                Kind::GitRepoAnnouncement => {
                    // Reject announcements that list this indexer as a GRASP server
                    // (domain present in both 'clone' and 'relays' tags). This relay
                    // is a discovery index, not a GRASP server — the announcement
                    // would mislead clients into treating it as one.
                    if let Some(domain) = &self.domain {
                        if announcement_lists_as_grasp_server(event, domain) {
                            tracing::debug!(
                                event_id = %event.id.to_hex(),
                                author = %event.pubkey.to_hex(),
                                domain = %domain,
                                "Rejected kind 30617 announcement: lists indexer as a GRASP server"
                            );
                            return PolicyResult::Reject(format!(
                                "invalid repository announcement: '{}' is a git nostr indexer, not a GRASP server — remove it from the 'clone' and 'relays' tags",
                                domain
                            ));
                        }
                    }

                    match validate_announcement_format(event) {
                        Ok(()) => {
                            tracing::debug!(
                                event_id = %event.id.to_hex(),
                                author = %event.pubkey.to_hex(),
                                "Accepted kind 30617 repository announcement"
                            );
                            PolicyResult::Accept
                        }
                        Err(reason) => {
                            tracing::debug!(
                                event_id = %event.id.to_hex(),
                                author = %event.pubkey.to_hex(),
                                reason = %reason,
                                "Rejected kind 30617 announcement: format validation failed"
                            );
                            PolicyResult::Reject(format!(
                                "invalid repository announcement: {}",
                                reason
                            ))
                        }
                    }
                }
                k if k == Kind::from(10317u16) => {
                    tracing::debug!(
                        event_id = %event.id.to_hex(),
                        author = %event.pubkey.to_hex(),
                        "Accepted kind 10317 user GRASP list"
                    );
                    PolicyResult::Accept
                }
                Kind::EventDeletion => {
                    // NIP-09 deletion requests are accepted so they can be stored
                    // and used to suppress re-acceptance of deleted announcements.
                    // The sync agent applies the actual deletion logic when it
                    // receives these from external relays.
                    tracing::debug!(
                        event_id = %event.id.to_hex(),
                        author = %event.pubkey.to_hex(),
                        "Accepted kind 5 deletion request"
                    );
                    PolicyResult::Accept
                }
                _ => {
                    tracing::debug!(
                        event_id = %event.id.to_hex(),
                        kind = event.kind.as_u16(),
                        "Rejected event: only kinds 30617, 10317, and 5 are accepted"
                    );
                    PolicyResult::Reject(format!(
                        "this relay only accepts kind 30617 (repository announcements), kind 10317 (user GRASP lists), and kind 5 (deletion requests), got kind {}",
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
    tracing::info!("Configuring ngit-indexer relay...");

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

    let mut builder = RelayBuilder::default()
        .database(database.clone())
        .write_policy(IndexWritePolicy {
            domain: config.relay_domain.clone(),
        })
        .rate_limit(RateLimit {
            max_reqs: 500,
            notes_per_minute: 60,
        });

    if let Some(max) = config.max_connections {
        builder = builder.max_connections(max as usize);
    }

    let relay = LocalRelay::new(builder);

    tracing::info!("Relay configured: accepting kinds 30617 and 10317 only");

    Ok(RelayWithDatabase { relay, database })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr_relay_builder::prelude::{EventBuilder, Keys, Tag};

    fn make_keys() -> Keys {
        Keys::generate()
    }

    fn announcement_event(keys: &Keys, tags: Vec<Tag>) -> Event {
        EventBuilder::new(Kind::GitRepoAnnouncement, "test repo")
            .tags(tags)
            .sign_with_keys(keys)
            .unwrap()
    }

    fn d_tag(id: &str) -> Tag {
        Tag::custom(TagKind::d(), vec![id.to_string()])
    }

    fn clone_tag(urls: Vec<&str>) -> Tag {
        Tag::custom(TagKind::Clone, urls.iter().map(|s| s.to_string()))
    }

    fn relays_tag(urls: Vec<&str>) -> Tag {
        Tag::custom(TagKind::Relays, urls.iter().map(|s| s.to_string()))
    }

    // --- validate_announcement_format tests ---

    #[test]
    fn valid_announcement_accepted() {
        let keys = make_keys();
        let event = announcement_event(
            &keys,
            vec![
                d_tag("my-repo"),
                clone_tag(vec!["https://example.com/user/my-repo.git"]),
                relays_tag(vec!["wss://example.com"]),
            ],
        );
        assert!(validate_announcement_format(&event).is_ok());
    }

    #[test]
    fn missing_d_tag_rejected() {
        let keys = make_keys();
        let event = announcement_event(
            &keys,
            vec![clone_tag(vec!["https://example.com/user/my-repo.git"])],
        );
        let err = validate_announcement_format(&event).unwrap_err();
        assert!(err.contains("'d' tag"), "unexpected error: {}", err);
    }

    #[test]
    fn multiple_clone_tags_rejected() {
        let keys = make_keys();
        let event = announcement_event(
            &keys,
            vec![
                d_tag("my-repo"),
                clone_tag(vec!["https://example.com/user/my-repo.git"]),
                clone_tag(vec!["https://mirror.example.com/user/my-repo.git"]),
            ],
        );
        let err = validate_announcement_format(&event).unwrap_err();
        assert!(err.contains("'clone' tag"), "unexpected error: {}", err);
    }

    #[test]
    fn multiple_relays_tags_rejected() {
        let keys = make_keys();
        let event = announcement_event(
            &keys,
            vec![
                d_tag("my-repo"),
                clone_tag(vec!["https://example.com/user/my-repo.git"]),
                relays_tag(vec!["wss://relay1.example.com"]),
                relays_tag(vec!["wss://relay2.example.com"]),
            ],
        );
        let err = validate_announcement_format(&event).unwrap_err();
        assert!(err.contains("'relays' tag"), "unexpected error: {}", err);
    }

    #[test]
    fn multiple_clone_urls_in_single_tag_accepted() {
        let keys = make_keys();
        let event = announcement_event(
            &keys,
            vec![
                d_tag("my-repo"),
                clone_tag(vec![
                    "https://example.com/user/my-repo.git",
                    "https://mirror.example.com/user/my-repo.git",
                ]),
                relays_tag(vec!["wss://relay1.example.com", "wss://relay2.example.com"]),
            ],
        );
        assert!(validate_announcement_format(&event).is_ok());
    }

    // --- announcement_lists_as_grasp_server tests ---

    #[test]
    fn domain_in_both_clone_and_relays_detected_as_grasp_server() {
        let keys = make_keys();
        let event = announcement_event(
            &keys,
            vec![
                d_tag("my-repo"),
                clone_tag(vec!["https://index.example.com/user/my-repo.git"]),
                relays_tag(vec!["wss://index.example.com"]),
            ],
        );
        assert!(announcement_lists_as_grasp_server(&event, "index.example.com"));
    }

    #[test]
    fn domain_in_relays_only_not_detected_as_grasp_server() {
        let keys = make_keys();
        let event = announcement_event(
            &keys,
            vec![
                d_tag("my-repo"),
                clone_tag(vec!["https://grasp.example.com/user/my-repo.git"]),
                relays_tag(vec!["wss://index.example.com", "wss://grasp.example.com"]),
            ],
        );
        assert!(!announcement_lists_as_grasp_server(&event, "index.example.com"));
    }

    #[test]
    fn domain_in_clone_only_not_detected_as_grasp_server() {
        let keys = make_keys();
        let event = announcement_event(
            &keys,
            vec![
                d_tag("my-repo"),
                clone_tag(vec!["https://index.example.com/user/my-repo.git"]),
                relays_tag(vec!["wss://grasp.example.com"]),
            ],
        );
        assert!(!announcement_lists_as_grasp_server(&event, "index.example.com"));
    }

    #[test]
    fn domain_in_neither_not_detected_as_grasp_server() {
        let keys = make_keys();
        let event = announcement_event(
            &keys,
            vec![
                d_tag("my-repo"),
                clone_tag(vec!["https://grasp.example.com/user/my-repo.git"]),
                relays_tag(vec!["wss://grasp.example.com"]),
            ],
        );
        assert!(!announcement_lists_as_grasp_server(&event, "index.example.com"));
    }

    #[test]
    fn grasp_server_check_tolerates_trailing_slash_in_urls() {
        let keys = make_keys();
        let event = announcement_event(
            &keys,
            vec![
                d_tag("my-repo"),
                clone_tag(vec!["https://index.example.com/user/my-repo.git/"]),
                relays_tag(vec!["wss://index.example.com/"]),
            ],
        );
        assert!(announcement_lists_as_grasp_server(&event, "index.example.com"));
    }

    #[test]
    fn grasp_server_check_tolerates_trailing_slash_in_domain() {
        let keys = make_keys();
        let event = announcement_event(
            &keys,
            vec![
                d_tag("my-repo"),
                clone_tag(vec!["https://index.example.com/user/my-repo.git"]),
                relays_tag(vec!["wss://index.example.com"]),
            ],
        );
        assert!(announcement_lists_as_grasp_server(&event, "index.example.com/"));
    }

    // --- IndexWritePolicy domain-rejection integration tests ---

    #[tokio::test]
    async fn policy_rejects_announcement_listing_indexer_as_grasp_server() {
        use std::net::SocketAddr;
        let keys = make_keys();
        let event = announcement_event(
            &keys,
            vec![
                d_tag("my-repo"),
                clone_tag(vec!["https://index.example.com/user/my-repo.git"]),
                relays_tag(vec!["wss://index.example.com"]),
            ],
        );
        let policy = IndexWritePolicy {
            domain: Some("index.example.com".to_string()),
        };
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let result = policy.admit_event(&event, &addr).await;
        assert!(
            matches!(result, PolicyResult::Reject(ref r) if r.contains("GRASP server")),
            "expected rejection mentioning GRASP server"
        );
    }

    #[tokio::test]
    async fn policy_accepts_announcement_listing_indexer_in_relays_only() {
        use std::net::SocketAddr;
        let keys = make_keys();
        // Listing the indexer as a relay (but not in clone) is fine
        let event = announcement_event(
            &keys,
            vec![
                d_tag("my-repo"),
                clone_tag(vec!["https://grasp.example.com/user/my-repo.git"]),
                relays_tag(vec!["wss://index.example.com", "wss://grasp.example.com"]),
            ],
        );
        let policy = IndexWritePolicy {
            domain: Some("index.example.com".to_string()),
        };
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let result = policy.admit_event(&event, &addr).await;
        assert!(matches!(result, PolicyResult::Accept), "expected Accept");
    }

    #[tokio::test]
    async fn policy_accepts_announcement_not_listing_indexer() {
        use std::net::SocketAddr;
        let keys = make_keys();
        let event = announcement_event(
            &keys,
            vec![
                d_tag("my-repo"),
                clone_tag(vec!["https://grasp.example.com/user/my-repo.git"]),
                relays_tag(vec!["wss://grasp.example.com"]),
            ],
        );
        let policy = IndexWritePolicy {
            domain: Some("index.example.com".to_string()),
        };
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let result = policy.admit_event(&event, &addr).await;
        assert!(matches!(result, PolicyResult::Accept), "expected Accept");
    }

    #[tokio::test]
    async fn policy_without_domain_accepts_grasp_server_listing() {
        use std::net::SocketAddr;
        let keys = make_keys();
        // No domain configured — check is skipped entirely
        let event = announcement_event(
            &keys,
            vec![
                d_tag("my-repo"),
                clone_tag(vec!["https://anything.example.com/user/my-repo.git"]),
                relays_tag(vec!["wss://anything.example.com"]),
            ],
        );
        let policy = IndexWritePolicy { domain: None };
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let result = policy.admit_event(&event, &addr).await;
        assert!(
            matches!(result, PolicyResult::Accept),
            "expected Accept when no domain configured"
        );
    }
}
