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

/// ngit-index: Nostr relay indexing Git repositories from across the network
#[derive(Debug, Clone, Parser)]
#[command(
    name = "ngit-index",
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

    /// NIP-11 relay name
    #[arg(long, env = "RELAY_NAME", default_value = "ngit-index")]
    pub relay_name: String,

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

    /// Maximum concurrent WebSocket connections
    #[arg(long, env = "MAX_CONNECTIONS", default_value = "1000")]
    pub max_connections: u32,

    /// Log level (trace, debug, info, warn, error)
    #[arg(long, env = "LOG_LEVEL", default_value = "info")]
    pub log_level: String,
}

impl Config {
    pub fn load() -> Result<Self> {
        // Load .env file if present (ignore errors — file may not exist)
        let _ = dotenvy::dotenv();
        Ok(Self::parse())
    }
}
