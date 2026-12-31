//! Witchgrid control plane, Rust replacement.
//!
//! Reproduces the v0.9.7 Hemlock CP (`cp/cp.hml`) for startup/config/auth,
//! the node registry, the `/services` fan-out, the stop proxy, profile
//! resolution and readiness, profile and alias CRUD, spawn and placement,
//! the placement preview, the owner-agent proxies, the `/v1/llama`
//! inference proxy with auto-spawn, declarative layout, settings and
//! config, capabilities, the model catalog, distribution, transfers and
//! HuggingFace discovery and pulls, `/metrics`, `/api/state` and the
//! `/events` stream, bench runs, the DB backup loop, the MCP server and the dashboard (pages, assets, `/ui/*` fragments). See `PARITY.md` for
//! scope and evidence.

pub mod auth;
pub mod backup;
pub mod bench;
pub mod client;
pub mod config;
pub mod dashboard;
pub mod db;
pub mod events;
pub mod fingerprint;
pub mod gguf;
pub mod hf;
pub mod hjson;
pub mod hrt;
pub mod http;
pub mod hval;
pub mod idle;
pub mod layout;
pub mod layout_api;
pub mod llama;
pub mod lora_share;
pub mod mcp;
pub mod metrics;
pub mod models;
pub mod placement;
pub mod profile_vram;
pub mod profiles;
pub mod proxies;
pub mod registry;
pub mod reservations;
pub mod rpc;
pub mod server;
pub mod services;
pub mod settings;
pub mod ui;

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use rusqlite::Connection;
use tokio::net::TcpListener;
use tokio::sync::watch;

use crate::config::Config;

/// Release constants that tests shorten. Production always uses
/// [`Tuning::default`], the v0.9.7 values.
#[derive(Debug, Clone, Copy)]
pub struct Tuning {
    /// `SSE_POLL_SECONDS` (2 s): `/events` re-snapshot period.
    pub sse_poll: Duration,
    /// `SSE_KEEPALIVE_TICKS` (8): unchanged ticks before `: keepalive`.
    pub sse_keepalive_ticks: u32,
    /// `BENCH_READY_TIMEOUT_SECONDS` (120): readiness budget, wall-clock
    /// seconds (C70; v0.9.7 counts that many probes).
    pub bench_ready_timeout_s: i64,
    /// One "minute" of the backup loop (60 s).
    pub backup_minute: Duration,
    /// How long after the backup loop starts its first pass comes (C87,
    /// #69; 10 s). v0.9.7 waits a whole interval.
    pub backup_first_delay: Duration,
    /// How long a card built from a failed HF fetch is served from memory
    /// before HF is asked again (C74, #51; 5 min). Never persisted.
    pub hf_card_retry: Duration,
    /// Period of the opt-in `idle_timeout_secs` reaper sweep (5 s).
    pub idle_poll: Duration,
    /// TTL for cached `/v1/llama/{profile}/*` target lookups (5 s).
    pub target_cache_ttl: Duration,
}

impl Default for Tuning {
    fn default() -> Self {
        Tuning {
            sse_poll: Duration::from_secs(2),
            sse_keepalive_ticks: 8,
            bench_ready_timeout_s: 120,
            backup_minute: Duration::from_secs(60),
            backup_first_delay: Duration::from_secs(10),
            hf_card_retry: Duration::from_secs(300),
            idle_poll: Duration::from_secs(5),
            target_cache_ttl: Duration::from_secs(5),
        }
    }
}

pub struct App {
    pub config: Config,
    pub tuning: Tuning,
    /// Live `/events` producer tasks (each ends when its client goes away).
    pub sse_streams: AtomicUsize,
    /// In-flight `/v1/llama` cold starts, one per profile.
    pub cold_starts: llama::ColdStarts,
    /// In-flight request and last-activity tracking for `idle_timeout_secs`.
    pub idle: idle::IdleTracker,
    /// Short-TTL cache of resolved inference targets for `/v1/llama/*`.
    pub target_cache: services::TargetCache,
    /// Cards built from a failed HF fetch, kept in memory only (C74, #51).
    pub failed_cards: hf::FailedCards,
    db: Mutex<Connection>,
    /// The main database file (`None` for an in-memory database), so the
    /// backup can open its own connection to it.
    db_path: Option<PathBuf>,
    /// Set once by [`serve`] when the shutdown signal arrives.
    shutdown: watch::Sender<bool>,
}

impl App {
    pub fn new(config: Config, db: Connection) -> Arc<Self> {
        Self::with_tuning(config, db, Tuning::default())
    }

    pub fn with_tuning(config: Config, db: Connection, tuning: Tuning) -> Arc<Self> {
        let db_path = db.path().filter(|path| !path.is_empty()).map(PathBuf::from);
        Arc::new(App {
            config,
            tuning,
            sse_streams: AtomicUsize::new(0),
            cold_starts: llama::ColdStarts::default(),
            idle: idle::IdleTracker::default(),
            target_cache: services::TargetCache::default(),
            failed_cards: hf::FailedCards::default(),
            db: Mutex::new(db),
            db_path,
            shutdown: watch::channel(false).0,
        })
    }

    /// The shared connection. Never hold the guard across an `.await`.
    pub fn db(&self) -> MutexGuard<'_, Connection> {
        self.db
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The file behind [`App::db`], if it is not an in-memory database.
    pub fn db_path(&self) -> Option<&Path> {
        self.db_path.as_deref()
    }

    /// Tell long-lived streams (`/events`) to end: the CP is shutting down.
    pub fn begin_shutdown(&self) {
        self.shutdown.send_replace(true);
    }

    /// Resolves once [`App::begin_shutdown`] has been called (at once if
    /// it already was).
    pub async fn shutting_down(&self) {
        let mut rx = self.shutdown.subscribe();
        // The sender lives in `self`, so `wait_for` only ends on `true`.
        let _ = rx.wait_for(|stopping| *stopping).await;
    }
}

pub fn router(app: Arc<App>) -> Router {
    Router::new().fallback(move |request: Request<Body>| http::entry(Arc::clone(&app), request))
}

/// Serve until `shutdown` resolves, then checkpoint the WAL as the release
/// shutdown hook does. On the signal, `/events` streams end at once and
/// other connections get [`server::DRAIN_TIMEOUT`] to finish
/// (rust-agent/DEVIATIONS.md C51).
pub async fn serve(
    app: Arc<App>,
    listener: TcpListener,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let signal_app = Arc::clone(&app);
    let shutdown = async move {
        shutdown.await;
        signal_app.begin_shutdown();
    };
    server::serve(
        listener,
        router(Arc::clone(&app)),
        server::Limits::default(),
        shutdown,
    )
    .await;
    db::checkpoint(&app.db());
    Ok(())
}
