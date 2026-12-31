mod auth;
mod config;
mod declaration;
mod engine;
mod hjson;
mod installs;
mod intent;
mod live;
mod lora_proxy;
mod lora_share;
mod models;
mod orphans;
mod port_check;
mod process;
mod profile;
mod registration;
mod server;
mod store;
mod supervisor;
#[cfg(test)]
mod test_exe;
mod tls;
mod transfers;
mod wire;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{FromRequest, Request, State};
use axum::http::{Method, StatusCode, Uri, header};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use serde::de::DeserializeOwned;
use serde_json::{Value, json, value::RawValue};
use std::error::Error;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use supervisor::{ApiError, Begun, Start, Stop, Supervisor};
use tokio::sync::Mutex;

type Shared = Arc<Mutex<Supervisor>>;
type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
const SERVICE_LOG_PREFIX: &str = "/services/log/";

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        if !self.exposed {
            // v0.9.7 `dispatch`: an uncaught handler error is a 500 with a
            // fixed body; only the log sees the detail.
            eprintln!("[error] {}", self.message);
            return (self.status, Json(json!({ "error": "internal" }))).into_response();
        }
        (self.status, Json(json!({ "error": self.message }))).into_response()
    }
}

struct WriteJson<T>(T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for WriteJson<T> {
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> std::result::Result<Self, Response> {
        let Json(raw) = Json::<Box<RawValue>>::from_request(req, state)
            .await
            .map_err(IntoResponse::into_response)?;
        // Keep Axum's typed decoding statuses, then check even the fields it ignores.
        let Json(payload) =
            Json::<T>::from_bytes(raw.get().as_bytes()).map_err(IntoResponse::into_response)?;
        profile::validate_json(&raw).map_err(|error| {
            (StatusCode::UNPROCESSABLE_ENTITY, error.to_string()).into_response()
        })?;
        Ok(Self(payload))
    }
}

/// Request gate. Lock order: `REQUESTS`, then the supervisor. Every
/// request, the watchdog and every other supervisor user takes the gate
/// wherever it takes the supervisor (`run`, and the stop phases), so they
/// exclude each other exactly as the supervisor lock alone did. The one
/// exception is the heartbeat (`run_ungated`): it takes only the
/// supervisor. A start keeps the gate but releases the supervisor during
/// its 2 s readiness wait, so the heartbeat (as in v0.9.7, whose heartbeat
/// is independent of a spawn) is not delayed by it, while every other
/// request still waits for the start to publish or fail. During that wait
/// the launch is unpublished, so the heartbeat reports the state before it,
/// as v0.9.7 does.
static REQUESTS: Mutex<()> = Mutex::const_new(());

async fn run<T: Send + 'static>(
    state: Shared,
    operation: impl FnOnce(&mut Supervisor) -> std::result::Result<T, ApiError> + Send + 'static,
) -> std::result::Result<T, ApiError> {
    let gate = REQUESTS.lock().await;
    let mut agent = state.lock_owned().await;
    // The gate moves with the operation: a dropped request future must not
    // release it while the operation still runs.
    tokio::task::spawn_blocking(move || {
        let _gate = gate;
        operation(&mut agent)
    })
    .await
    .map_err(ApiError::internal)?
}

/// The heartbeat's supervisor access: no request gate (see `REQUESTS`).
async fn run_ungated<T: Send + 'static>(
    state: Shared,
    operation: impl FnOnce(&mut Supervisor) -> std::result::Result<T, ApiError> + Send + 'static,
) -> std::result::Result<T, ApiError> {
    let mut agent = state.lock_owned().await;
    tokio::task::spawn_blocking(move || operation(&mut agent))
        .await
        .map_err(ApiError::internal)?
}

/// `POST /services`: launch under the supervisor, run the readiness wait
/// holding only the request gate, then publish under the supervisor.
async fn start_service(state: Shared, payload: Start) -> std::result::Result<Value, ApiError> {
    let gate = REQUESTS.lock().await;
    let mut agent = state.clone().lock_owned().await;
    tokio::task::spawn_blocking(move || {
        let _gate = gate;
        match agent.begin_start(payload)? {
            Begun::Done(value) => Ok(value),
            Begun::Pending(mut pending) => {
                drop(agent);
                pending.wait();
                state.blocking_lock().finish_spawn(*pending)
            }
        }
    })
    .await
    .map_err(ApiError::internal)?
}

async fn healthz(method: Method, uri: Uri) -> impl IntoResponse {
    // v0.9.7 matches the method and full target. Avoid get()'s implicit
    // HEAD success and the default 405 with Allow on other methods.
    let (status, body) = if method == Method::GET && uri.query().is_none() {
        (StatusCode::OK, json!({ "status": "ok" }))
    } else {
        (StatusCode::NOT_FOUND, json!({ "error": "not found" }))
    };
    (status, [(header::CONNECTION, "close")], Json(body))
}

async fn start(
    State(state): State<Shared>,
    WriteJson(payload): WriteJson<Start>,
) -> std::result::Result<impl IntoResponse, ApiError> {
    start_service(state, payload)
        .await
        .map(|row| (StatusCode::CREATED, Json(wire::service(&row))))
}

/// v0.9.7 `put_settings`: malformed JSON is `bad json`; a missing or null
/// `auto_restart` (or a `null` body) is 400; any other value stores
/// `value == true`, so only JSON `true` enables. A non-object body is the
/// release's handler failure, `{"error":"internal"}`. The approved write
/// admission (duplicate or NUL keys → 422) still applies first.
async fn put_settings(
    State(state): State<Shared>,
    body: Bytes,
) -> std::result::Result<Response, ApiError> {
    let bad = |message: &str| {
        (StatusCode::BAD_REQUEST, Json(json!({ "error": message }))).into_response()
    };
    let Ok(raw) = serde_json::from_slice::<Box<RawValue>>(&body) else {
        return Ok(bad("bad json"));
    };
    if let Err(error) = profile::validate_json(&raw) {
        return Ok((StatusCode::UNPROCESSABLE_ENTITY, error.to_string()).into_response());
    }
    let value: Value = serde_json::from_str(raw.get()).map_err(ApiError::internal)?;
    let enabled = match &value {
        Value::Null => None,
        Value::Object(fields) => fields.get("auto_restart").filter(|v| !v.is_null()),
        _ => return Err(ApiError::internal("settings body is not an object")),
    };
    let Some(enabled) = enabled.map(|v| *v == Value::Bool(true)) else {
        return Ok(bad("auto_restart (bool) required"));
    };
    run(state, move |agent| agent.settings(Some(enabled)))
        .await
        .map(|body| Json(body).into_response())
}

async fn stop(
    State(state): State<Shared>,
    WriteJson(payload): WriteJson<Box<RawValue>>,
) -> std::result::Result<Response, ApiError> {
    // Admission checks the raw text (non-finite numbers are 422 there).
    let payload: Value = serde_json::from_str(payload.get()).map_err(ApiError::internal)?;
    let payload = Stop::from_value(&payload)?;
    let requested = payload.report;
    let gate = REQUESTS.lock().await;
    let mut agent = state.clone().lock_owned().await;
    // A disconnect must not cancel the wait or its cleanup after intent commits.
    // The gate is held with the supervisor only (see `REQUESTS`).
    let report = tokio::task::spawn_blocking(move || {
        let mut stop = agent.begin_stop(payload)?;
        drop(agent);
        drop(gate);
        stop.terminate();
        let _gate = REQUESTS.blocking_lock();
        state.blocking_lock().finish_stop(stop)
    })
    .await
    .map_err(ApiError::internal)??;
    if !report.gone {
        return Ok((StatusCode::ACCEPTED, Json(report)).into_response());
    }
    if requested {
        return Ok(Json(report).into_response());
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn service_log(
    State(state): State<Shared>,
    uri: Uri,
) -> std::result::Result<impl IntoResponse, ApiError> {
    // The release treats the entire raw suffix as the SQLite ID.
    let id = uri
        .path_and_query()
        .and_then(|target| target.as_str().strip_prefix(SERVICE_LOG_PREFIX))
        .unwrap_or_default()
        .to_owned();
    let tail = run(state, move |agent| agent.service_log(&id)).await?;
    Ok(([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], tail))
}

async fn rescan(State(state): State<Shared>) -> std::result::Result<Json<Value>, ApiError> {
    eprintln!("[agent] rescan triggered");
    run(state, |agent| {
        let (catalog, db) = agent.catalog();
        Ok(json!({ "count": catalog.rescan(db)? }))
    })
    .await
    .map(Json)
}

async fn set_scan_dirs(
    State(state): State<Shared>,
    body: Bytes,
) -> std::result::Result<Json<Box<RawValue>>, ApiError> {
    let clean = models::scan_dirs_request(&body)?;
    run(state, move |agent| {
        let (catalog, db) = agent.catalog();
        catalog.set_scan_dirs(db, clean)
    })
    .await
    .map(Json)
}

/// A typed write body for the `WriteJson` admission tests.
#[cfg(test)]
#[derive(serde::Deserialize)]
struct Settings {
    #[allow(dead_code)]
    auto_restart: bool,
}

async fn route_miss() -> Response {
    (StatusCode::NOT_FOUND, Json(json!({ "error": "not found" }))).into_response()
}

async fn exact_dispatch(req: Request, next: middleware::Next) -> impl IntoResponse {
    // Axum sends HEAD to GET and ignores queries during path matching.
    // Reject both before auth or body extraction, including a trailing '?'.
    let response = if req.method() == Method::HEAD || req.uri().query().is_some() {
        route_miss().await
    } else {
        next.run(req).await
    };
    ([(header::CONNECTION, "close")], response)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args_os().collect();
    if witchgrid_agent::wants_version(&args) {
        print!("{}", witchgrid_agent::version_line(env!("CARGO_PKG_NAME")));
        return Ok(());
    }
    run_agent(registration::Registration::new).await
}

/// v0.9.7 `init_auth`: report the inbound auth posture once at boot.
fn log_auth(config: &config::Config) {
    match &config.secret {
        Some(secret) => eprintln!(
            "[auth] enabled ({}-char shared secret)",
            secret.to_string_lossy().chars().count()
        ),
        None => eprintln!(
            "[auth] DISABLED — WITCHGRID_SHARED_SECRET is unset, so every agent endpoint \
             (spawn, stop, model pull/delete) is open to anyone who can reach this port. \
             Set it on the CP and every agent.{}",
            if config.host.is_loopback() {
                ""
            } else {
                " The agent binds a non-loopback address."
            }
        ),
    }
}

/// v0.9.7 `resolve_data_path` / `ensure_canonical_dir`: create if missing,
/// log a failure and carry on (opening the DB then reports it).
fn ensure_dir(what: &str, path: &std::path::Path) {
    if !path.exists()
        && let Err(error) = std::fs::create_dir_all(path)
    {
        eprintln!(
            "[agent] could not create {what} {}: {error}",
            path.display()
        );
    }
}

async fn run_agent(
    registration: impl FnOnce(&config::Config, &str) -> Result<registration::Registration>,
) -> Result<()> {
    eprintln!(
        "[agent] witchgrid agent {}",
        witchgrid_agent::agent_version()
    );
    let config = config::Config::from_env().inspect_err(|error| {
        if let config::ConfigError::Missing(name) = error {
            eprintln!("[agent] missing required env var: {name}");
        }
    })?;
    log_auth(&config);
    // Nothing above forks, binds or writes: the preflight runs first.
    let capabilities = process::ProcessCapabilities::preflight()?;
    eprintln!(
        "[agent] process-group signalling: {}",
        capabilities.describe_group_signal()
    );
    let hostname = config::detect_hostname();
    let node = config.node_id(&hostname);
    let host = config.host;
    let mut registration = registration(&config, &hostname).map_or_else(
        |_| {
            eprintln!("[register] cannot build the registration request, continuing");
            None
        },
        Some,
    );
    let listener = tokio::net::TcpListener::bind(SocketAddr::new(host, config.port)).await?;
    let addr = listener.local_addr()?;
    ensure_dir("WITCHGRID_DATA_DIR", &config.data_dir);
    ensure_dir("canonical dir", std::path::Path::new(&config.canonical));
    let db_path = config.db_path();
    if !db_path.exists() {
        eprintln!(
            "[agent] creating NEW database at {} — if unexpected, check CWD or set WITCHGRID_DATA_DIR",
            db_path.display()
        );
    }
    let heartbeat_interval = config.heartbeat;
    let canonical = config.canonical.clone();
    let extra_dirs = config.extra_dirs.clone();
    let home = config.home.clone();
    let mut agent = Supervisor::open(
        capabilities,
        config.data_dir.clone(),
        config.declarations.clone(),
        home.clone(),
        node,
        addr.port(),
    )?;
    agent.set_proxy_host(host);
    agent.set_gpu_topology(detect_gpu_topology());
    // v0.9.7 re-binds shared-LoRA member ports first thing, before the slow
    // boot steps: the shared server survived, only the proxies went down.
    let rebound = agent.ensure_member_proxies()?;
    if rebound > 0 {
        eprintln!("[agent] re-bound {rebound} shared-LoRA member port(s)");
    }
    // v0.9.7 probes engines and scans models before its first /register.
    let engines = witchgrid_agent::capabilities::Capabilities::probe(&home.to_string_lossy());
    let env_extra = extra_dirs.clone();
    agent.boot_catalog(engines, canonical, extra_dirs)?;
    if let Some(registration) = &mut registration {
        eprintln!("[agent] registering with CP at {}", config.register);
        // v0.9.7 probes hardware with the environment's extras, then
        // measures VRAM and lists unmanaged GPU processes, before /register.
        let payload = match agent.registration() {
            Ok(payload) => Some(live::boot(&mut agent, payload, env_extra).await),
            Err(_) => None,
        };
        registration.send(payload).await;
    }
    // v0.9.7 boot recovery order: re-adopt surviving llama/sd orphans into
    // their history rows, then the first reconcile (respawn or reap).
    match agent.discover_orphans() {
        Ok(0) => {}
        Ok(adopted) => eprintln!("[agent] re-adopted {adopted} orphaned engine process(es)"),
        Err(error) => eprintln!("[agent] orphan discovery error: {}", error.message),
    }
    agent.reconcile()?;
    let state = Shared::new(Mutex::new(agent));
    let auth = auth::Auth::new(std::env::var_os("WITCHGRID_SHARED_SECRET").as_deref());
    // Apply after method selection so unmatched requests never trigger auth.
    let protected = middleware::from_fn_with_state(auth.clone(), auth::check);
    let models_family = any(move |State(state): State<Shared>, req: Request| {
        let auth = auth.clone();
        async move {
            (
                [(header::CONNECTION, "close")],
                transfers::dispatch(state, auth, req).await,
            )
        }
    });
    // Queries belong to the raw log ID. Override GET's implicit HEAD outside auth.
    let log_routes = any(route_miss)
        .get(service_log)
        .route_layer(protected.clone())
        .head(route_miss)
        .layer(middleware::map_response(async |response: Response| {
            ([(header::CONNECTION, "close")], response)
        }));
    let mut routes = Router::new().route("/healthz", any(healthz));
    // v0.9.7 engine install lifecycle: install, installed, activate, flavor.
    for kind in witchgrid_agent::engine_install::Kind::ALL {
        let prefix = kind.prefix();
        routes = routes
            .route(
                &format!("/{prefix}/install"),
                any(route_miss)
                    .post(move |State(state): State<Shared>, body: Bytes| {
                        installs::install(state, kind, body)
                    })
                    .route_layer(protected.clone())
                    .layer(middleware::from_fn(exact_dispatch)),
            )
            .route(
                &format!("/{prefix}/activate"),
                any(route_miss)
                    .post(move |State(state): State<Shared>, body: Bytes| {
                        installs::activate(state, kind, body)
                    })
                    .route_layer(protected.clone())
                    .layer(middleware::from_fn(exact_dispatch)),
            )
            .route(
                &format!("/{prefix}/installed"),
                any(route_miss)
                    .get(move |State(state): State<Shared>| installs::installed(state, kind))
                    .route_layer(protected.clone())
                    .layer(middleware::from_fn(exact_dispatch)),
            )
            .route(
                &format!("/{prefix}/flavor"),
                any(route_miss)
                    .get(move || installs::flavor(kind))
                    .route_layer(protected.clone())
                    .layer(middleware::from_fn(exact_dispatch)),
            );
    }
    let routes = routes
        .route(
            "/local-services",
            any(route_miss)
                .get(async |State(state): State<Shared>| {
                    run(state, |agent| Ok(agent.declarations_listing()))
                        .await
                        .map(Json)
                })
                .route_layer(protected.clone())
                .layer(middleware::from_fn(exact_dispatch)),
        )
        .route(
            "/services",
            any(route_miss)
                .get(async |State(state): State<Shared>| {
                    run(state, Supervisor::list)
                        .await
                        .map(|list| Json(wire::services(&list)))
                })
                .post(start)
                .route_layer(protected.clone())
                .layer(middleware::from_fn(exact_dispatch)),
        )
        .route(
            "/services/stop",
            any(route_miss)
                .post(stop)
                .route_layer(protected.clone())
                .layer(middleware::from_fn(exact_dispatch)),
        )
        .route(SERVICE_LOG_PREFIX, log_routes.clone())
        .route("/services/log/{*id}", log_routes)
        .route(
            "/models",
            any(route_miss)
                .get(async |State(state): State<Shared>| {
                    run(state, |agent| Ok(agent.catalog().0.models_raw()))
                        .await
                        .map(Json)
                })
                .route_layer(protected.clone())
                .layer(middleware::from_fn(exact_dispatch)),
        )
        .route(
            "/vram",
            any(route_miss)
                .get(live::vram)
                .route_layer(protected.clone())
                .layer(middleware::from_fn(exact_dispatch)),
        )
        .route(
            "/unmanaged/kill",
            any(route_miss)
                .post(live::kill)
                .route_layer(protected.clone())
                .layer(middleware::from_fn(exact_dispatch)),
        )
        .route(
            "/rescan",
            any(route_miss)
                .post(rescan)
                .route_layer(protected.clone())
                .layer(middleware::from_fn(exact_dispatch)),
        )
        .route(
            "/capabilities",
            any(route_miss)
                .get(async |State(state): State<Shared>| {
                    run(state, |agent| Ok(agent.capabilities())).await.map(Json)
                })
                .route_layer(protected.clone())
                .layer(middleware::from_fn(exact_dispatch)),
        )
        .route(
            "/scan-dirs",
            any(route_miss)
                .get(async |State(state): State<Shared>| {
                    run(state, |agent| Ok(agent.catalog().0.scan_dirs()))
                        .await
                        .map(Json)
                })
                .post(set_scan_dirs)
                .route_layer(protected.clone())
                .layer(middleware::from_fn(exact_dispatch)),
        )
        // Every `/models/...` target: transfers, pull, delete and the GET
        // blob prefix route, dispatched in v0.9.7's exact-then-prefix order.
        .route("/models/", models_family.clone())
        .route("/models/{*rest}", models_family)
        .route(
            "/port_check",
            any(route_miss)
                .post(port_check::check)
                .route_layer(protected.clone())
                .layer(middleware::from_fn(exact_dispatch)),
        )
        .route(
            "/settings",
            // any() replaces the default 405 and its Allow header.
            any(route_miss)
                .get(async |State(state): State<Shared>| {
                    run(state, |agent| agent.settings(None)).await.map(Json)
                })
                .put(put_settings)
                .route_layer(protected)
                .layer(middleware::from_fn(exact_dispatch)),
        )
        .fallback(async || ([(header::CONNECTION, "close")], route_miss().await))
        .with_state(state.clone());
    if let Some(registration) = registration {
        tokio::spawn(registration.heartbeat_loop(state.clone(), heartbeat_interval));
    }
    tokio::spawn(async move {
        let mut ticks = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(1),
            Duration::from_secs(1),
        );
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            if let Err(error) = run(state.clone(), Supervisor::reconcile).await {
                eprintln!("[watchdog] {}", error.message);
            }
        }
    });
    eprintln!("[agent] heartbeat every {}s", heartbeat_interval.as_secs());
    eprintln!("[agent] sqlite ready: {}", db_path.display());
    eprintln!("[http] listening on {addr}");
    // No graceful drain: the agent has none (it never had one under
    // `axum::serve` either); SIGTERM ends the process.
    server::serve(
        listener,
        routes,
        server::Limits::default(),
        std::future::pending(),
    )
    .await;
    Ok(())
}

/// Probe NVIDIA and AMD GPU counts once at boot so mixed-vendor hosts can
/// route global GPU indices to vendor-local CUDA vs ROCm/HIP/Vulkan env vars.
fn detect_gpu_topology() -> engine::GpuTopology {
    use witchgrid_agent::inventory::linux::{Gpu, run_gpu_commands};
    let missing = || std::path::PathBuf::from("/nonexistent/witchgrid-gpu-tool");
    let nvidia = engine::resolve_program("nvidia-smi").unwrap_or_else(missing);
    let rocm = engine::resolve_program("rocm-smi").unwrap_or_else(missing);
    let output = run_gpu_commands(&nvidia, &rocm);
    let Ok(gpus) = output.parse() else {
        return engine::GpuTopology::default();
    };
    let mut topo = engine::GpuTopology::default();
    for gpu in gpus {
        match gpu {
            Gpu::Nvidia(_) => topo.nvidia += 1,
            Gpu::Amd(_) => topo.amd += 1,
            #[cfg(target_os = "macos")]
            Gpu::Metal(_) => {}
        }
    }
    topo
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;

    async fn status<T: DeserializeOwned>(body: String) -> StatusCode {
        let request = Request::builder()
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        WriteJson::<T>::from_request(request, &())
            .await
            .map_or_else(|error| error.status(), |_| StatusCode::OK)
    }

    #[tokio::test]
    async fn write_json_rejects_ambiguous_and_invalid_nested_input() {
        for corpus in [
            include_str!("../tests/fingerprint_key_cases.json"),
            include_str!("../tests/json_boundary_cases.json"),
        ] {
            let cases: Vec<serde_json::Value> = serde_json::from_str(corpus).unwrap();
            for case in cases {
                let body = case["request_json"].as_str().unwrap();
                let expected = match case["rust"]["status"].as_u64().unwrap() {
                    201 => StatusCode::OK,
                    status => StatusCode::from_u16(status.try_into().unwrap()).unwrap(),
                };
                assert_eq!(status::<Start>(body.into()).await, expected, "{body}");
            }
        }

        for nested in [
            r#"[{"x":1,"\u0078":2}]"#,
            r#"[{"\u0000x":1}]"#,
            r#"[{"n":1e309}]"#,
            r#"[{"s":"\ud800"}]"#,
        ] {
            let body = format!(
                r#"{{"profile":{{"binary":"local","local_service":"fake","intent":{nested}}}}}"#
            );
            assert_eq!(
                status::<Start>(body).await,
                StatusCode::UNPROCESSABLE_ENTITY
            );
            let body = format!(r#"{{"id":"test","ignored":{nested}}}"#);
            assert_eq!(
                status::<Box<RawValue>>(body).await,
                StatusCode::UNPROCESSABLE_ENTITY
            );
            let body = format!(r#"{{"auto_restart":true,"ignored":{nested}}}"#);
            assert_eq!(
                status::<Settings>(body).await,
                StatusCode::UNPROCESSABLE_ENTITY
            );
        }
    }
}
