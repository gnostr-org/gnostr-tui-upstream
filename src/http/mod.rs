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
        "name": config.relay_name,
        "description": config.relay_description,
        "supported_nips": [1, 11, 77],
        "software": "https://gitworkshop.dev/danconwaydev.com/ngit-index",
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

/// HTTP service that handles both WebSocket upgrades and plain HTTP
struct HttpService {
    relay: LocalRelay,
    config: Arc<Config>,
    remote: SocketAddr,
}

impl Service<Request<Incoming>> for HttpService {
    type Response = Response<Full<Bytes>>;
    type Error = anyhow::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn call(&self, req: Request<Incoming>) -> Self::Future {
        let relay = self.relay.clone();
        let config = self.config.clone();
        let remote = self.remote;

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

            // Default landing page
            let body = format!(
                "{} — a Nostr relay indexing Git repository announcements.\n\
                Connect via WebSocket to query kinds 30617 and 10317.\n\
                Send a request with Accept: application/nostr+json for relay info.\n",
                config.relay_name
            );
            let resp = add_cors_headers(
                Response::builder()
                    .status(200)
                    .header("Content-Type", "text/plain"),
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
pub async fn run_server(config: Config, relay: LocalRelay) -> anyhow::Result<()> {
    let addr: SocketAddr = config.bind_address.parse()?;
    let listener = TcpListener::bind(addr).await?;
    let config = Arc::new(config);

    tracing::info!("Listening on {}", addr);

    loop {
        let (stream, remote) = listener.accept().await?;
        let relay = relay.clone();
        let config = config.clone();

        tokio::spawn(async move {
            let service = HttpService {
                relay,
                config,
                remote,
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
