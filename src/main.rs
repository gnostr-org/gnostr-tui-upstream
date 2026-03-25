use std::sync::Arc;

use anyhow::Result;
use tokio::signal;
use tokio::sync::{broadcast, Mutex};
use tracing::info;
use tracing_subscriber::{EnvFilter, FmtSubscriber};

use ngit_indexer::{
    config::Config,
    http,
    nostr,
    sync::{SyncManager, run_reconnect_timer},
};

#[tokio::main]
async fn main() -> Result<()> {
    // Load configuration (priority: CLI flags > env vars > .env file > defaults)
    let config = Config::load()?;

    // Initialise tracing
    let subscriber = FmtSubscriber::builder()
        .with_env_filter(EnvFilter::new(&config.log_level))
        .finish();
    tracing::subscriber::set_global_default(subscriber)?;

    info!("Starting ngit-indexer v{}", env!("CARGO_PKG_VERSION"));
    info!("Log level: {}", config.log_level);
    info!("Database backend: {}", config.database_backend);
    if config.database_backend != ngit_indexer::config::DatabaseBackend::Memory {
        info!("Relay data path: {}", config.relay_data_path);
    }
    info!("Bind address: {}", config.bind_address);

    // Create the relay (write policy: kinds 30617 and 10317 only)
    let relay_with_db = nostr::builder::create_relay(&config).await?;
    info!("Relay created — accepting kinds 30617 (repository announcements) and 10317 (user GRASP lists)");

    // Shutdown broadcast channel shared by all background tasks
    let (shutdown_tx, _) = broadcast::channel::<()>(1);

    // Spawn sync agent unless disabled
    let sync_manager_for_http = if !config.sync_disabled {
        let manager = Arc::new(Mutex::new(SyncManager::new(
            relay_with_db.database.clone(),
            relay_with_db.relay.clone(),
            &config,
        )));

        let bootstrap = config.bootstrap_relay.clone();
        let bind_addr = config.bind_address.clone();

        // Main sync loop
        let manager_clone = manager.clone();
        let shutdown_rx1 = shutdown_tx.subscribe();
        tokio::spawn(async move {
            SyncManager::run(manager_clone, bind_addr, bootstrap, shutdown_rx1).await;
        });

        // Reconnect timer
        let manager_clone2 = manager.clone();
        let shutdown_rx2 = shutdown_tx.subscribe();
        tokio::spawn(async move {
            run_reconnect_timer(manager_clone2, shutdown_rx2).await;
        });

        info!("Sync agent started");
        Some(manager)
    } else {
        info!("Sync agent disabled (SYNC_DISABLED=true)");
        None
    };

    // Run HTTP/WebSocket server until shutdown
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate())?;

        tokio::select! {
            result = http::run_server(config, relay_with_db.relay, sync_manager_for_http) => {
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
            result = http::run_server(config, relay_with_db.relay, sync_manager_for_http) => {
                result?;
            }
            _ = signal::ctrl_c() => {
                info!("Received Ctrl+C, shutting down...");
            }
        }
    }

    // Signal background tasks to stop
    let _ = shutdown_tx.send(());

    info!("ngit-indexer stopped");
    Ok(())
}
