use anyhow::Result;
use clap::{Parser, ValueEnum};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DatabaseBackend {
    Memory,
    Lmdb,
}

impl std::fmt::Display for DatabaseBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Memory => write!(f, "memory"),
            Self::Lmdb => write!(f, "lmdb"),
        }
    }
}

/// ngit-indexer: Nostr relay indexing Git repositories from across the network
#[derive(Debug, Clone, Parser)]
#[command(
    name = "ngit-indexer",
    about = "Nostr relay indexing Git repository announcements"
)]
pub struct Config {
    /// Address to bind the HTTP/WebSocket server on
    #[arg(long, env = "BIND_ADDRESS", default_value = "0.0.0.0:3000")]
    pub bind_address: String,

    /// Directory for LMDB relay database (ignored for memory backend)
    #[arg(long, env = "RELAY_DATA_PATH", default_value = "./data/relay")]
    pub relay_data_path: String,

    /// Database backend
    #[arg(long, env = "DATABASE_BACKEND", default_value = "lmdb")]
    pub database_backend: DatabaseBackend,

    /// Domain this relay is hosted on (used to build the default NIP-11 relay name,
    /// e.g. "example.com" → "example.com git nostr indexer")
    #[arg(long, env = "RELAY_DOMAIN")]
    pub relay_domain: Option<String>,

    /// NIP-11 relay name (overrides the domain-derived default)
    #[arg(long, env = "RELAY_NAME")]
    pub relay_name: Option<String>,

    /// NIP-11 relay description
    #[arg(
        long,
        env = "RELAY_DESCRIPTION",
        default_value = "A Nostr relay indexing Git repository announcements (kind 30617) and User GRASP Lists (kind 10317) from across the network"
    )]
    pub relay_description: String,

    /// NIP-11 operator pubkey (hex or npub)
    #[arg(long, env = "RELAY_PUBKEY", default_value = "")]
    pub relay_pubkey: String,

    /// NIP-11 operator contact
    #[arg(long, env = "RELAY_CONTACT", default_value = "")]
    pub relay_contact: String,

    /// Maximum concurrent WebSocket connections (default: unlimited, defers to OS/infrastructure limits)
    #[arg(long, env = "MAX_CONNECTIONS")]
    pub max_connections: Option<u32>,

    /// Log level (trace, debug, info, warn, error)
    #[arg(long, env = "LOG_LEVEL", default_value = "info")]
    pub log_level: String,

    /// Bootstrap relay URL for initial historical sync (e.g. wss://relay.damus.io)
    #[arg(long, env = "BOOTSTRAP_RELAY")]
    pub bootstrap_relay: Option<String>,

    /// Comma-separated list of relay URLs to never sync from
    /// (e.g. "wss://spam.example.com,wss://bad.relay.net")
    #[arg(long, env = "RELAY_BLACKLIST", default_value = "")]
    pub relay_blacklist: String,

    /// Disable the background sync agent (relay still accepts events normally)
    #[arg(long, env = "SYNC_DISABLED", default_value = "false")]
    pub sync_disabled: bool,
}

impl Config {
    pub fn load() -> Result<Self> {
        // Load .env file if present (ignore errors — file may not exist)
        let _ = dotenvy::dotenv();
        Ok(Self::parse())
    }

    /// Returns the effective NIP-11 relay name.
    ///
    /// Priority: explicit `--relay-name` / `RELAY_NAME` > domain-derived name > bare fallback.
    pub fn effective_relay_name(&self) -> String {
        if let Some(name) = &self.relay_name {
            return name.clone();
        }
        match &self.relay_domain {
            Some(domain) => format!("{} git nostr indexer", domain),
            None => "git nostr indexer".to_string(),
        }
    }

    /// Parse the relay blacklist into a set of normalised URLs.
    pub fn blacklisted_relays(&self) -> std::collections::HashSet<String> {
        self.relay_blacklist
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_lowercase())
            .collect()
    }
}
