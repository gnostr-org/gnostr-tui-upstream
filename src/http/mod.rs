/// HTTP Server Module
///
/// Serves both WebSocket (Nostr relay) and NIP-11 relay information document.
/// WebSocket connections are upgraded and handed off to the LocalRelay.
/// HTTP GET requests with `Accept: application/nostr+json` receive NIP-11 info.
/// All other HTTP requests receive a plain text description of the relay.
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;

use base64::Engine;
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::header::{CONNECTION, SEC_WEBSOCKET_ACCEPT, UPGRADE};
use hyper::server::conn::http1;
use hyper::service::Service;
use hyper::{Method, Request, Response};
use hyper_util::rt::TokioIo;
use nostr_relay_builder::LocalRelay;
use nostr_sdk::hashes::sha1::Hash as Sha1Hash;
use nostr_sdk::hashes::{Hash, HashEngine};
use tokio::net::TcpListener;

use crate::config::Config;
use crate::sync::{health::HealthState, RelayStats, SyncManager, SyncStatus, status_sort_key};

/// CORS headers
const CORS_ALLOW_ORIGIN: &str = "*";
const CORS_ALLOW_METHODS: &str = "GET";
const CORS_ALLOW_HEADERS: &str = "Content-Type, Accept";

/// Add CORS headers to a response builder
fn add_cors_headers(builder: hyper::http::response::Builder) -> hyper::http::response::Builder {
    builder
        .header("Access-Control-Allow-Origin", CORS_ALLOW_ORIGIN)
        .header("Access-Control-Allow-Methods", CORS_ALLOW_METHODS)
        .header("Access-Control-Allow-Headers", CORS_ALLOW_HEADERS)
}

/// Build a NIP-11 relay information document
fn nip11_response(config: &Config) -> serde_json::Value {
    let mut doc = serde_json::json!({
        "name": config.effective_relay_name(),
        "description": config.relay_description,
        "supported_nips": [1, 11, 77],
        "software": "https://gitworkshop.dev/danconwaydev.com/ngit-indexer",
        "version": env!("CARGO_PKG_VERSION"),
        "limitation": {
            "payment_required": false,
            "auth_required": false,
        },
        "relay_countries": [],
        "tags": ["git", "nostr", "index"],
    });

    if !config.relay_pubkey.is_empty() {
        doc["pubkey"] = serde_json::Value::String(config.relay_pubkey.clone());
    }
    if !config.relay_contact.is_empty() {
        doc["contact"] = serde_json::Value::String(config.relay_contact.clone());
    }

    doc
}

/// Render the sync status badge for a relay.
fn status_badge(status: SyncStatus, health: HealthState) -> String {
    match status {
        SyncStatus::Live => r#"<span style="color:#3fb950">live</span>"#.to_string(),
        SyncStatus::HistoricSync => r#"<span style="color:#58a6ff">syncing</span>"#.to_string(),
        SyncStatus::Connecting => r#"<span style="color:#e3b341">connecting</span>"#.to_string(),
        SyncStatus::Disconnected => match health {
            HealthState::Degraded => r#"<span style="color:#e3b341">degraded</span>"#.to_string(),
            HealthState::Rejected => r#"<span style="color:#bc8cff">rejected</span>"#.to_string(),
            HealthState::Dead => r#"<span style="color:#6e7681">dead</span>"#.to_string(),
            _ => r#"<span style="color:#f85149">disconnected</span>"#.to_string(),
        },
    }
}

/// Human-readable label for a status group heading.
fn group_label(sort_key: u8) -> &'static str {
    match sort_key {
        0 => "Live",
        1 => "Syncing (historic)",
        2 => "Connecting",
        3 => "Disconnected",
        4 => "Degraded (backoff)",
        5 => "Rejected (auth / policy)",
        6 => "Dead",
        _ => "Unknown",
    }
}

/// Accent colour for a status group heading.
fn group_color(sort_key: u8) -> &'static str {
    match sort_key {
        0 => "#3fb950",
        1 => "#58a6ff",
        2 => "#e3b341",
        3 => "#8b949e",
        4 => "#e3b341",
        5 => "#bc8cff",
        6 => "#6e7681",
        _ => "#8b949e",
    }
}

/// Build the HTML landing page
fn landing_page_html(config: &Config, relay_stats: &[RelayStats]) -> String {
    // Overall totals across all relays (may double-count events seen on multiple relays).
    let total_announcements: u32 = relay_stats.iter().map(|r| r.announcements).sum();
    let total_grasp: u32 = relay_stats.iter().map(|r| r.grasp_lists).sum();
    let total_deletions: u32 = relay_stats.iter().map(|r| r.deletions).sum();
    let total_relays = relay_stats.len();

    let breakdown_section = if total_relays > 0 {
        format!(
            r#"<table>
      <tr><th>Indexed kinds</th><td>
        <code>30617</code> repository announcements &amp;
        <code>10317</code> user GRASP lists
      </td></tr>
      <tr><th>Repo announcements (30617)</th><td>{total_announcements}</td></tr>
      <tr><th>GRASP lists (10317)</th><td>{total_grasp}</td></tr>
      <tr><th>Deletion requests (5, tagged 30617)</th><td>{total_deletions} <span style="color:#6e7681;font-size:0.85rem">— kind 5 events with a <code>#k</code> tag referencing kind 30617</span></td></tr>
      <tr><th>Relays tracked</th><td>{total_relays}</td></tr>
    </table>"#,
            total_announcements = total_announcements,
            total_grasp = total_grasp,
            total_deletions = total_deletions,
            total_relays = total_relays,
        )
    } else {
        r#"<table>
      <tr><th>Indexed kinds</th><td>
        <code>30617</code> repository announcements &amp;
        <code>10317</code> user GRASP lists
      </td></tr>
    </table>"#.to_string()
    };

    let relay_sections = if relay_stats.is_empty() {
        String::from(r#"<p style="color:#6e7681;font-style:italic">sync disabled or no relays discovered yet</p>"#)
    } else {
        // Group relays by their sort key (status group).
        let mut groups: Vec<(u8, Vec<&RelayStats>)> = Vec::new();
        for r in relay_stats {
            let key = status_sort_key(r.status, r.health);
            if let Some(last) = groups.last_mut() {
                if last.0 == key {
                    last.1.push(r);
                    continue;
                }
            }
            groups.push((key, vec![r]));
        }

        groups
            .iter()
            .map(|(key, relays)| {
                let label = group_label(*key);
                let color = group_color(*key);
                let count = relays.len();
                // Rejected and Dead groups are collapsed by default.
                let open_attr = if *key >= 5 { "" } else { " open" };

                let rows = relays
                    .iter()
                    .map(|r| {
                        format!(
                            "<tr><td><code style=\"font-size:0.8rem\">{url}</code></td><td>{status}</td><td>{ann}</td><td>{grasp}</td><td>{del}</td></tr>",
                            url    = r.url,
                            status = status_badge(r.status, r.health),
                            ann    = r.announcements,
                            grasp  = r.grasp_lists,
                            del    = r.deletions,
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");

                format!(
                    r#"<details{open_attr}>
  <summary style="cursor:pointer;list-style:none;display:flex;align-items:center;gap:0.5rem;padding:0.4rem 0;user-select:none;">
    <span style="color:{color};font-weight:600">{label}</span>
    <span style="color:#6e7681;font-size:0.85rem">({count})</span>
  </summary>
  <table>
    <thead>
      <tr>
        <th>Relay</th>
        <th>Status</th>
        <th>Announcements (30617)</th>
        <th>GRASP lists (10317)</th>
        <th>Deletion requests (5, tagged 30617)</th>
      </tr>
    </thead>
    <tbody>
      {rows}
    </tbody>
  </table>
</details>"#,
                    open_attr = open_attr,
                    color = color,
                    label = label,
                    count = count,
                    rows = rows,
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>{name}</title>
  <style>
    *, *::before, *::after {{ box-sizing: border-box; }}
    body {{
      font-family: system-ui, sans-serif;
      background: #0d1117;
      color: #e6edf3;
      margin: 0;
      display: flex;
      justify-content: center;
      align-items: flex-start;
      min-height: 100vh;
      padding: 2rem;
    }}
    main {{
      max-width: 900px;
      width: 100%;
    }}
    h1 {{ font-size: 1.75rem; margin: 0 0 0.5rem; }}
    h2 {{ font-size: 1.1rem; margin: 1.5rem 0 0.5rem; color: #8b949e; font-weight: 500; }}
    p  {{ color: #8b949e; margin: 0 0 1.5rem; line-height: 1.6; }}
    table {{
      width: 100%;
      border-collapse: collapse;
      font-size: 0.9rem;
      margin-bottom: 1rem;
    }}
    th, td {{
      text-align: left;
      padding: 0.5rem 0.75rem;
      border-bottom: 1px solid #21262d;
    }}
    th {{ color: #8b949e; font-weight: 500; }}
    code {{
      background: #161b22;
      border: 1px solid #21262d;
      border-radius: 4px;
      padding: 0.15rem 0.4rem;
      font-size: 0.85rem;
    }}
    details {{
      border-top: 1px solid #21262d;
      padding: 0.25rem 0;
      margin-bottom: 0.25rem;
    }}
    details[open] summary {{
      margin-bottom: 0.5rem;
    }}
    .hint {{ font-size: 0.8rem; color: #6e7681; }}
  </style>
</head>
<body>
  <main>
    <h1>{name}</h1>
    <p>
      A Nostr relay that indexes Git repository announcements and User GRASP Lists
      from across the Nostr network — a discovery layer for Nostr-native Git,
      similar to how <a href="https://purplepag.es" style="color:#58a6ff">purplepag.es</a>
      indexes user profiles.
    </p>

    {breakdown_section}

    <h2>Relay sync status</h2>
    {relay_sections}

    <p class="hint">
      <a href="https://gitworkshop.dev/danconwaydev.com/ngit-indexer" style="color:#58a6ff">ngit-indexer</a>
      v{version} &mdash; counts reflect events seen during the current sync session
    </p>
  </main>
</body>
</html>
"#,
        name = config.effective_relay_name(),
        version = env!("CARGO_PKG_VERSION"),
        breakdown_section = breakdown_section,
        relay_sections = relay_sections,
    )
}

/// HTTP service that handles both WebSocket upgrades and plain HTTP
struct HttpService {
    relay: LocalRelay,
    config: Arc<Config>,
    remote: SocketAddr,
    sync_manager: Option<Arc<tokio::sync::Mutex<SyncManager>>>,
}

impl Service<Request<Incoming>> for HttpService {
    type Response = Response<Full<Bytes>>;
    type Error = anyhow::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn call(&self, req: Request<Incoming>) -> Self::Future {
        let relay = self.relay.clone();
        let config = self.config.clone();
        let remote = self.remote;
        let sync_manager = self.sync_manager.clone();

        Box::pin(async move {
            // Handle CORS preflight
            if req.method() == Method::OPTIONS {
                let resp = add_cors_headers(Response::builder().status(204))
                    .body(Full::new(Bytes::new()))
                    .unwrap();
                return Ok(resp);
            }

            // Check for WebSocket upgrade
            let is_ws_upgrade = req
                .headers()
                .get(UPGRADE)
                .and_then(|v| v.to_str().ok())
                .map(|v| v.to_lowercase().contains("websocket"))
                .unwrap_or(false);

            if is_ws_upgrade {
                return handle_websocket(req, relay, remote).await;
            }

            // Check for NIP-11 request
            let wants_nip11 = req
                .headers()
                .get("Accept")
                .and_then(|v| v.to_str().ok())
                .map(|v| v.contains("application/nostr+json"))
                .unwrap_or(false);

            if wants_nip11 {
                let doc = nip11_response(&config);
                let body = serde_json::to_string(&doc).unwrap_or_default();
                let resp = add_cors_headers(
                    Response::builder()
                        .status(200)
                        .header("Content-Type", "application/nostr+json"),
                )
                .body(Full::new(Bytes::from(body)))
                .unwrap();
                return Ok(resp);
            }

            // Default landing page (HTML) — fetch relay stats if sync is running
            let relay_stats = if let Some(manager) = sync_manager {
                let m = manager.lock().await;
                m.relay_stats().await
            } else {
                vec![]
            };
            let body = landing_page_html(&config, &relay_stats);
            let resp = add_cors_headers(
                Response::builder()
                    .status(200)
                    .header("Content-Type", "text/html; charset=utf-8"),
            )
            .body(Full::new(Bytes::from(body)))
            .unwrap();
            Ok(resp)
        })
    }
}

/// Perform the WebSocket handshake and hand the connection to the relay
async fn handle_websocket(
    mut req: Request<Incoming>,
    relay: LocalRelay,
    remote: SocketAddr,
) -> Result<Response<Full<Bytes>>, anyhow::Error> {
    let key = req
        .headers()
        .get("Sec-WebSocket-Key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    // Drain the body (required before upgrading)
    let _ = req.body_mut().collect().await;

    // Compute Sec-WebSocket-Accept
    let accept = {
        let mut engine = Sha1Hash::engine();
        engine.input(key.as_bytes());
        engine.input(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
        base64::engine::general_purpose::STANDARD.encode(Sha1Hash::from_engine(engine))
    };

    // Spawn the relay handler on the upgraded connection
    tokio::spawn(async move {
        match hyper::upgrade::on(req).await {
            Ok(upgraded) => {
                let _ = relay.take_connection(TokioIo::new(upgraded), remote).await;
            }
            Err(e) => {
                tracing::warn!("WebSocket upgrade error from {}: {}", remote, e);
            }
        }
    });

    let resp = Response::builder()
        .status(101)
        .header(UPGRADE, "websocket")
        .header(CONNECTION, "Upgrade")
        .header(SEC_WEBSOCKET_ACCEPT, accept)
        .body(Full::new(Bytes::new()))
        .unwrap();

    Ok(resp)
}

/// Run the HTTP server until a shutdown signal is received
pub async fn run_server(
    config: Config,
    relay: LocalRelay,
    sync_manager: Option<Arc<tokio::sync::Mutex<SyncManager>>>,
) -> anyhow::Result<()> {
    let addr: SocketAddr = config.bind_address.parse()?;
    let listener = TcpListener::bind(addr).await?;
    let config = Arc::new(config);

    tracing::info!("Listening on {}", addr);

    loop {
        let (stream, remote) = listener.accept().await?;
        let relay = relay.clone();
        let config = config.clone();
        let sync_manager = sync_manager.clone();

        tokio::spawn(async move {
            let service = HttpService {
                relay,
                config,
                remote,
                sync_manager,
            };
            if let Err(e) = http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .with_upgrades()
                .await
            {
                tracing::debug!("Connection error from {}: {}", remote, e);
            }
        });
    }
}
