//! `witchgrid-rust-cp`: configuration and startup as in v0.9.7 `cp/cp.hml::main`.

use std::process::ExitCode;

use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use witchgrid_cp::config::{self, Config, VERSION};
use witchgrid_cp::{App, backup, db, idle, serve};

fn log_auth(config: &Config) {
    let auth = &config.auth;
    if auth.shared_secret.is_empty() {
        eprintln!(
            "[auth] DISABLED — WITCHGRID_SHARED_SECRET is unset, so EVERY endpoint (spawn, stop, \
             model pull/delete, register, /mcp) is open to anyone who can reach this port. Set it \
             on the CP and every agent to enable auth; only run without it on a fully trusted LAN."
        );
        if auth.protect_read || auth.protect_inference {
            eprintln!(
                "[auth] WARNING: WITCHGRID_AUTH_PROTECT_READ/_INFERENCE set without \
                 WITCHGRID_SHARED_SECRET — they have no effect until a secret is set"
            );
        }
        return;
    }
    println!(
        "[auth] enabled (shared bearer; {}-char secret)",
        auth.shared_secret.chars().count()
    );
    println!(
        "[auth] read surface (/nodes, /ui/*, /api/state, …): {}",
        if auth.protect_read {
            "bearer required (WITCHGRID_AUTH_PROTECT_READ)"
        } else {
            "public — set WITCHGRID_AUTH_PROTECT_READ=1 to gate"
        }
    );
    println!(
        "[auth] inference plane (/v1/llama/*): {}",
        if auth.protect_inference {
            "bearer required (WITCHGRID_AUTH_PROTECT_INFERENCE)"
        } else {
            "public — set WITCHGRID_AUTH_PROTECT_INFERENCE=1 to gate"
        }
    );
}

async fn run(config: Config) -> Result<(), String> {
    if let Some(dir) = &config.data_dir
        && !dir.exists()
        && let Err(error) = std::fs::create_dir_all(dir)
    {
        eprintln!(
            "[cp] could not create WITCHGRID_DATA_DIR {}: {error}",
            dir.display()
        );
    }
    if let Some(line) = config::retire_curl_auth_cfg(&config.data_path(config::CURL_AUTH_CFG)) {
        eprintln!("{line}");
    }
    let path = config.db_path();
    if !path.exists() {
        println!(
            "[cp] creating NEW database at {} — if unexpected, check CWD or set WITCHGRID_DATA_DIR \
             (a stray fresh DB drops every node/profile/service from view)",
            path.display()
        );
    }
    let connection = db::open(&path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    println!("[cp] sqlite ready: {}", path.display());
    println!("[cp] witchgrid control plane {VERSION} (rust)");
    log_auth(&config);

    let bind = format!("{}:{}", config.host, config.port);
    let listener = TcpListener::bind(&bind)
        .await
        .map_err(|e| format!("cannot listen on {bind}: {e}"))?;
    println!("[http] listening on {bind}");

    let mut terminate = signal(SignalKind::terminate()).map_err(|e| e.to_string())?;
    let mut interrupt = signal(SignalKind::interrupt()).map_err(|e| e.to_string())?;
    let shutdown = async move {
        tokio::select! {
            _ = terminate.recv() => println!("[cp] signal 15 — checkpointing WAL and exiting"),
            _ = interrupt.recv() => println!("[cp] signal 2 — checkpointing WAL and exiting"),
        }
    };
    let app = App::new(config, connection);
    // Detached, as in the release: a no-op until db_backup_interval_min > 0.
    // Its first pass comes shortly after this, not an interval later (C87).
    tokio::spawn(backup::run(std::sync::Arc::clone(&app)));
    tokio::spawn(idle::run(std::sync::Arc::clone(&app)));
    serve(app, listener, shutdown)
        .await
        .map_err(|e| e.to_string())
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().collect();
    if config::wants_version(&args) {
        print!("{}", config::version_line());
        return ExitCode::SUCCESS;
    }
    let config = match Config::from_lookup(|name| std::env::var(name).ok()) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("[cp] {error}");
            return ExitCode::FAILURE;
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("[cp] cannot start runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run(config)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("[cp] {error}");
            ExitCode::FAILURE
        }
    }
}
