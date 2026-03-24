use anyhow::Result;
use tokio::signal;
use tracing::info;
use tracing_subscriber::{EnvFilter, FmtSubscriber};

use ngit_index::{config::Config, http, nostr};

#[tokio::main]
async fn main() -> Result<()> {
    // Load configuration (priority: CLI flags > env vars > .env file > defaults)
    let config = Config::load()?;

    // Initialise tracing
    let subscriber = FmtSubscriber::builder()
        .with_env_filter(EnvFilter::new(&config.log_level))
        .finish();
    tracing::subscriber::set_global_default(subscriber)?;

    info!("Starting ngit-index v{}", env!("CARGO_PKG_VERSION"));
    info!("Log level: {}", config.log_level);
    info!("Database backend: {}", config.database_backend);
    if config.database_backend != ngit_index::config::DatabaseBackend::Memory {
        info!("Relay data path: {}", config.relay_data_path);
    }
    info!("Bind address: {}", config.bind_address);

    // Create the relay (write policy: kinds 30617 and 10317 only)
    let relay_with_db = nostr::builder::create_relay(&config).await?;
    info!("Relay created — accepting kinds 30617 (repository announcements) and 10317 (user GRASP lists)");

    // Run HTTP/WebSocket server until shutdown
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate())?;

        tokio::select! {
            result = http::run_server(config, relay_with_db.relay) => {
                result?;
            }
            _ = signal::ctrl_c() => {
                info!("Received SIGINT, shutting down...");
            }
            _ = sigterm.recv() => {
                info!("Received SIGTERM, shutting down...");
            }
        }
    }

    #[cfg(not(unix))]
    {
        tokio::select! {
            result = http::run_server(config, relay_with_db.relay) => {
                result?;
            }
            _ = signal::ctrl_c() => {
                info!("Received Ctrl+C, shutting down...");
            }
        }
    }

    info!("ngit-index stopped");
    Ok(())
}
