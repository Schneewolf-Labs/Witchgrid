//! Witchgrid control plane, Rust replacement.
//!
//! Reproduces the v0.9.7 Hemlock CP (`cp/cp.hml`) for startup/config/auth,
//! the node registry, the `/services` fan-out, the stop proxy, profile
//! resolution and readiness, profile and alias CRUD, spawn and placement,
//! the placement preview, the owner-agent proxies, the `/v1/llama`
//! inference proxy with auto-spawn, declarative layout, settings and
//! config, capabilities, the model catalog, distribution, transfers and
//! HuggingFace discovery and pulls. See `PARITY.md` for scope and evidence.

pub mod auth;
pub mod client;
pub mod config;
pub mod db;
pub mod fingerprint;
pub mod gguf;
pub mod hf;
pub mod hjson;
pub mod hrt;
pub mod http;
pub mod hval;
pub mod layout;
pub mod layout_api;
pub mod llama;
pub mod lora_share;
pub mod models;
pub mod placement;
pub mod profile_vram;
pub mod profiles;
pub mod proxies;
pub mod registry;
pub mod rpc;
pub mod services;
pub mod settings;

use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use rusqlite::Connection;
use tokio::net::TcpListener;

use crate::config::Config;

pub struct App {
    pub config: Config,
    db: Mutex<Connection>,
}

impl App {
    pub fn new(config: Config, db: Connection) -> Arc<Self> {
        Arc::new(App {
            config,
            db: Mutex::new(db),
        })
    }

    /// The shared connection. Never hold the guard across an `.await`.
    pub fn db(&self) -> MutexGuard<'_, Connection> {
        self.db
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

pub fn router(app: Arc<App>) -> Router {
    Router::new().fallback(move |request: Request<Body>| http::entry(Arc::clone(&app), request))
}

/// Serve until `shutdown` resolves, then checkpoint the WAL as the release
/// shutdown hook does.
pub async fn serve(
    app: Arc<App>,
    listener: TcpListener,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let result = axum::serve(listener, router(Arc::clone(&app)))
        .with_graceful_shutdown(shutdown)
        .await;
    db::checkpoint(&app.db());
    result
}
