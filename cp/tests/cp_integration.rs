//! In-process integration tests: the Rust CP on loopback against fake agents
//! and fake workloads. All state lives in private temporary directories.

use std::collections::HashMap;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, Response};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use witchgrid_cp::config::{AuthConfig, Config};
use witchgrid_cp::{App, Tuning, backup, db, registry};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// The build_info sample: this crate's version (C30 reversed, #72).
const BUILD_INFO: &str = concat!(
    "witchgrid_build_info{version=\"",
    env!("CARGO_PKG_VERSION"),
    "\"} 1"
);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "wg-rust-cp-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        Scratch(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Cp {
    port: u16,
    app: Arc<App>,
    _scratch: Scratch,
}

async fn start_cp(auth: AuthConfig) -> Cp {
    start_cp_with(auth, None).await
}

/// `curl_search_path`: the `PATH` the CP searches for `curl`.
async fn start_cp_with(auth: AuthConfig, curl_search_path: Option<String>) -> Cp {
    start_cp_tuned(auth, curl_search_path, Tuning::default()).await
}

async fn start_cp_tuned(auth: AuthConfig, curl_search_path: Option<String>, tuning: Tuning) -> Cp {
    start_cp_in(Scratch::new(), auth, curl_search_path, tuning).await
}

/// A CP whose data dir is `scratch`: a `witchgrid.db` already there is
/// opened as at a restart.
async fn start_cp_in(
    scratch: Scratch,
    auth: AuthConfig,
    curl_search_path: Option<String>,
    tuning: Tuning,
) -> Cp {
    let config = Config {
        host: "127.0.0.1".into(),
        port: 0,
        data_dir: Some(scratch.0.clone()),
        stale_node_seconds: 90,
        measure_min_uptime_s: 45,
        auth,
        curl_search_path,
    };
    let connection = db::open(&config.db_path()).unwrap();
    let app = App::with_tuning(config, connection, tuning);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(witchgrid_cp::serve(
        Arc::clone(&app),
        listener,
        std::future::pending(),
    ));
    Cp {
        port,
        app,
        _scratch: scratch,
    }
}

struct Reply {
    status: u16,
    headers: HashMap<String, String>,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body))
    }
}

/// Raw HTTP/1.1 request so tests see status, headers and body exactly.
async fn call(port: u16, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Reply {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(body.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8(raw).unwrap();
    let (head, body) = text.split_once("\r\n\r\n").unwrap();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_owned()))
        .collect();
    Reply {
        status,
        headers,
        body: body.to_owned(),
    }
}

async fn get(port: u16, path: &str) -> Reply {
    call(port, "GET", path, &[], "").await
}

async fn post(port: u16, path: &str, body: &Value) -> Reply {
    call(port, "POST", path, &[], &body.to_string()).await
}

/// Configurable fake agent or workload. Each path maps to a status and
/// body; every request is recorded.
#[derive(Default)]
struct FakeState {
    routes: HashMap<String, (u16, String)>,
    /// "METHOD /path" → how long to wait before answering.
    delays: HashMap<String, Duration>,
    seen: Vec<(String, String, Option<String>, String)>,
    /// "METHOD /path" → a route (as in `routes`) set when it is first hit.
    on_hit: HashMap<String, (String, u16, String)>,
    /// Route → the Content-Type it answers with (default application/json).
    content_types: HashMap<String, String>,
    /// "METHOD target" of every request, the query included.
    targets: Vec<String>,
}

#[derive(Clone)]
struct Fake {
    port: u16,
    state: Arc<Mutex<FakeState>>,
}

impl Fake {
    async fn start() -> Self {
        let state = Arc::new(Mutex::new(FakeState::default()));
        let shared = Arc::clone(&state);
        let router = Router::new().fallback(move |request: Request<Body>| {
            let state = Arc::clone(&shared);
            async move {
                let method = request.method().to_string();
                let path = request.uri().path().to_owned();
                let target = request
                    .uri()
                    .path_and_query()
                    .map_or_else(|| path.clone(), |p| p.as_str().to_owned());
                let auth = request
                    .headers()
                    .get("authorization")
                    .map(|v| v.to_str().unwrap().to_owned());
                let body = to_bytes(request.into_body(), 1 << 20).await.unwrap();
                let delay = {
                    let mut state = state.lock().unwrap();
                    state.targets.push(format!("{method} {target}"));
                    state.seen.push((
                        method.clone(),
                        path.clone(),
                        auth,
                        String::from_utf8_lossy(&body).into_owned(),
                    ));
                    if let Some((route, status, body)) =
                        state.on_hit.remove(&format!("{method} {path}"))
                    {
                        state.routes.insert(route, (status, body));
                    }
                    state.delays.get(&format!("{method} {path}")).copied()
                };
                if let Some(delay) = delay {
                    tokio::time::sleep(delay).await;
                }
                let state = state.lock().unwrap();
                // A "METHOD /path" route wins over a bare "/path" one.
                let (status, body) = state
                    .routes
                    .get(&format!("{method} {path}"))
                    .or_else(|| state.routes.get(&path))
                    .cloned()
                    .unwrap_or((404, "{\"error\":\"not found\"}".into()));
                let content_type = state
                    .content_types
                    .get(&path)
                    .map_or("application/json", String::as_str);
                // An empty type (set_typed) sends no Content-Type at all.
                let mut response = Response::builder().status(status);
                if !content_type.is_empty() {
                    response = response.header("content-type", content_type);
                }
                response.body(Body::from(body)).unwrap()
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, router).await });
        Fake { port, state }
    }

    fn set(&self, path: &str, status: u16, body: impl Into<String>) {
        self.state
            .lock()
            .unwrap()
            .routes
            .insert(path.into(), (status, body.into()));
    }

    /// `set`, answering with `content_type`.
    fn set_typed(&self, path: &str, status: u16, content_type: &str, body: impl Into<String>) {
        self.set(path, status, body);
        self.state
            .lock()
            .unwrap()
            .content_types
            .insert(path.into(), content_type.into());
    }

    /// Once `trigger` ("METHOD /path") is requested, answer `route` with
    /// `status`/`body` from then on (that request included).
    fn on_hit(&self, trigger: &str, route: &str, status: u16, body: impl Into<String>) {
        self.state
            .lock()
            .unwrap()
            .on_hit
            .insert(trigger.into(), (route.into(), status, body.into()));
    }

    fn delay(&self, route: &str, delay: Duration) {
        self.state
            .lock()
            .unwrap()
            .delays
            .insert(route.into(), delay);
    }

    fn count(&self, method: &str, path: &str) -> usize {
        self.state
            .lock()
            .unwrap()
            .seen
            .iter()
            .filter(|(m, p, _, _)| m == method && p == path)
            .count()
    }

    fn seen(&self, path: &str) -> Vec<(Option<String>, String)> {
        self.state
            .lock()
            .unwrap()
            .seen
            .iter()
            .filter(|(_, p, _, _)| p == path)
            .map(|(_, _, a, b)| (a.clone(), b.clone()))
            .collect()
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// (method, path, Authorization, body) of every request so far.
    fn requests(&self) -> Vec<(String, String, Option<String>, String)> {
        self.state.lock().unwrap().seen.clone()
    }

    /// "METHOD target" of every request so far, queries included.
    fn targets(&self) -> Vec<String> {
        self.state.lock().unwrap().targets.clone()
    }
}

async fn register(cp: &Cp, node: &str, agent_url: &str) -> Reply {
    post(
        cp.port,
        "/register",
        &json!({"node_id": node, "hostname": node, "agent_url": agent_url}),
    )
    .await
}

fn exec(cp: &Cp, sql: &str) {
    cp.app.db().execute_batch(sql).unwrap();
}

#[tokio::test]
async fn health_unknown_routes_and_out_of_slice_routes() {
    let cp = start_cp(AuthConfig::default()).await;
    let r = get(cp.port, "/healthz").await;
    assert_eq!(
        (r.status, r.json()),
        (
            200,
            json!({"status": "ok", "version": env!("CARGO_PKG_VERSION")})
        )
    );
    assert_eq!(r.headers["content-type"], "application/json");
    assert_eq!(r.headers["connection"], "close");
    for (method, path) in [
        ("GET", "/nope"),
        ("POST", "/nodes"),
        ("GET", "/nodes?x=1"),
        ("GET", "/resolve"),
    ] {
        let r = call(cp.port, method, path, &[], "").await;
        assert_eq!(
            (r.status, r.body.as_str()),
            (404, r#"{"error":"not found"}"#),
            "{method} {path}"
        );
    }
    // Profiles, layout and bench are served (17 seeded defaults, no runs),
    // and so is the dashboard bench fragment (its empty state).
    let r = get(cp.port, "/api/profiles").await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json().as_object().map(|m| m.len()), Some(17));
    let r = get(cp.port, "/api/bench").await;
    assert_eq!((r.status, r.body.as_str()), (200, "[]"));
    let r = get(cp.port, "/ui/bench").await;
    assert_eq!(
        (r.status, r.body.as_str()),
        (
            200,
            "<p class=\"empty\">No bench runs yet. Submit one above.</p>"
        )
    );
    assert_eq!(r.headers["content-type"], "text/html; charset=utf-8");
}

/// C87 (#63): the profile editor's prefill links (`/profiles?prefill_alias=`)
/// and every other page or asset with a query serve the page itself, the
/// same bytes and headers as without the query (v0.9.7: 404). Unknown paths
/// with a query and API routes with one are unchanged.
#[tokio::test]
async fn pages_with_a_query_serve_the_page_c87() {
    // Pages are public, also with every tier protected.
    let cp = start_cp(AuthConfig {
        shared_secret: "s3cret".into(),
        protect_read: true,
        protect_inference: true,
    })
    .await;
    let plain = get(cp.port, "/profiles").await;
    assert_eq!(plain.status, 200);
    assert_eq!(plain.headers["content-type"], "text/html; charset=utf-8");
    assert_eq!(
        plain.body.as_bytes(),
        witchgrid_cp::dashboard::PROFILES_HTML
    );
    for path in [
        "/profiles?prefill_alias=x",
        "/profiles?prefill_alias=bartowski%2FMahou-GGUF%3AQ4_K_M&x=1",
        "/profiles?",
    ] {
        let r = get(cp.port, path).await;
        assert_eq!(r.status, 200, "{path}");
        assert_eq!(r.body, plain.body, "{path}");
        for header in ["content-type", "cache-control"] {
            assert_eq!(r.headers[header], plain.headers[header], "{path} {header}");
        }
    }
    for (page, _, content_type) in witchgrid_cp::dashboard::STATIC {
        let r = get(cp.port, &format!("{page}?v=2")).await;
        assert_eq!(
            (r.status, r.headers["content-type"].as_str()),
            (200, content_type),
            "{page}"
        );
    }
    for (method, path) in [
        ("GET", "/nope?prefill_alias=x"),
        ("GET", "/profiles/x?prefill_alias=x"),
        ("GET", "/profilesx?y"),
        ("POST", "/profiles?prefill_alias=x"),
    ] {
        let r = call(cp.port, method, path, &[], "").await;
        assert_eq!(
            (r.status, r.body.as_str()),
            (404, r#"{"error":"not found"}"#),
            "{method} {path}"
        );
    }
    // API routes still match the raw target: no auth challenge, a 404.
    let r = get(cp.port, "/api/profiles?x=1").await;
    assert_eq!(r.status, 404);
}

#[tokio::test]
async fn register_validation_and_operator_state_survive_heartbeats() {
    let cp = start_cp(AuthConfig::default()).await;
    let bad = [
        ("nope", 500, r#"{"error":"internal"}"#),
        ("", 500, r#"{"error":"internal"}"#),
        ("[1]", 500, r#"{"error":"internal"}"#),
        ("null", 400, r#"{"error":"node_id+hostname required"}"#),
        (
            r#"{"node_id":"a"}"#,
            400,
            r#"{"error":"node_id+hostname required"}"#,
        ),
        (
            r#"{"node_id":"a","hostname":"h","agent_url":"ftp://10.0.0.1"}"#,
            400,
            r#"{"error":"agent_url must be a plain http(s) URL"}"#,
        ),
        (
            r#"{"node_id":"a","hostname":"h","agent_url":5}"#,
            400,
            r#"{"error":"agent_url must be a plain http(s) URL"}"#,
        ),
        (
            r#"{"node_id":"a","hostname":"h","agent_url":"http://10.0.0.1 /"}"#,
            400,
            r#"{"error":"agent_url must be a plain http(s) URL"}"#,
        ),
        (
            r#"{"node_id":"a","hostname":"h","agent_url":"http://8.8.8.8:8766"}"#,
            400,
            r#"{"error":"agent_url host must be a LAN address (private or loopback)"}"#,
        ),
        (
            r#"{"node_id":"a","hostname":"h","agent_url":"http://169.254.169.254"}"#,
            400,
            r#"{"error":"agent_url host must be a LAN address (private or loopback)"}"#,
        ),
    ];
    for (body, status, expected) in bad {
        let r = call(cp.port, "POST", "/register", &[], body).await;
        assert_eq!((r.status, r.body.as_str()), (status, expected), "{body}");
    }
    assert_eq!(get(cp.port, "/nodes").await.json(), json!([]));

    let r = register(&cp, "n1", "http://192.168.8.154:8766").await;
    assert_eq!(r.status, 200);
    let body = r.json();
    assert_eq!(
        (&body["node_id"], &body["welcome"], &body["catalog_count"]),
        (&json!("n1"), &json!("joined the grid"), &json!(0))
    );

    let r = call(
        cp.port,
        "PATCH",
        "/api/nodes/n1",
        &[],
        r#"{"state":"draining"}"#,
    )
    .await;
    assert_eq!(
        (r.status, r.json()),
        (200, json!({"node_id": "n1", "state": "draining"}))
    );
    register(&cp, "n1", "http://192.168.8.154:8766").await;
    let nodes = get(cp.port, "/nodes").await.json();
    assert_eq!(
        nodes[0]["state"], "draining",
        "a heartbeat must not undo operator state"
    );

    for (path, body, status, expected) in [
        (
            "/api/nodes/",
            r#"{"state":"active"}"#,
            400,
            json!({"error": "node_id required"}),
        ),
        ("/api/nodes/n1", "nope", 400, json!({"error": "bad json"})),
        (
            "/api/nodes/n1",
            r#"{"state":"gone"}"#,
            400,
            json!({"error": "state must be one of: active, disabled, draining"}),
        ),
        (
            "/api/nodes/ghost",
            r#"{"state":"active"}"#,
            404,
            json!({"error": "no such node: ghost"}),
        ),
        // C79 (#21): the query is not part of the id (v0.9.7: 404 "n1?x").
        (
            "/api/nodes/n1?x",
            r#"{"state":"active"}"#,
            200,
            json!({"node_id": "n1", "state": "active"}),
        ),
    ] {
        let r = call(cp.port, "PATCH", path, &[], body).await;
        assert_eq!((r.status, r.json()), (status, expected), "{path} {body}");
    }
    // Non-PATCH node subroutes: only llama_cpp/auto-restart are proxied.
    // (n1's URL is not loopback, so the proxy is exercised on an unknown
    // node; the parity suite covers forwarding.)
    assert_eq!(get(cp.port, "/api/nodes/n1").await.status, 404);
    let r = get(cp.port, "/api/nodes/ghost/llama_cpp/installed").await;
    assert_eq!(
        (r.status, r.json()),
        (404, json!({"error": "no agent for node_id: ghost"}))
    );
}

#[tokio::test]
async fn inventory_refresh_and_gpu_usage_view() {
    let cp = start_cp(AuthConfig::default()).await;
    let payload = json!({
        "node_id": "gpu", "hostname": "gpu-host", "agent_url": "http://10.0.0.2:8766",
        "agent_version": "0.9.7", "auto_restart": true, "runtime": {"llama_server": {"build": 1}},
        "hardware": {
            "gpus": [
                {"index": 0, "total_mb": 24000, "free_mb": 4000, "power_draw_w": 100, "temp_c": 50},
                {"index": 1, "total_mb": 16000, "free_mb": 16000, "used_mb": 10}
            ],
            "ram_free_mb": 1000, "cpu_temp_c": 40, "disks": [{"path": "/", "free_mb": 5}]
        },
        "models": [{"alias": "a", "path": "/m/a.gguf", "size_mb": 10}, {"alias": "b", "path": "/m/b.gguf", "size_mb": 20}],
        "unmanaged_processes": [
            {"pid": 7, "process_name": "x", "vram_mb": 100, "gpu_index": 0, "ports": [1]},
            {"pid": 7, "process_name": "x", "vram_mb": 50, "gpu_index": 1}
        ],
        "local_services": [{"name": "svc", "port": 18093, "health_path": "/healthz"}, {"name": "BAD", "port": 1}],
        "service_vram": [{"id": "s1", "profile": "chat", "port": 18080, "state": "running", "vram_mb": {"0": 15000}, "vram_total_mb": 15000, "uptime_s": 100, "profile_fp": "abc", "gpus": [0]}],
        "gpu_usage": [{"index": 0}]
    });
    let r = post(cp.port, "/register", &payload).await;
    assert_eq!(
        (r.status, r.json()["catalog_count"].clone()),
        (200, json!(2))
    );
    let nodes = get(cp.port, "/nodes").await.json();
    let node = &nodes[0];
    assert_eq!(node["auto_restart"], true);
    assert_eq!(node["agent_version"], "0.9.7");
    assert_eq!(node["runtime"], json!({"llama_server": {"build": 1}}));
    assert_eq!(
        node["local_services"],
        json!([{"name": "svc", "description": "", "program": "", "port": 18093, "health_path": "/healthz", "vram_mb": 0, "startup_timeout_s": 60}])
    );
    let gpu0 = &node["hardware"]["gpus"][0];
    assert_eq!(gpu0["used_mb"], 20000);
    assert_eq!(gpu0["services_mb"], 15000);
    assert_eq!(gpu0["other_mb"], 5000);
    assert_eq!(
        gpu0["services"],
        json!([{"id": "s1", "profile": "chat", "port": 18080, "mb": 15000, "state": "running"}])
    );
    assert_eq!(node["hardware"]["gpus"][1]["used_mb"], 10);

    {
        let db = cp.app.db();
        let count = |sql: &str| db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(
            count("select count(*) from node_models where node_id = 'gpu'"),
            2
        );
        assert_eq!(
            count("select vram_mb from node_unmanaged_procs where pid = 7"),
            150
        );
        assert_eq!(
            count("select count(*) from node_samples where node_id = 'gpu'"),
            7
        );
        assert_eq!(
            count("select total_mb from profile_vram where key = 'chat'"),
            15000
        );
    }

    // A heartbeat without the optional fields: catalog replaced, version and
    // auto_restart kept (coalesce), local services cleared.
    let r = post(
        cp.port,
        "/register",
        &json!({"node_id": "gpu", "hostname": "gpu-host", "agent_url": "http://10.0.0.2:8766", "models": [{"alias": "c", "path": "/m/c", "size_mb": 1}]}),
    )
    .await;
    assert_eq!(r.status, 200);
    let node = &get(cp.port, "/nodes").await.json()[0];
    assert_eq!(
        (&node["agent_version"], &node["auto_restart"]),
        (&json!("0.9.7"), &json!(true))
    );
    assert_eq!(node["local_services"], json!([]));
    let aliases: Vec<String> = cp
        .app
        .db()
        .prepare("select alias from node_models where node_id = 'gpu'")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(aliases, ["c"]);

    // Fixed release defect C81 (#19): a GPU entry without index or total_mb
    // is stored as sent, answers 200 (v0.9.7: 500 after the upsert) and is
    // left out of GET /nodes (v0.9.7: 500 for every later listing);
    // nodes_survive_malformed_hardware_c81 covers the shapes.
    let r = post(
        cp.port,
        "/register",
        &json!({"node_id": "bad", "hostname": "h", "hardware": {"gpus": [{"free_mb": 1}]}}),
    )
    .await;
    assert_eq!(r.status, 200);
    let stored: String = cp
        .app
        .db()
        .query_row(
            "select hardware_json from nodes where node_id = 'bad'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stored, r#"{"gpus":[{"free_mb":1}]}"#);
    let r = get(cp.port, "/nodes").await;
    assert_eq!(r.status, 200);
    let nodes = r.json();
    let bad = nodes
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["node_id"] == "bad")
        .unwrap();
    assert_eq!(bad["hardware"], json!({"gpus": []}));
}

/// Fixed release defect C81 (#19): one node's malformed hardware no longer
/// fails its heartbeat or `GET /nodes` (and MCP `list_nodes`) for the
/// whole fleet. Well-formed nodes and entries are listed as before; the
/// unreadable GPU entries, samples and service attributions are left out.
#[tokio::test]
async fn nodes_survive_malformed_hardware_c81() {
    let cp = start_cp(AuthConfig::default()).await;
    let good = json!({
        "node_id": "good", "hostname": "g", "agent_url": "http://127.0.0.1:1",
        "hardware": {"gpus": [{"index": 0, "total_mb": 24000, "free_mb": 4000}]},
        "service_vram": [{"id": "s1", "profile": "chat", "port": 18080, "state": "running",
                          "vram_mb": {"0": 15000}, "vram_total_mb": 15000, "uptime_s": 1}],
        "gpu_usage": [{"index": 0, "used_mb": 20000}]
    });
    assert_eq!(post(cp.port, "/register", &good).await.status, 200);
    let good_view = json!([{"index": 0, "total_mb": 24000, "free_mb": 4000, "used_mb": 20000,
        "services": [{"id": "s1", "profile": "chat", "port": 18080, "mb": 15000, "state": "running"}],
        "services_mb": 15000, "other_mb": 5000}]);
    let listed = |nodes: &Value, id: &str| {
        nodes
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["node_id"] == id)
            .cloned()
            .unwrap()
    };
    // Each of these heartbeats is a 500 on v0.9.7 (after the node row is
    // written) or makes every later GET /nodes a 500.
    let cases = [
        (
            json!({"gpus": [{"index": 0, "free_mb": 1}, {"index": 1, "total_mb": 8, "free_mb": 2},
                            {"free_mb": 3}, {"index": 2, "total_mb": "x", "free_mb": 1},
                            {"index": 3, "used_mb": "lots"}, "gpu", 5],
                   "disks": [{"path": "/"}, {"path": "/m", "free_mb": 9}],
                   "ram_free_mb": {"x": 1}}),
            json!([{"index": 1, "total_mb": 8, "free_mb": 2, "used_mb": 6}]),
        ),
        (json!({"gpus": "ab"}), json!([])),
        (json!({"gpus": 5}), json!([])),
    ];
    for (hardware, gpus) in cases {
        let body = json!({"node_id": "bad", "hostname": "b", "hardware": hardware});
        let r = post(cp.port, "/register", &body).await;
        assert_eq!(r.status, 200, "{hardware}");
        let r = get(cp.port, "/nodes").await;
        assert_eq!(r.status, 200, "{hardware}");
        let nodes = r.json();
        assert_eq!(listed(&nodes, "good")["hardware"]["gpus"], good_view);
        let mut want = hardware.clone();
        want["gpus"] = gpus;
        assert_eq!(listed(&nodes, "bad")["hardware"], want, "{hardware}");
    }
    // Only the readable samples were stored: every GPU with an index and
    // a free_mb (GPU 2 is sampled although it cannot be listed) and the
    // /m disk.
    let samples: Vec<(String, Option<String>, i64)> = cp
        .app
        .db()
        .prepare(
            "select metric, series, value from node_samples where node_id = 'bad' \
             order by metric, series",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        samples,
        [
            ("disk_free_mb".to_owned(), Some("/m".to_owned()), 9),
            ("gpu_free_mb".to_owned(), Some("0".to_owned()), 1),
            ("gpu_free_mb".to_owned(), Some("1".to_owned()), 2),
            ("gpu_free_mb".to_owned(), Some("2".to_owned()), 1),
        ]
    );
    // A hardware that is not an object is listed as sent; a stored
    // hardware_json that is not JSON is listed as {}.
    let body = json!({"node_id": "bad", "hostname": "b", "hardware": []});
    assert_eq!(post(cp.port, "/register", &body).await.status, 200);
    assert_eq!(
        listed(&get(cp.port, "/nodes").await.json(), "bad")["hardware"],
        json!([])
    );
    exec(
        &cp,
        "update nodes set hardware_json = 'not json' where node_id = 'bad'",
    );
    let nodes = get(cp.port, "/nodes").await.json();
    assert_eq!(listed(&nodes, "bad")["hardware"], json!({}));
    assert_eq!(listed(&nodes, "good")["hardware"]["gpus"], good_view);
    // A service_vram entry that cannot be read is not attributed; the GPU stays.
    let mut heartbeat = good.clone();
    heartbeat["service_vram"]
        .as_array_mut()
        .unwrap()
        .extend([json!("junk"), json!({"id": "s2", "vram_mb": {"0": 10}})]);
    assert_eq!(post(cp.port, "/register", &heartbeat).await.status, 200);
    let nodes = get(cp.port, "/nodes").await.json();
    assert_eq!(listed(&nodes, "good")["hardware"]["gpus"], good_view);
    // MCP list_nodes shares the handler.
    let r = post(
        cp.port,
        "/mcp",
        &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": "list_nodes", "arguments": {}}}),
    )
    .await;
    assert_eq!(r.status, 200);
    assert!(r.json()["result"]["isError"] != json!(true), "{}", r.body);
}

/// C25 (old deviation 2): JSON keys are sorted in non-profile bodies and
/// stored JSON columns (v0.9.7 keeps insertion order). A heartbeat whose
/// `hardware` and `runtime` objects arrive with keys out of order is stored
/// sorted, and `GET /nodes` serves them sorted. The body is sent as raw
/// text: `json!` would already sort it.
#[tokio::test]
async fn c25_json_keys_are_sorted_in_stored_columns_and_bodies() {
    let cp = start_cp(AuthConfig::default()).await;
    let body = r#"{"node_id":"z","hostname":"z",
        "runtime":{"zeta":1,"alpha":{"y":2,"b":3},"mid":[{"q":1,"c":2}]},
        "hardware":{"ram_total_mb":64,"cpu_cores":8,"gpus":[]}}"#;
    let r = call(cp.port, "POST", "/register", &[], body).await;
    assert_eq!(r.status, 200, "{}", r.body);

    let (hardware, runtime): (String, String) = cp
        .app
        .db()
        .query_row(
            "select hardware_json, runtime_json from nodes where node_id = 'z'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let sorted_runtime = r#"{"alpha":{"b":3,"y":2},"mid":[{"c":2,"q":1}],"zeta":1}"#;
    assert_eq!(hardware, r#"{"cpu_cores":8,"gpus":[],"ram_total_mb":64}"#);
    assert_eq!(runtime, sorted_runtime);

    let r = get(cp.port, "/nodes").await;
    assert_eq!(r.status, 200);
    assert!(r.body.contains(sorted_runtime), "{}", r.body);
    let at = |key: &str| {
        r.body
            .find(&format!("\"{key}\":"))
            .unwrap_or_else(|| panic!("{key}: {}", r.body))
    };
    // Members of the node object and of `hardware`, each in sorted order.
    let node_keys = [
        "agent_url",
        "hardware",
        "hostname",
        "node_id",
        "runtime",
        "state",
    ];
    let positions: Vec<usize> = node_keys.iter().map(|k| at(k)).collect();
    assert!(
        positions.is_sorted(),
        "{node_keys:?} {positions:?}: {}",
        r.body
    );
    let positions = [at("cpu_cores"), at("gpus"), at("ram_total_mb")];
    assert!(positions.is_sorted(), "{}", r.body);
}

#[tokio::test]
async fn staleness_gates_live_nodes_and_fanout() {
    let cp = start_cp(AuthConfig::default()).await;
    let agent = Fake::start().await;
    agent.set(
        "/services",
        200,
        r#"[{"id":"s","profile":"p","alive":true,"port":1}]"#,
    );
    register(&cp, "fresh", &agent.url()).await;
    register(&cp, "old", &agent.url()).await;
    register(&cp, "off", &agent.url()).await;
    exec(
        &cp,
        "update nodes set last_seen_at = datetime('now', '-91 seconds') where node_id = 'old'",
    );
    exec(
        &cp,
        "update nodes set state = 'disabled' where node_id = 'off'",
    );
    {
        let db = cp.app.db();
        assert!(registry::node_is_live(&db, 90, "fresh").unwrap());
        assert!(!registry::node_is_live(&db, 90, "old").unwrap());
        assert!(!registry::node_is_live(&db, 90, "off").unwrap());
        assert!(!registry::node_is_live(&db, 90, "ghost").unwrap());
        assert!(registry::node_is_live(&db, 120, "old").unwrap());
    }
    // The fan-out ignores operator state but honors staleness.
    let r = get(cp.port, "/services").await;
    let nodes: Vec<Value> = r
        .json()
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["node_id"].clone())
        .collect();
    assert_eq!(nodes, [json!("fresh"), json!("off")]);
    // Stale nodes still appear in /nodes with their persisted state.
    let listed = get(cp.port, "/nodes").await.json();
    assert_eq!(listed.as_array().unwrap().len(), 3);
}

/// `(state, up)` of one node in `GET /nodes`.
async fn node_state_and_up(cp: &Cp, node: &str) -> (Value, Value) {
    let listed = get(cp.port, "/nodes").await.json();
    let n = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["node_id"] == node)
        .unwrap_or_else(|| panic!("{node} not in /nodes: {listed}"))
        .clone();
    (n["state"].clone(), n["up"].clone())
}

#[tokio::test]
async fn nodes_report_liveness_next_to_operator_state_c95() {
    let cp = start_cp(AuthConfig::default()).await;
    let agent = Fake::start().await;
    register(&cp, "n1", &agent.url()).await;
    register(&cp, "n1", &agent.url()).await; // a heartbeat
    assert_eq!(
        node_state_and_up(&cp, "n1").await,
        (json!("active"), json!(true))
    );
    // Past the 90 s heartbeat window: still administratively active, not up
    // (v0.9.7 shows only `"state": "active"` here).
    exec(
        &cp,
        "update nodes set last_seen_at = datetime('now', '-91 seconds') where node_id = 'n1'",
    );
    assert_eq!(
        node_state_and_up(&cp, "n1").await,
        (json!("active"), json!(false))
    );
    // A heartbeat brings it back up.
    register(&cp, "n1", &agent.url()).await;
    assert_eq!(
        node_state_and_up(&cp, "n1").await,
        (json!("active"), json!(true))
    );

    // Disabled but heartbeating: the two fields are independent.
    register(&cp, "off", &agent.url()).await;
    let r = call(
        cp.port,
        "PATCH",
        "/api/nodes/off",
        &[],
        r#"{"state":"disabled"}"#,
    )
    .await;
    assert_eq!(r.status, 200);
    register(&cp, "off", &agent.url()).await;
    assert_eq!(
        node_state_and_up(&cp, "off").await,
        (json!("disabled"), json!(true))
    );

    // MCP list_nodes wraps the same handler.
    let (is_error, text) = tool(cp.port, &[], "list_nodes", json!({})).await;
    assert_ne!(is_error, json!(true), "{text}");
    let via_mcp: Value = serde_json::from_str(&text).unwrap();
    let mut ups: Vec<String> = via_mcp
        .as_array()
        .unwrap()
        .iter()
        .map(|n| format!("{} {} {}", n["node_id"], n["state"], n["up"]))
        .collect();
    ups.sort();
    assert_eq!(ups, [r#""n1" "active" true"#, r#""off" "disabled" true"#]);

    // The same rule as the SSE snapshot's `up`.
    exec(
        &cp,
        "update nodes set last_seen_at = datetime('now', '-91 seconds') where node_id = 'n1'",
    );
    let state = get(cp.port, "/api/state").await.json();
    let sse_up: Vec<(Value, Value)> = state["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| (n["node_id"].clone(), n["up"].clone()))
        .collect();
    for (id, up) in sse_up {
        let (_, nodes_up) = node_state_and_up(&cp, id.as_str().unwrap()).await;
        assert_eq!(nodes_up, up, "/nodes and /api/state disagree on {id}");
    }
}

#[tokio::test]
async fn services_fanout_keeps_cached_rows_tagged_stale() {
    let cp = start_cp(AuthConfig::default()).await;
    let a = Fake::start().await;
    let b = Fake::start().await;
    a.set(
        "/services",
        200,
        r#"[{"id":"s1","profile":"chat","alive":true,"port":18080,"node_id":"spoof"}]"#,
    );
    b.set("/services", 500, "{}");
    register(&cp, "a", &a.url()).await;
    register(&cp, "b", &b.url()).await;

    let r = get(cp.port, "/services").await;
    assert_eq!(r.status, 200);
    assert_eq!(
        r.json(),
        json!([{"id": "s1", "profile": "chat", "alive": true, "port": 18080, "node_id": "a"}])
    );
    assert_eq!(r.headers["x-witchgrid-unreachable"], "b");
    assert!(!r.headers.contains_key("x-witchgrid-stale"));

    a.set("/services", 503, "busy");
    let r = get(cp.port, "/services").await;
    let rows = r.json();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["stale"], true);
    assert_eq!(rows[0]["node_id"], "a");
    assert!(rows[0]["stale_as_of"].as_str().unwrap().len() == 19);
    assert_eq!(r.headers["x-witchgrid-unreachable"], "a,b");
    assert_eq!(r.headers["x-witchgrid-stale"], "a");

    // A malformed listing is unreachable and does not replace the cache.
    a.set("/services", 200, r#"{"not":"a list"}"#);
    let r = get(cp.port, "/services").await;
    assert_eq!(r.json()[0]["id"], "s1");
    assert_eq!(r.headers["x-witchgrid-stale"], "a");
}

#[tokio::test]
async fn stop_forwards_grace_and_report_to_the_owning_agent() {
    let auth = AuthConfig {
        shared_secret: "s3cret".into(),
        ..AuthConfig::default()
    };
    let cp = start_cp(auth).await;
    let agent = Fake::start().await;
    agent.set("/services/stop", 200, r#"{"gone":true,"killed":false}"#);
    let bearer = [("Authorization", "Bearer s3cret")];
    let r = call(
        cp.port,
        "POST",
        "/register",
        &bearer,
        &json!({"node_id": "wan", "hostname": "merlin", "agent_url": agent.url()}).to_string(),
    )
    .await;
    assert_eq!(r.status, 200);

    let stop = json!({"id": "svc-1", "node_id": "wan", "grace_s": 45, "report": true});
    let r = call(
        cp.port,
        "POST",
        "/services/stop",
        &bearer,
        &stop.to_string(),
    )
    .await;
    assert_eq!(
        (r.status, r.json()),
        (200, json!({"gone": true, "killed": false}))
    );
    let seen = agent.seen("/services/stop");
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0.as_deref(), Some("Bearer s3cret"));
    // APPROVED DEVIATION: v0.9.7 forwards only {"id"} (plus _auth_token).
    assert_eq!(
        serde_json::from_str::<Value>(&seen[0].1).unwrap(),
        json!({"id": "svc-1", "grace_s": 45, "report": true, "_auth_token": "s3cret"})
    );

    // Absent options are not invented.
    let r = call(
        cp.port,
        "POST",
        "/services/stop",
        &bearer,
        r#"{"id":"svc-2","node_id":"wan"}"#,
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(
        serde_json::from_str::<Value>(&agent.seen("/services/stop")[1].1).unwrap(),
        json!({"id": "svc-2", "_auth_token": "s3cret"})
    );

    // Status and body pass through, including an empty 204.
    agent.set("/services/stop", 204, "");
    let r = call(
        cp.port,
        "POST",
        "/services/stop",
        &bearer,
        r#"{"id":"x","node_id":"wan"}"#,
    )
    .await;
    assert_eq!((r.status, r.body.as_str()), (204, ""));
    assert!(!r.headers.contains_key("content-type"));
    agent.set("/services/stop", 404, r#"{"error":"no running service x"}"#);
    let r = call(
        cp.port,
        "POST",
        "/services/stop",
        &bearer,
        r#"{"id":"x","node_id":"wan"}"#,
    )
    .await;
    assert_eq!(
        (r.status, r.json()),
        (404, json!({"error": "no running service x"}))
    );

    for (body, status, expected) in [
        (
            r#"{"id":"x"}"#,
            400,
            json!({"error": "id+node_id required"}),
        ),
        (
            r#"{"id":"x","node_id":"ghost"}"#,
            404,
            json!({"error": "no agent for node_id: ghost"}),
        ),
        (
            r#"{"id":"x","node_id":7}"#,
            404,
            json!({"error": "no agent for node_id: 7"}),
        ),
    ] {
        let r = call(cp.port, "POST", "/services/stop", &bearer, body).await;
        assert_eq!((r.status, r.json()), (status, expected), "{body}");
    }
    let r = call(cp.port, "POST", "/services/stop", &bearer, "nope").await;
    assert_eq!(r.status, 500);
    let r = call(
        cp.port,
        "POST",
        "/services/stop",
        &[],
        r#"{"id":"x","node_id":"wan"}"#,
    )
    .await;
    assert_eq!(r.status, 401);

    // A dead agent is a 502 with the transport error.
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead = format!("http://127.0.0.1:{}", closed.local_addr().unwrap().port());
    drop(closed);
    call(
        cp.port,
        "POST",
        "/register",
        &bearer,
        &json!({"node_id": "dead", "hostname": "d", "agent_url": dead}).to_string(),
    )
    .await;
    let r = call(
        cp.port,
        "POST",
        "/services/stop",
        &bearer,
        r#"{"id":"x","node_id":"dead"}"#,
    )
    .await;
    assert_eq!(r.status, 502);
    assert!(
        r.json()["error"]
            .as_str()
            .unwrap()
            .starts_with("agent unreachable: ")
    );
}

#[tokio::test]
async fn resolve_and_ready_select_engine_health_paths() {
    let cp = start_cp(AuthConfig::default()).await;
    let workload = Fake::start().await;
    let agent = Fake::start().await;
    let other = Fake::start().await;
    let w = workload.port;
    agent.set(
        "/services",
        200,
        json!([
            {"profile": "chat", "alive": false, "port": 1},
            {"profile": "chat", "alive": true, "port": w},
            {"profile": "image", "alive": true, "port": w},
            {"profile": "stt", "alive": true, "port": w},
            {"profile": "tts", "alive": true, "port": w},
            {"profile": "voice", "alive": true, "port": w},
            {"profile": "nodecl", "alive": true, "port": w},
            {"profile": "unknown", "alive": true, "port": w}
        ])
        .to_string(),
    );
    register(&cp, "box", &agent.url()).await;
    // Another (stale) node advertises the local declaration.
    let other_reg = json!({"node_id": "decl", "hostname": "d", "agent_url": other.url(),
        "local_services": [{"name": "riko-voice", "port": 18093, "health_path": "/ready-test"}]});
    post(cp.port, "/register", &other_reg).await;
    exec(
        &cp,
        "update nodes set last_seen_at = datetime('now', '-500 seconds') where node_id = 'decl'",
    );
    exec(
        &cp,
        r#"insert into profiles (name, profile_json, version, created_at, updated_at) values
           ('chat', '{"binary":"llama-server"}', 3, 'x', 'x'),
           ('image', '{"binary":"sd-server"}', 1, 'x', 'x'),
           ('stt', '{"binary":"whisper-server"}', 1, 'x', 'x'),
           ('tts', '{"binary":"piper"}', 1, 'x', 'x'),
           ('voice', '{"binary":"local","local_service":"riko-voice"}', 1, 'x', 'x'),
           ('nodecl', '{"binary":"local","local_service":"missing"}', 1, 'x', 'x');
           insert into profile_aliases values ('lily', 'chat', 'x', 'x');"#,
    );

    let r = get(cp.port, "/resolve/lily/extra").await;
    assert_eq!(
        (r.status, r.json()),
        (
            200,
            json!({"profile": "chat", "alias": "lily", "host": "127.0.0.1", "port": w, "base_url": format!("http://127.0.0.1:{w}")})
        )
    );
    let r = get(cp.port, "/resolve/ghost").await;
    assert_eq!(
        (r.status, r.json()),
        (
            404,
            json!({"error": "no running service for profile", "profile": "ghost", "alias": "ghost"})
        )
    );
    assert_eq!(get(cp.port, "/resolve/").await.status, 400);
    assert_eq!(get(cp.port, "/resolve//x").await.status, 400);

    let cases = [
        ("lily", "/health"),
        ("image", "/sdapi/v1/options"),
        ("stt", "/"),
        ("tts", "/"),
        ("voice", "/ready-test"),
        ("nodecl", "/health"),
        ("unknown", "/health"),
    ];
    for (profile, path) in cases {
        workload.set(path, 503, "loading");
        let r = get(cp.port, &format!("/api/ready/{profile}")).await;
        assert_eq!(
            (r.status, r.json()),
            (
                200,
                json!({"ready": false, "phase": "loading", "host": "127.0.0.1", "port": w})
            ),
            "{profile}"
        );
        workload.set(path, 200, "ok");
        let r = get(cp.port, &format!("/api/ready/{profile}")).await;
        assert_eq!(r.json()["phase"], "ready", "{profile} via {path}");
        workload.set(path, 404, "");
    }
    let r = get(cp.port, "/api/ready/ghost").await;
    assert_eq!(
        (r.status, r.json()),
        (200, json!({"ready": false, "phase": "no-service"}))
    );
    assert_eq!(get(cp.port, "/api/ready/").await.status, 400);
    // Readiness probes carry no bearer.
    assert!(
        workload
            .seen("/health")
            .iter()
            .all(|(auth, _)| auth.is_none())
    );
}

#[tokio::test]
async fn auth_tiers_with_shared_secret() {
    let cp = start_cp(AuthConfig {
        shared_secret: "s3cret".into(),
        protect_read: false,
        protect_inference: false,
    })
    .await;
    let r = get(cp.port, "/healthz").await;
    assert_eq!(r.status, 200);
    assert_eq!(get(cp.port, "/nodes").await.status, 200);
    assert_eq!(get(cp.port, "/resolve/x").await.status, 404);
    let r = get(cp.port, "/services").await;
    assert_eq!(
        (r.status, r.body.as_str()),
        (401, r#"{"error":"unauthorized"}"#)
    );
    assert_eq!(r.headers["www-authenticate"], r#"Bearer realm="witchgrid""#);
    assert_eq!(r.headers["content-type"], "application/json");
    let reg = r#"{"node_id":"n","hostname":"h"}"#;
    assert_eq!(
        call(cp.port, "POST", "/register", &[], reg).await.status,
        401
    );
    assert_eq!(
        call(
            cp.port,
            "POST",
            "/register",
            &[("Authorization", "Bearer wrong")],
            reg
        )
        .await
        .status,
        401
    );
    assert_eq!(
        call(
            cp.port,
            "POST",
            "/register",
            &[("Authorization", "Bearer s3cret")],
            reg
        )
        .await
        .status,
        200
    );
    let body = r#"{"node_id":"n","hostname":"h","_auth_token":"s3cret"}"#;
    assert_eq!(
        call(cp.port, "POST", "/register", &[], body).await.status,
        200
    );
    assert_eq!(
        call(
            cp.port,
            "PATCH",
            "/api/nodes/n",
            &[],
            r#"{"state":"active"}"#
        )
        .await
        .status,
        401
    );
    // Unknown routes are 404 before auth.
    assert_eq!(get(cp.port, "/nope").await.status, 404);

    let gated = start_cp(AuthConfig {
        shared_secret: "s3cret".into(),
        protect_read: true,
        protect_inference: false,
    })
    .await;
    assert_eq!(get(gated.port, "/nodes").await.status, 401);
    assert_eq!(get(gated.port, "/api/ready/x").await.status, 401);
    assert_eq!(get(gated.port, "/healthz").await.status, 200);
    assert_eq!(
        call(
            gated.port,
            "GET",
            "/nodes",
            &[("Authorization", "Bearer s3cret")],
            ""
        )
        .await
        .status,
        200
    );
}

#[tokio::test]
async fn database_uses_release_pragmas_and_file_location() {
    let cp = start_cp(AuthConfig::default()).await;
    let path = cp.app.config.db_path();
    assert!(path.ends_with("witchgrid.db"));
    let other = rusqlite::Connection::open(&path).unwrap();
    let mode: String = other
        .query_row("pragma journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    let timeout: i64 = cp
        .app
        .db()
        .query_row("pragma busy_timeout", [], |r| r.get(0))
        .unwrap();
    assert_eq!(timeout, 5000);
    let sync: i64 = cp
        .app
        .db()
        .query_row("pragma synchronous", [], |r| r.get(0))
        .unwrap();
    assert_eq!(sync, 1);
}

// ── /v1/llama proxy, auto-spawn and readiness ─────────────────────────

/// What a fake workload does with a request whose path is not a health path.
#[derive(Clone)]
enum Act {
    /// Answer with this status, content type and body.
    Json(u16, &'static str, String),
    /// Send SSE headers, then each event after `delay`; with `die_after`,
    /// close the connection before that event.
    Sse {
        events: Vec<String>,
        delay: Duration,
        die_after: Option<usize>,
    },
    /// Accept and say nothing until the client goes away.
    Silent,
    /// Send these bytes, then close.
    Raw(&'static [u8]),
}

#[derive(Default)]
struct WorkloadState {
    requests: Vec<Vec<u8>>,
    health_probes: usize,
    /// When `/health` (and the other engine paths) start answering 200.
    ready_at: Option<Instant>,
    /// Set when a streamed write failed because the CP closed the socket.
    send_failed_after: Option<usize>,
}

/// A raw-socket fake inference workload on loopback.
#[derive(Clone)]
struct Workload {
    port: u16,
    act: Arc<Mutex<Act>>,
    state: Arc<Mutex<WorkloadState>>,
}

impl Workload {
    async fn start(act: Act) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let w = Workload {
            port,
            act: Arc::new(Mutex::new(act)),
            state: Arc::new(Mutex::new(WorkloadState::default())),
        };
        let server = w.clone();
        tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    return;
                };
                let w = server.clone();
                tokio::spawn(async move { w.serve(socket).await });
            }
        });
        w
    }

    async fn serve(&self, mut socket: TcpStream) {
        let mut raw = Vec::new();
        let mut chunk = [0u8; 4096];
        let head_end = loop {
            if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                break end;
            }
            match socket.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => raw.extend_from_slice(&chunk[..n]),
            }
        };
        let head = String::from_utf8_lossy(&raw[..head_end]).into_owned();
        let length = head
            .lines()
            .filter_map(|l| l.split_once(':'))
            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .map_or(0, |(_, v)| v.trim().parse::<usize>().unwrap());
        while raw.len() < head_end + 4 + length {
            match socket.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => raw.extend_from_slice(&chunk[..n]),
            }
        }
        let path = head.split(' ').nth(1).unwrap_or("").to_owned();
        if matches!(path.as_str(), "/health" | "/sdapi/v1/options" | "/ready-x") {
            let ready = {
                let mut state = self.state.lock().unwrap();
                state.health_probes += 1;
                state.ready_at.is_some_and(|at| Instant::now() >= at)
            };
            let reply: &[u8] = if ready {
                b"HTTP/1.1 200 OK\r\nContent-Length: 15\r\n\r\n{\"status\":\"ok\"}"
            } else {
                b"HTTP/1.1 503 X\r\nContent-Length: 7\r\n\r\nloading"
            };
            let _ = socket.write_all(reply).await;
            return;
        }
        self.state.lock().unwrap().requests.push(raw);
        let act = self.act.lock().unwrap().clone();
        match act {
            Act::Json(status, content_type, body) => {
                let reply = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: {content_type}\r\nX-Upstream: 1\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            }
            Act::Sse {
                events,
                delay,
                die_after,
            } => {
                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
                    .await;
                for (i, event) in events.iter().enumerate() {
                    if die_after == Some(i) {
                        return;
                    }
                    if socket.write_all(event.as_bytes()).await.is_err() {
                        self.state.lock().unwrap().send_failed_after = Some(i);
                        return;
                    }
                    tokio::time::sleep(delay).await;
                }
            }
            Act::Silent => {
                let _ = socket.read(&mut chunk).await;
            }
            Act::Raw(bytes) => {
                let _ = socket.write_all(bytes).await;
            }
        }
    }

    fn requests(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap()
            .requests
            .iter()
            .map(|r| String::from_utf8_lossy(r).into_owned())
            .collect()
    }

    fn ready_in(&self, delay: Duration) {
        self.state.lock().unwrap().ready_at = Some(Instant::now() + delay);
    }

    fn probes(&self) -> usize {
        self.state.lock().unwrap().health_probes
    }
}

/// Send a raw request and return the response head plus every body piece
/// with its arrival time. The Rust CP streams with chunked framing, which
/// is decoded here.
async fn stream_call(port: u16, path: &str, body: &str) -> (String, Vec<(Duration, String)>) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let started = Instant::now();
    let mut raw = Vec::new();
    let mut arrivals = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                raw.extend_from_slice(&chunk[..n]);
                arrivals.push((started.elapsed(), raw.len()));
            }
        }
    }
    let text = String::from_utf8(raw).unwrap();
    let (head, mut rest) = text.split_once("\r\n\r\n").unwrap();
    let head_len = head.len() + 4;
    let mut pieces = Vec::new();
    if head.to_lowercase().contains("transfer-encoding: chunked") {
        let mut offset = head_len;
        while let Some((size, after)) = rest.split_once("\r\n") {
            let size = usize::from_str_radix(size.trim(), 16).unwrap();
            if size == 0 {
                break;
            }
            offset += rest.len() - after.len();
            let when = arrivals
                .iter()
                .find(|(_, len)| *len >= offset + size)
                .map(|(t, _)| *t)
                .unwrap();
            pieces.push((when, after[..size].to_owned()));
            offset += size + 2;
            rest = &after[size + 2..];
        }
    } else if !rest.is_empty() {
        pieces.push((arrivals.last().unwrap().0, rest.to_owned()));
    }
    (head.to_owned(), pieces)
}

fn header<'a>(reply: &'a Reply, name: &str) -> Option<&'a str> {
    reply.headers.get(name).map(String::as_str)
}

async fn agent_with_listing(cp: &Cp, listing: Value) -> Fake {
    let agent = Fake::start().await;
    agent.set("GET /services", 200, listing.to_string());
    agent.set("/port_check", 200, r#"{"available":true}"#);
    assert_eq!(register(cp, "box", &agent.url()).await.status, 200);
    agent
}

async fn create_profile(cp: &Cp, name: &str, profile: Value) {
    let r = post(
        cp.port,
        "/api/profiles",
        &json!({"name": name, "profile": profile}),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
}

#[tokio::test]
async fn llama_proxy_forwards_buffered_requests_to_the_running_service() {
    let cp = start_cp(AuthConfig::default()).await;
    let work = Workload::start(Act::Json(201, "text/plain", "plain-text".into())).await;
    let agent = agent_with_listing(
        &cp,
        json!([{"profile": "chat", "alive": false, "port": 1},
               {"profile": "gone", "alive": false, "port": 1},
               {"profile": "chat", "alive": true, "port": work.port}]),
    )
    .await;
    exec(
        &cp,
        "insert into profile_aliases values ('lily', 'chat', 'x', 'x')",
    );
    let r = call(
        cp.port,
        "POST",
        "/v1/llama/lily/v1/chat/completions?a=1&b=2",
        &[("Authorization", "Bearer zz"), ("X-Custom", "y")],
        r#"{"x":1}"#,
    )
    .await;
    // Status, body and the upstream's end-to-end headers pass through
    // (C77, #37: v0.9.7 relabels it application/json and drops the rest).
    assert_eq!((r.status, r.body.as_str()), (201, "plain-text"));
    assert_eq!(header(&r, "content-type"), Some("text/plain"));
    assert_eq!(header(&r, "x-upstream"), Some("1"));
    assert_eq!(header(&r, "content-length"), Some("10"));
    // The client's end-to-end headers go upstream, Host names the
    // workload, and the CP adds no Origin or User-Agent (C77, #43).
    let seen = work.requests();
    assert_eq!(
        seen[0],
        format!(
            "POST /v1/chat/completions?a=1&b=2 HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\
             x-custom: y\r\nContent-Type: application/json\r\n\
             Connection: close\r\nContent-Length: 7\r\n\r\n{{\"x\":1}}",
            work.port
        )
    );
    // No body, an explicit zero length (the client framed it); a bare
    // profile maps to "/".
    let r = call(cp.port, "GET", "/v1/llama/chat", &[], "").await;
    assert_eq!(r.status, 201);
    assert!(work.requests()[1].starts_with("GET / HTTP/1.1\r\n"));
    assert!(work.requests()[1].contains("Content-Length: 0\r\n"));
    assert!(!work.requests()[1].contains("Content-Type"));
    // A query straight after the profile is forwarded on "/" (C77, #40:
    // v0.9.7 looks up a profile named "chat?x=1").
    let r = call(cp.port, "GET", "/v1/llama/chat?x=1", &[], "").await;
    assert_eq!(r.status, 201);
    assert!(work.requests()[2].starts_with("GET /?x=1 HTTP/1.1\r\n"));
    // A name that is neither a profile nor an alias is a 404 naming it.
    let r = call(cp.port, "POST", "/v1/llama/ghost/x?y", &[], "{}").await;
    assert_eq!(
        (r.status, r.json()),
        (
            404,
            json!({"error": "unknown profile: ghost", "profile": "ghost"})
        )
    );
    // A name an agent lists (not alive) is not unknown, stored or not: the
    // release's 503.
    let r = call(cp.port, "POST", "/v1/llama/gone/x", &[], "{}").await;
    assert_eq!(
        (r.status, r.json()),
        (503, json!({"error": "no agent advertises profile: gone"}))
    );
    for path in ["/v1/llama/", "/v1/llama//x"] {
        let r = call(cp.port, "DELETE", path, &[], "").await;
        assert_eq!(
            (r.status, r.json()),
            (
                400,
                json!({"error": "profile required: /v1/llama/{profile}/{path}"})
            )
        );
    }
    // Bodies are bytes, NULs included, both ways (C77, #39: v0.9.7 cuts
    // both at the first NUL).
    work.act
        .lock()
        .unwrap()
        .clone_from(&Act::Json(200, "application/json", "abc\0def".into()));
    let r = call(cp.port, "POST", "/v1/llama/chat/x", &[], "{\"a\":\"b\0c\"}").await;
    assert_eq!((r.status, r.body.as_str()), (200, "abc\0def"));
    assert!(
        work.requests()
            .last()
            .unwrap()
            .ends_with("Content-Length: 11\r\n\r\n{\"a\":\"b\0c\"}")
    );
    // One listing for the first `chat` hit (cached for subsequent `chat`
    // requests) plus one each for the uncached misses `ghost` and `gone`.
    assert_eq!(agent.seen("/services").len(), 3);
}

/// C77 (#38): a body the upstream cuts short is not passed on as complete.
/// Buffered: a 502 in the CP's error shape. Streamed: the client
/// connection ends without the terminating chunk.
#[tokio::test]
async fn llama_proxy_does_not_pass_a_truncated_body_as_complete_c77() {
    let cp = start_cp(AuthConfig::default()).await;
    let work = Workload::start(Act::Raw(
        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\npartial",
    ))
    .await;
    agent_with_listing(
        &cp,
        json!([{"profile": "chat", "alive": true, "port": work.port}]),
    )
    .await;
    let r = call(cp.port, "POST", "/v1/llama/chat/x", &[], "{}").await;
    assert_eq!(
        (r.status, r.json()),
        (
            502,
            json!({"error": format!(
                "llama-server at http://127.0.0.1:{}/x sent an incomplete response: \
                 the connection closed before the body was complete",
                work.port
            )})
        )
    );
    assert_eq!(header(&r, "content-type"), Some("application/json"));
    // Streamed: what arrived is relayed, then the connection is cut.
    work.act.lock().unwrap().clone_from(&Act::Raw(
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n\
          9\r\ndata: 0\n\n\r\n",
    ));
    let raw = raw_exchange(
        cp.port,
        b"POST /v1/llama/chat/c HTTP/1.1\r\nHost: x\r\nContent-Length: 15\r\n\r\n{\"stream\":true}",
    )
    .await;
    let text = String::from_utf8(raw).unwrap();
    let (head, body) = text.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(
        head.to_lowercase().contains("transfer-encoding: chunked"),
        "{head}"
    );
    assert!(body.starts_with("9\r\ndata: 0\n\n\r\n"), "{body:?}");
    assert!(!body.contains("0\r\n\r\n"), "{body:?}");
    // A stream that ends the way its framing says ends cleanly.
    work.act.lock().unwrap().clone_from(&Act::Raw(
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n\
          9\r\ndata: 0\n\n\r\n0\r\n\r\n",
    ));
    let raw = raw_exchange(
        cp.port,
        b"POST /v1/llama/chat/c HTTP/1.1\r\nHost: x\r\nContent-Length: 15\r\n\r\n{\"stream\":true}",
    )
    .await;
    assert!(String::from_utf8(raw).unwrap().ends_with("\r\n0\r\n\r\n"));
}

/// Write `request` and read until the CP closes the connection (cleanly or
/// not).
async fn raw_exchange(port: u16, request: &[u8]) -> Vec<u8> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    stream.write_all(request).await.unwrap();
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match tokio::time::timeout(Duration::from_secs(10), stream.read(&mut chunk)).await {
            Ok(Ok(0) | Err(_)) => break,
            Ok(Ok(n)) => raw.extend_from_slice(&chunk[..n]),
            Err(_) => panic!("the CP neither finished nor cut the response"),
        }
    }
    raw
}

#[tokio::test]
async fn upstream_without_response_headers_fails_at_the_deadline() {
    // The proxy waits the release source's 600 s for response headers
    // (fixed release defect C61; the v0.9.7 binary gives up after 20 s and
    // ends a stream after 60 s without a chunk). The 600 s deadlines are
    // exercised on a paused clock in `llama::tests`; the client primitive
    // is exercised here with a short one.
    use witchgrid_cp::llama;
    let work = Workload::start(Act::Silent).await;
    let url = format!("http://127.0.0.1:{}/c", work.port);
    let started = Instant::now();
    let result = witchgrid_cp::client::open_upstream(
        &url,
        b"POST /c HTTP/1.1\r\nHost: 127.0.0.1\r\n",
        b"",
        "POST",
        Duration::from_secs(5),
        Duration::from_millis(300),
    )
    .await;
    assert!(result.is_err());
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(300) && elapsed < Duration::from_secs(3),
        "{elapsed:?}"
    );
    assert_eq!(llama::UPSTREAM_HEADERS, Duration::from_secs(600));
    assert_eq!(llama::BUFFERED_TOTAL, Duration::from_secs(600));
    assert_eq!(llama::STREAM_IDLE, Duration::from_secs(600));
    // Connecting keeps the release's 20 s bound.
    assert_eq!(llama::UPSTREAM_CONNECT, Duration::from_secs(20));
}

#[tokio::test]
async fn llama_proxy_reports_unreachable_workloads_and_spawn_errors() {
    let cp = start_cp(AuthConfig::default()).await;
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead = closed.local_addr().unwrap().port();
    let agent = agent_with_listing(
        &cp,
        json!([{"profile": "chat", "alive": true, "port": dead},
               {"profile": "odd", "alive": true, "port": "abc"}]),
    )
    .await;
    // Closing the listener leaves the advertised port refusing connections.
    drop(closed);
    let r = call(cp.port, "POST", "/v1/llama/chat/x", &[], "{}").await;
    assert_eq!(r.status, 502);
    assert_eq!(
        r.json(),
        json!({"error": format!(
            "llama-server unreachable at http://127.0.0.1:{dead}/x: HTTP request failed or timed out")})
    );
    let r = call(
        cp.port,
        "POST",
        "/v1/llama/chat/x",
        &[],
        r#"{"stream":true}"#,
    )
    .await;
    assert_eq!(
        (
            r.status,
            r.json()["error"]
                .as_str()
                .unwrap()
                .ends_with("Streaming HTTP connection failed or timed out")
        ),
        (502, true)
    );
    let r = call(cp.port, "POST", "/v1/llama/odd/x", &[], "{}").await;
    assert_eq!(r.status, 502);
    assert!(r.body.contains("http://127.0.0.1:abc/x"));
    // The seeded chat-mahou names a catalog alias nobody has: the 503
    // carries the release's hunt hints.
    let r = call(cp.port, "POST", "/v1/llama/chat-mahou/x", &[], "{}").await;
    assert_eq!(r.status, 503);
    let body = r.json();
    assert_eq!(body["alias"], "mahou-1.5-mistral-nemo-12b.q5_k_m");
    assert_eq!(body["known_sources"]["peer"], json!([]));
    assert_eq!(body["known_sources"]["hf"][0]["profile"], "chat-mahou");
    assert!(
        body["hint"]
            .as_str()
            .unwrap()
            .starts_with("POST /models/distribute")
    );
    // An agent refusing the spawn is passed through.
    create_profile(
        &cp,
        "dm",
        json!({"binary": "llama-server", "intent": {"gpu_layers": 0}, "context": 512,
               "kv_type": "f16", "default_port": 18080, "default_model": "/nonexistent.gguf"}),
    )
    .await;
    let r = call(cp.port, "POST", "/v1/llama/dm/x", &[], "{}").await;
    assert_eq!(r.status, 422);
    assert!(
        r.json()["error"]
            .as_str()
            .unwrap()
            .starts_with("CP cannot read model file")
    );
    assert!(
        agent
            .state
            .lock()
            .unwrap()
            .seen
            .iter()
            .all(|(m, p, _, _)| m == "GET" && p == "/services")
    );
}

#[tokio::test]
async fn llama_proxy_streams_sse_chunks_as_they_arrive() {
    let cp = start_cp(AuthConfig::default()).await;
    let events: Vec<String> = (0..4).map(|i| format!("data: {{\"i\":{i}}}\n\n")).collect();
    let work = Workload::start(Act::Sse {
        events: events.clone(),
        delay: Duration::from_millis(300),
        die_after: None,
    })
    .await;
    agent_with_listing(
        &cp,
        json!([{"profile": "chat", "alive": true, "port": work.port}]),
    )
    .await;
    let (head, pieces) =
        stream_call(cp.port, "/v1/llama/chat/completion", r#"{"stream":true}"#).await;
    let head = head.to_lowercase();
    assert!(head.starts_with("http/1.1 200"));
    // The upstream's own headers (C77, #37), and the release's no-cache
    // for a stream when the upstream sets no Cache-Control.
    assert!(head.contains("content-type: text/event-stream"));
    assert!(head.contains("cache-control: no-cache"));
    assert!(head.contains("connection: close"));
    assert!(!head.contains("content-length"));
    let texts: Vec<&str> = pieces.iter().map(|(_, t)| t.as_str()).collect();
    assert_eq!(texts.concat(), events.concat());
    // Flushed as produced: the first event arrives long before the last.
    let first = pieces.first().unwrap().0;
    let last = pieces.last().unwrap().0;
    assert!(first < Duration::from_millis(250), "{first:?}");
    assert!(last - first >= Duration::from_millis(700), "{pieces:?}");
    // No User-Agent or Accept of the CP's own (C77, #43).
    let request = &work.requests()[0];
    assert!(request.ends_with(
        "\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: 15\r\n\r\n\
         {\"stream\":true}"
    ));
    assert!(!request.contains("hemlock"));
    assert!(!request.contains("Accept"));

    // A close-delimited upstream that dies mid-stream cannot be told from
    // one that finished: the body ends after what it sent.
    work.act.lock().unwrap().clone_from(&Act::Sse {
        events: events.clone(),
        delay: Duration::from_millis(100),
        die_after: Some(2),
    });
    let (_, pieces) = stream_call(cp.port, "/v1/llama/chat/completion", r#"{"stream":true}"#).await;
    let texts: Vec<&str> = pieces.iter().map(|(_, t)| t.as_str()).collect();
    assert_eq!(texts.concat(), events[..2].concat());

    // A non-SSE answer to a stream request keeps its status and its own
    // type (C77, #37: v0.9.7 labels it text/event-stream).
    work.act.lock().unwrap().clone_from(&Act::Json(
        400,
        "application/json",
        r#"{"error":"bad"}"#.into(),
    ));
    let (head, pieces) =
        stream_call(cp.port, "/v1/llama/chat/completion", r#"{"stream":true}"#).await;
    assert!(head.starts_with("HTTP/1.1 400"));
    let lower = head.to_lowercase();
    assert!(lower.contains("content-type: application/json"), "{head}");
    assert!(lower.contains("x-upstream: 1"), "{head}");
    assert!(!lower.contains("text/event-stream"), "{head}");
    assert_eq!(pieces[0].1, r#"{"error":"bad"}"#);
    // A 204 has no type and no body.
    work.act.lock().unwrap().clone_from(&Act::Raw(
        b"HTTP/1.1 204 No Content\r\nX-Upstream: 2\r\n\r\n",
    ));
    let (head, pieces) =
        stream_call(cp.port, "/v1/llama/chat/completion", r#"{"stream":true}"#).await;
    assert!(head.starts_with("HTTP/1.1 204"));
    assert!(!head.to_lowercase().contains("content-type"), "{head}");
    assert!(head.to_lowercase().contains("x-upstream: 2"), "{head}");
    assert!(pieces.is_empty());
}

#[tokio::test]
async fn llama_proxy_closes_the_upstream_when_the_client_disconnects() {
    let cp = start_cp(AuthConfig::default()).await;
    let work = Workload::start(Act::Sse {
        events: (0..80).map(|i| format!("data: {i}\n\n")).collect(),
        delay: Duration::from_millis(100),
        die_after: None,
    })
    .await;
    agent_with_listing(
        &cp,
        json!([{"profile": "chat", "alive": true, "port": work.port}]),
    )
    .await;
    let mut stream = TcpStream::connect(("127.0.0.1", cp.port)).await.unwrap();
    let body = r#"{"stream":true}"#;
    stream
        .write_all(
            format!(
                "POST /v1/llama/chat/c HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut first = [0u8; 1024];
    assert!(stream.read(&mut first).await.unwrap() > 0);
    drop(stream);
    let started = Instant::now();
    while work.state.lock().unwrap().send_failed_after.is_none() {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "upstream kept streaming"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(work.state.lock().unwrap().send_failed_after.unwrap() < 40);
}

#[tokio::test]
async fn llama_proxy_auto_spawns_and_waits_for_readiness() {
    let cp = start_cp(AuthConfig::default()).await;
    let work = Workload::start(Act::Json(
        200,
        "application/json",
        r#"{"answer":42}"#.into(),
    ))
    .await;
    let agent = Fake::start().await;
    agent.set("GET /services", 200, "[]");
    agent.set("/port_check", 200, r#"{"available":true}"#);
    agent.set(
        "POST /services",
        200,
        format!(r#"{{"id":"svc-1","port":{}}}"#, work.port),
    );
    let r = post(
        cp.port,
        "/register",
        &json!({"node_id": "box", "hostname": "box", "agent_url": agent.url(),
                "hardware": {"gpus": [{"index": 0, "total_mb": 24000, "free_mb": 20000}]},
                "models": [{"alias": "m7", "path": "/models/m7.gguf", "size_mb": 5000,
                            "architecture": "llama", "n_layers": 32, "n_heads": 32,
                            "n_kv_heads": 8, "embedding_length": 4096}],
                "local_services": [{"name": "voice", "port": work.port,
                                    "health_path": "/ready-x", "startup_timeout_s": 2}]}),
    )
    .await;
    assert_eq!(r.status, 200);
    let base = json!({"binary": "llama-server", "intent": {"context": 8192, "gpu_layers": 99},
                      "context": 8192, "kv_type": "f16", "default_port": work.port,
                      "model_alias": "m7"});
    create_profile(&cp, "chat", base.clone()).await;
    let mut pinned = base.clone();
    pinned["pin"] = json!({"node_id": "box", "gpus": [0], "port": work.port});
    create_profile(&cp, "pinned", pinned).await;
    create_profile(
        &cp,
        "voice",
        json!({"binary": "local", "local_service": "voice"}),
    )
    .await;

    // Normal placement: spawn, then poll /health once a second until 200.
    work.ready_in(Duration::from_millis(1500));
    let started = Instant::now();
    let r = call(cp.port, "POST", "/v1/llama/chat/x", &[], "{}").await;
    assert_eq!((r.status, r.json()), (200, json!({"answer": 42})));
    assert!(started.elapsed() >= Duration::from_millis(1500));
    assert_eq!(work.probes(), 3);
    let spawned = agent.seen("/services");
    let spawn: Value = serde_json::from_str(&spawned.last().unwrap().1).unwrap();
    assert_eq!(spawn["profile_name"], "chat");
    assert_eq!(spawn["model"], "/models/m7.gguf");
    assert_eq!(spawn["port"], work.port);
    assert_eq!(spawn["gpus"], json!([0]));
    assert_eq!(spawn["tensor_split"], Value::Null);
    assert_eq!(spawn["profile"]["__name"], "chat");

    // Pinned: POST /services semantics; the port comes from the agent reply.
    let r = call(cp.port, "POST", "/v1/llama/pinned/x", &[], "{}").await;
    assert_eq!(r.status, 200);
    let spawn: Value = serde_json::from_str(&agent.seen("/services").last().unwrap().1).unwrap();
    assert_eq!(spawn["profile_name"], "pinned");

    // Local: the declared health path and startup timeout decide.
    work.state.lock().unwrap().ready_at = None;
    let before = work.probes();
    let started = Instant::now();
    let r = call(cp.port, "POST", "/v1/llama/voice/x", &[], "{}").await;
    assert_eq!(
        (r.status, r.json()),
        (
            503,
            json!({"error": "auto-spawned local service did not become ready in 2s"})
        )
    );
    assert!(started.elapsed() >= Duration::from_secs(2));
    assert_eq!(work.probes() - before, 2);
    let spawn: Value = serde_json::from_str(&agent.seen("/services").last().unwrap().1).unwrap();
    assert_eq!(
        (spawn["model"].clone(), spawn["gpus"].clone()),
        (json!("local:voice"), json!([]))
    );

    // The agent refusing a spawn is passed through untouched.
    agent.set("POST /services", 409, r#"{"error": "port busy"}"#);
    let r = call(cp.port, "POST", "/v1/llama/chat/x", &[], "{}").await;
    assert_eq!(
        (r.status, r.body.as_str()),
        (409, r#"{"error": "port busy"}"#)
    );
}

/// A GPU node whose agent lists no services, with `chat` (catalog),
/// its alias `lily`, `pinned` and `voice` (local) all on `work`'s port.
async fn cold_start_fleet(cp: &Cp, work: &Workload) -> Fake {
    let agent = Fake::start().await;
    agent.set("GET /services", 200, "[]");
    agent.set("/port_check", 200, r#"{"available":true}"#);
    agent.set(
        "POST /services",
        200,
        format!(r#"{{"id":"svc","port":{}}}"#, work.port),
    );
    let r = post(
        cp.port,
        "/register",
        &json!({"node_id": "box", "hostname": "box", "agent_url": agent.url(),
                "hardware": {"gpus": [{"index": 0, "total_mb": 24000, "free_mb": 20000}]},
                "models": [{"alias": "m7", "path": "/models/m7.gguf", "size_mb": 5000,
                            "architecture": "llama", "n_layers": 32, "n_heads": 32,
                            "n_kv_heads": 8, "embedding_length": 4096}],
                "local_services": [{"name": "voice", "port": work.port,
                                    "health_path": "/ready-x", "startup_timeout_s": 2}]}),
    )
    .await;
    assert_eq!(r.status, 200);
    let base = json!({"binary": "llama-server", "intent": {"context": 8192, "gpu_layers": 99},
                      "context": 8192, "kv_type": "f16", "default_port": work.port,
                      "model_alias": "m7"});
    create_profile(cp, "chat", base.clone()).await;
    let mut pinned = base;
    pinned["pin"] = json!({"node_id": "box", "gpus": [0], "port": work.port});
    create_profile(cp, "pinned", pinned).await;
    create_profile(
        cp,
        "voice",
        json!({"binary": "local", "local_service": "voice"}),
    )
    .await;
    let r = call(
        cp.port,
        "PUT",
        "/api/profile-aliases",
        &[],
        r#"{"alias_name":"lily","target_profile":"chat"}"#,
    )
    .await;
    assert!((200..300).contains(&r.status), "{}", r.body);
    agent
}

#[tokio::test]
async fn llama_proxy_concurrent_cold_starts_spawn_once() {
    // v0.9.7 places and spawns once per request (two spawns, possibly on
    // one port). The Rust CP coalesces cold starts per resolved profile:
    // one POST /services, and both requests answered by that service.
    let cp = start_cp(AuthConfig::default()).await;
    let work = Workload::start(Act::Json(
        200,
        "application/json",
        r#"{"answer":42}"#.into(),
    ))
    .await;
    let agent = cold_start_fleet(&cp, &work).await;
    // Catalog placement, an alias and its target, pinned, local: each
    // pair overlaps (readiness takes at least one 1 s poll).
    for (first, second) in [
        ("chat", "chat"),
        ("lily", "chat"),
        ("pinned", "pinned"),
        ("voice", "voice"),
    ] {
        work.ready_in(Duration::from_millis(500));
        let spawns = agent.count("POST", "/services");
        let proxied = work.requests().len();
        let (first_path, second_path) = (
            format!("/v1/llama/{first}/x"),
            format!("/v1/llama/{second}/x"),
        );
        let (a, b) = tokio::join!(
            call(cp.port, "POST", &first_path, &[], "{}"),
            call(cp.port, "POST", &second_path, &[], "{}"),
        );
        assert_eq!((a.status, b.status), (200, 200), "{first}/{second}");
        assert_eq!(a.body, b.body, "{first}/{second}");
        assert_eq!(a.json(), json!({"answer": 42}));
        assert_eq!(
            agent.count("POST", "/services") - spawns,
            1,
            "{first}/{second}"
        );
        assert_eq!(work.requests().len() - proxied, 2, "{first}/{second}");
        assert_eq!(cp.app.cold_starts.in_flight(), 0);
    }
    // Different profiles are not coalesced.
    work.ready_in(Duration::from_millis(500));
    let spawns = agent.count("POST", "/services");
    let (a, b) = tokio::join!(
        call(cp.port, "POST", "/v1/llama/chat/x", &[], "{}"),
        call(cp.port, "POST", "/v1/llama/pinned/x", &[], "{}"),
    );
    assert_eq!((a.status, b.status), (200, 200));
    assert_eq!(agent.count("POST", "/services") - spawns, 2);
}

#[tokio::test]
async fn llama_proxy_failed_cold_start_is_shared_and_not_cached() {
    let cp = start_cp(AuthConfig::default()).await;
    let work = Workload::start(Act::Json(
        200,
        "application/json",
        r#"{"answer":42}"#.into(),
    ))
    .await;
    let agent = cold_start_fleet(&cp, &work).await;
    // The agent refuses, slowly enough that the two requests overlap:
    // both get the refusal from the single attempt.
    agent.set("POST /services", 409, r#"{"error": "port busy"}"#);
    agent.delay("POST /services", Duration::from_millis(500));
    let (a, b) = tokio::join!(
        call(cp.port, "POST", "/v1/llama/chat/x", &[], "{}"),
        call(cp.port, "POST", "/v1/llama/chat/x", &[], "{}"),
    );
    for r in [&a, &b] {
        assert_eq!(
            (r.status, r.body.as_str()),
            (409, r#"{"error": "port busy"}"#)
        );
    }
    assert_eq!(agent.count("POST", "/services"), 1);
    assert_eq!(cp.app.cold_starts.in_flight(), 0);
    // The failure is not kept: the next request tries again.
    let r = call(cp.port, "POST", "/v1/llama/chat/x", &[], "{}").await;
    assert_eq!(r.status, 409);
    assert_eq!(agent.count("POST", "/services"), 2);
    // Readiness failures are shared and not kept either (local: 2 s budget).
    work.state.lock().unwrap().ready_at = None;
    agent.set(
        "POST /services",
        200,
        format!(r#"{{"id":"svc","port":{}}}"#, work.port),
    );
    let (a, b) = tokio::join!(
        call(cp.port, "POST", "/v1/llama/voice/x", &[], "{}"),
        call(cp.port, "POST", "/v1/llama/voice/x", &[], "{}"),
    );
    let not_ready = json!({"error": "auto-spawned local service did not become ready in 2s"});
    assert_eq!((a.status, a.json()), (503, not_ready.clone()));
    assert_eq!((b.status, b.json()), (503, not_ready));
    assert_eq!(agent.count("POST", "/services"), 3);
    // Once the agent and the workload are fine, a start succeeds.
    work.ready_in(Duration::ZERO);
    let r = call(cp.port, "POST", "/v1/llama/chat/x", &[], "{}").await;
    assert_eq!((r.status, r.json()), (200, json!({"answer": 42})));
    assert_eq!(agent.count("POST", "/services"), 4);
    assert_eq!(cp.app.cold_starts.in_flight(), 0);
}

#[tokio::test]
async fn llama_proxy_cold_start_survives_its_first_client_leaving() {
    // The request that began the start disconnects during readiness; the
    // start goes on and the other request is answered from it.
    let cp = start_cp(AuthConfig::default()).await;
    let work = Workload::start(Act::Json(
        200,
        "application/json",
        r#"{"answer":42}"#.into(),
    ))
    .await;
    let agent = cold_start_fleet(&cp, &work).await;
    work.ready_in(Duration::from_millis(1500));
    let mut leaver = TcpStream::connect(("127.0.0.1", cp.port)).await.unwrap();
    leaver
        .write_all(
            b"POST /v1/llama/chat/x HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\n\r\n{}",
        )
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while agent.count("POST", "/services") == 0 {
        assert!(Instant::now() < deadline, "the first request never spawned");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let stayer = tokio::spawn({
        let port = cp.port;
        async move { call(port, "POST", "/v1/llama/chat/x", &[], "{}").await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(leaver);
    let r = stayer.await.unwrap();
    assert_eq!((r.status, r.json()), (200, json!({"answer": 42})));
    assert_eq!(agent.count("POST", "/services"), 1);
    assert_eq!(cp.app.cold_starts.in_flight(), 0);
}

#[tokio::test]
async fn llama_proxy_inference_auth_tier() {
    let work = Workload::start(Act::Json(200, "application/json", "{}".into())).await;
    for protect in [false, true] {
        let cp = start_cp(AuthConfig {
            shared_secret: "sek".into(),
            protect_inference: protect,
            ..AuthConfig::default()
        })
        .await;
        let agent = Fake::start().await;
        agent.set(
            "GET /services",
            200,
            json!([{"profile": "chat", "alive": true, "port": work.port}]).to_string(),
        );
        let r = call(
            cp.port,
            "POST",
            "/register",
            &[("Authorization", "Bearer sek")],
            &json!({"node_id": "box", "hostname": "box", "agent_url": agent.url()}).to_string(),
        )
        .await;
        assert_eq!(r.status, 200);
        let r = call(cp.port, "POST", "/v1/llama/chat/x", &[], "{}").await;
        assert_eq!(r.status, if protect { 401 } else { 200 });
        let r = call(
            cp.port,
            "POST",
            "/v1/llama/chat/x",
            &[("Authorization", "Bearer sek")],
            "{}",
        )
        .await;
        assert_eq!(r.status, 200);
        // The body token also passes, and is not forwarded upstream (C73).
        let r = call(
            cp.port,
            "POST",
            "/v1/llama/chat/x",
            &[],
            r#"{"_auth_token":"sek"}"#,
        )
        .await;
        assert_eq!(r.status, 200);
        let sent = work.requests().last().unwrap().clone();
        assert!(sent.ends_with("\r\n\r\n{}"), "{sent}");
        assert!(!sent.contains("sek"), "{sent}");
        // The CP's own bearer goes to the agent, never to the workload.
        assert!(
            agent
                .seen("/services")
                .iter()
                .all(|(auth, _)| auth.as_deref() == Some("Bearer sek"))
        );
    }
    assert!(
        work.requests()
            .iter()
            .all(|r| !r.to_lowercase().contains("authorization"))
    );
}

/// C77 (#43): whatever carries the CP's secret stays at the CP; every
/// other client field, an upstream API key included, goes on.
#[tokio::test]
async fn llama_proxy_never_forwards_the_cp_secret_in_headers_c77() {
    let work = Workload::start(Act::Json(200, "application/json", "{}".into())).await;
    let cp = start_cp(AuthConfig {
        shared_secret: "sek".into(),
        protect_inference: true,
        ..AuthConfig::default()
    })
    .await;
    let agent = Fake::start().await;
    agent.set(
        "GET /services",
        200,
        json!([{"profile": "chat", "alive": true, "port": work.port}]).to_string(),
    );
    let r = call(
        cp.port,
        "POST",
        "/register",
        &[("Authorization", "Bearer sek")],
        &json!({"node_id": "box", "hostname": "box", "agent_url": agent.url()}).to_string(),
    )
    .await;
    assert_eq!(r.status, 200);
    let r = call(
        cp.port,
        "POST",
        "/v1/llama/chat/x",
        &[
            ("Authorization", "Bearer sek"),
            ("Cookie", "theme=dark; _auth_token=sek"),
            ("X-Api-Key", "sek"),
            ("User-Agent", "openai-python/1.0"),
            ("Accept", "application/json"),
        ],
        "{}",
    )
    .await;
    assert_eq!(r.status, 200);
    let (head, _) = last_upstream(&work);
    assert!(!head.contains("sek"), "{head}");
    assert!(head.contains("\r\ncookie: theme=dark\r\n"), "{head}");
    assert!(
        head.contains("\r\nuser-agent: openai-python/1.0\r\n"),
        "{head}"
    );
    assert!(head.contains("\r\naccept: application/json\r\n"), "{head}");
    // Admitted by the body token: Authorization (here a would-be upstream
    // key) is the CP's field and stays, an X-Api-Key goes on, the body
    // token does not.
    let r = call(
        cp.port,
        "POST",
        "/v1/llama/chat/x",
        &[
            ("Authorization", "Bearer sk-upstream"),
            ("X-Api-Key", "sk-upstream"),
        ],
        r#"{"_auth_token":"sek","p":1}"#,
    )
    .await;
    assert_eq!(r.status, 200);
    let (head, body) = last_upstream(&work);
    assert!(!head.to_lowercase().contains("authorization"), "{head}");
    assert!(head.contains("\r\nx-api-key: sk-upstream\r\n"), "{head}");
    assert_eq!(body, r#"{"p":1}"#);
    // The body is forwarded whole, NULs included (#39), so the token is
    // judged on the whole body: one before a NUL no longer admits it (the
    // forwarded body would not be a JSON object it could be cut from).
    let before = work.requests().len();
    let r = call(
        cp.port,
        "POST",
        "/v1/llama/chat/x",
        &[],
        "{\"_auth_token\":\"sek\"}\0x",
    )
    .await;
    assert_eq!(r.status, 401);
    assert_eq!(work.requests().len(), before);
}

/// The workload's view of its last request: (head, body).
fn last_upstream(work: &Workload) -> (String, String) {
    let sent = work.requests().last().unwrap().clone();
    let (head, body) = sent.split_once("\r\n\r\n").unwrap();
    (head.to_owned(), body.to_owned())
}

/// C73 (#42): a body `_auth_token` still authorizes an inference request
/// exactly as in v0.9.7, but it is cut out of the body before the request
/// goes to the workload. Other bodies reach the workload byte-identical.
#[tokio::test]
async fn llama_proxy_body_token_authorizes_but_is_not_forwarded_c73() {
    let work = Workload::start(Act::Json(200, "application/json", "{}".into())).await;
    let cp = start_cp(AuthConfig {
        shared_secret: "sek".into(),
        protect_inference: true,
        ..AuthConfig::default()
    })
    .await;
    let agent = Fake::start().await;
    agent.set(
        "GET /services",
        200,
        json!([{"profile": "chat", "alive": true, "port": work.port}]).to_string(),
    );
    let r = call(
        cp.port,
        "POST",
        "/register",
        &[("Authorization", "Bearer sek")],
        &json!({"node_id": "box", "hostname": "box", "agent_url": agent.url()}).to_string(),
    )
    .await;
    assert_eq!(r.status, 200);
    let bearer = [("Authorization", "Bearer sek")];

    // (a) + (b): the body token authorizes; the workload gets the other
    // members exactly as sent, without the token, and a matching length.
    let body = r#"{"prompt":"hi", "n_predict":8,"_auth_token":"sek","temperature":0.70}"#;
    let r = call(cp.port, "POST", "/v1/llama/chat/completion", &[], body).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let (head, sent) = last_upstream(&work);
    assert_eq!(sent, r#"{"prompt":"hi", "n_predict":8,"temperature":0.70}"#);
    assert!(
        head.lines()
            .any(|l| l == format!("Content-Length: {}", sent.len())),
        "{head}"
    );
    assert!(!head.to_lowercase().contains("authorization"), "{head}");
    let seen: Value = serde_json::from_str(&sent).unwrap();
    assert_eq!(
        seen,
        json!({"prompt": "hi", "n_predict": 8, "temperature": 0.70})
    );

    // A token-only body becomes `{}`; with a bearer too, the token still goes.
    let r = call(
        cp.port,
        "POST",
        "/v1/llama/chat/x",
        &bearer,
        r#"{"_auth_token":"sek"}"#,
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(last_upstream(&work).1, "{}");

    // (c): a body without `_auth_token` is forwarded byte-identical.
    let body = "{ \"prompt\" : \"_auth_token\",\n \"x\":{\"_auth_token\":1}, \"n\":1e3 }";
    let r = call(cp.port, "POST", "/v1/llama/chat/x", &bearer, body).await;
    assert_eq!(r.status, 200);
    assert_eq!(last_upstream(&work).1, body);

    // (d): a non-JSON body (and a non-object one) passes through unchanged.
    for body in ["_auth_token=sek&prompt=hi", r#"[{"_auth_token":"sek"}]"#] {
        let r = call(cp.port, "POST", "/v1/llama/chat/x", &bearer, body).await;
        assert_eq!(r.status, 200);
        assert_eq!(last_upstream(&work).1, body);
    }

    // (e): a wrong body token is refused and nothing reaches the workload.
    let before = work.requests().len();
    for body in [r#"{"_auth_token":"nope"}"#, r#"{"_auth_token":null}"#] {
        let r = call(cp.port, "POST", "/v1/llama/chat/x", &[], body).await;
        assert_eq!(r.status, 401, "{body}");
        assert_eq!(r.body, r#"{"error":"unauthorized"}"#);
    }
    assert_eq!(work.requests().len(), before);

    // Streaming: a token-authorized stream request is still streamed, and
    // the workload sees `stream` but not the token.
    *work.act.lock().unwrap() = Act::Sse {
        events: vec![
            "data: {\"content\":\"a\"}\n\n".into(),
            "data: [DONE]\n\n".into(),
        ],
        delay: Duration::from_millis(10),
        die_after: None,
    };
    let (head, pieces) = stream_call(
        cp.port,
        "/v1/llama/chat/completion",
        r#"{"_auth_token":"sek","stream":true}"#,
    )
    .await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(head.to_lowercase().contains("text/event-stream"), "{head}");
    let streamed: String = pieces.into_iter().map(|(_, p)| p).collect();
    assert!(streamed.contains("data: [DONE]"), "{streamed}");
    let (up_head, sent) = last_upstream(&work);
    assert_eq!(sent, r#"{"stream":true}"#);
    // The client sent no Accept, so none goes upstream (C77, #43).
    assert!(!up_head.to_lowercase().contains("accept"), "{up_head}");
}

// ── declarative layout ────────────────────────────────────────────────

/// A stateful fake agent for layout runs: GET /services lists what it runs,
/// GET /vram attributes 3000 MB per service on its GPUs (plus 500 MB of
/// other use), POST /services starts and POST /services/stop removes.
#[derive(Default)]
struct FleetState {
    services: Vec<Value>,
    count: usize,
    refuse: Vec<String>,
    spawns: Vec<Value>,
    stops: Vec<String>,
}

#[derive(Clone)]
struct Fleet {
    port: u16,
    state: Arc<Mutex<FleetState>>,
}

impl Fleet {
    async fn start() -> Self {
        let state = Arc::new(Mutex::new(FleetState::default()));
        let shared = Arc::clone(&state);
        let router = Router::new().fallback(move |request: Request<Body>| {
            let state = Arc::clone(&shared);
            async move {
                let method = request.method().to_string();
                let path = request.uri().path().to_owned();
                let body = to_bytes(request.into_body(), 1 << 20).await.unwrap();
                let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let mut s = state.lock().unwrap();
                let (status, reply) = match (method.as_str(), path.as_str()) {
                    ("GET", "/services") => (200, Value::Array(s.services.clone())),
                    ("GET", "/vram") => {
                        let gpus: Vec<Value> = (0..2)
                            .map(|i| {
                                let held: i64 = s
                                    .services
                                    .iter()
                                    .filter(|e| e["gpus"].as_array().unwrap().contains(&json!(i)))
                                    .count() as i64
                                    * 3000;
                                json!({"index": i, "name": "fake", "total_mb": 24000,
                                       "used_mb": 500 + held, "free_mb": 23500 - held,
                                       "other_mb": 500})
                            })
                            .collect();
                        (200, json!({ "gpus": gpus }))
                    }
                    ("POST", "/services") => {
                        let name = body["profile_name"].as_str().unwrap().to_owned();
                        s.spawns.push(body.clone());
                        if s.refuse.contains(&name) {
                            (500, json!({"error": "spawn died"}))
                        } else {
                            s.count += 1;
                            let id = format!("svc-{}", s.count);
                            let gpus = body["gpus"].clone();
                            let per: serde_json::Map<String, Value> = gpus
                                .as_array()
                                .unwrap()
                                .iter()
                                .map(|g| (g.to_string(), json!(3000)))
                                .collect();
                            s.services.push(json!({
                                "id": id, "profile": name, "port": body["port"],
                                "gpus": gpus, "state": "running", "alive": true,
                                "binary": "llama-server", "vram_mb": per,
                                "vram_total_mb": 3000 * per.len(),
                            }));
                            (
                                200,
                                json!({"id": id, "port": body["port"], "state": "starting"}),
                            )
                        }
                    }
                    ("POST", "/services/stop") => {
                        let id = body["id"].as_str().unwrap_or("").to_owned();
                        s.stops.push(id.clone());
                        let before = s.services.len();
                        s.services.retain(|e| e["id"] != json!(id));
                        if s.services.len() < before {
                            (200, json!({"found": true, "gone": true, "id": id}))
                        } else {
                            (404, json!({"error": "not found"}))
                        }
                    }
                    ("POST", "/port_check") => (200, json!({"available": true})),
                    _ => (404, json!({"error": "not found"})),
                };
                Response::builder()
                    .status(status)
                    .header("content-type", "application/json")
                    .body(Body::from(reply.to_string()))
                    .unwrap()
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, router).await });
        Fleet { port, state }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
}

async fn layout_fleet(cp: &Cp) -> (Fleet, Workload, Workload) {
    let fleet = Fleet::start().await;
    let hardware = json!({"gpus": [
        {"index": 0, "name": "fake", "total_mb": 24000, "free_mb": 23500},
        {"index": 1, "name": "fake", "total_mb": 24000, "free_mb": 23500}]});
    let r = post(
        cp.port,
        "/register",
        &json!({"node_id": "a", "hostname": "a", "agent_url": fleet.url(), "hardware": hardware}),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let healthy = Workload::start(Act::Json(200, "application/json", "{}".into())).await;
    healthy.ready_in(Duration::ZERO);
    let sick = Workload::start(Act::Json(200, "application/json", "{}".into())).await;
    create_profile(
        cp,
        "chat",
        json!({"binary": "llama-server", "vram_mb": 3000, "default_model": "/models/chat.gguf",
               "default_port": healthy.port}),
    )
    .await;
    create_profile(
        cp,
        "sick",
        json!({"binary": "llama-server", "vram_mb": 3000, "default_model": "/models/sick.gguf",
               "default_port": sick.port}),
    )
    .await;
    (fleet, healthy, sick)
}

fn profile_json(cp: &Cp, name: &str) -> (Value, i64) {
    cp.app
        .db()
        .query_row(
            "select profile_json, version from profiles where name = ?",
            [name],
            |r| {
                Ok((
                    serde_json::from_str(&r.get::<_, String>(0)?).unwrap(),
                    r.get(1)?,
                ))
            },
        )
        .unwrap()
}

#[tokio::test]
async fn layout_document_plan_and_validation() {
    let cp = start_cp(AuthConfig::default()).await;
    let (fleet, healthy, _sick) = layout_fleet(&cp).await;
    let r = get(cp.port, "/api/layout").await;
    assert_eq!(r.status, 200, "{}", r.body);
    let doc = r.json();
    assert_eq!(doc["desired"], json!([]));
    assert_eq!(doc["keep_unlisted"], json!(true));
    assert_eq!(doc["margin_mb"], json!(512));
    assert_eq!(doc["nodes"][0]["node_id"], "a");
    assert_eq!(doc["nodes"][0]["gpus"][1]["used_mb"], json!(500));

    for (body, needle) in [
        (json!("nope"), "body must be a JSON object"),
        (json!({}), "desired"),
        (
            json!({"desired": [{"profile": "ghost", "node_id": "a", "gpus": [0]}]}),
            "unknown profile 'ghost'",
        ),
        (
            json!({"desired": [{"profile": "chat", "node_id": "zz", "gpus": [0]}]}),
            "is not live",
        ),
        (
            json!({"desired": [{"profile": "chat", "node_id": "a", "gpus": [7]}]}),
            "has no GPU 7",
        ),
    ] {
        let r = call(cp.port, "POST", "/api/layout/plan", &[], &body.to_string()).await;
        assert_eq!(r.status, 400, "{body}: {}", r.body);
        assert!(
            r.json()["error"].as_str().unwrap().contains(needle),
            "{}",
            r.body
        );
    }

    // Planning a start: one step, projected with the profile's vram_mb, and
    // nothing is executed.
    let r = post(
        cp.port,
        "/api/layout/plan",
        &json!({"desired": [{"profile": "chat", "node_id": "a", "gpus": [1]}]}),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let plan = r.json();
    assert_eq!(plan["ok"], json!(true));
    let steps = plan["steps"].as_array().unwrap();
    assert_eq!(steps.last().unwrap()["op"], "start");
    assert_eq!(steps.last().unwrap()["port"], json!(healthy.port));
    assert_eq!(plan["final_mb"]["a:1"], json!(3500));
    assert!(fleet.state.lock().unwrap().spawns.is_empty());

    // More than the card holds: infeasible (409), with a per-GPU overflow.
    let r = post(
        cp.port,
        "/api/layout/plan",
        &json!({"desired": [{"profile": "chat", "node_id": "a", "gpus": [1]}], "margin_mb": 21000}),
    )
    .await;
    assert_eq!(r.status, 409, "{}", r.body);
    assert_eq!(r.json()["ok"], json!(false));
    assert!(r.json()["overflows"].is_array(), "{}", r.body);

    // Apply without confirm is refused; an unknown run is a 404.
    let r = post(
        cp.port,
        "/api/layout/apply",
        &json!({"desired": [{"profile": "chat", "node_id": "a", "gpus": [1]}]}),
    )
    .await;
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(get(cp.port, "/api/layout/runs/nope").await.status, 404);
}

#[tokio::test]
async fn layout_apply_starts_pins_and_records_the_run() {
    let cp = start_cp(AuthConfig::default()).await;
    let (fleet, healthy, _sick) = layout_fleet(&cp).await;
    let body = json!({"desired": [{"profile": "chat", "node_id": "a", "gpus": [1]}],
                      "confirm": true, "health_timeout_s": 10, "wait_s": 60});
    let r = post(cp.port, "/api/layout/apply", &body).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let run = r.json();
    assert_eq!(run["status"], "done", "{}", r.body);
    let id = run["run_id"].as_str().unwrap().to_owned();
    assert_eq!(id.len(), 16);
    {
        let s = fleet.state.lock().unwrap();
        assert_eq!(s.spawns.len(), 1);
        assert_eq!(s.spawns[0]["gpus"], json!([1]));
        assert_eq!(s.spawns[0]["port"], json!(healthy.port));
    }
    assert!(healthy.probes() >= 1);
    // The placement is recorded as the profile's pin.
    let (profile, version) = profile_json(&cp, "chat");
    assert_eq!(
        profile["pin"],
        json!({"node_id": "a", "gpus": [1], "port": healthy.port})
    );
    assert_eq!(version, 2);
    // Startup time is recorded for the next plan's downtime estimate.
    let timed: i64 = cp
        .app
        .db()
        .query_row(
            "select count(*) from profile_vram where key = 'chat' and startup_s is not null",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(timed, 1);
    let r = get(cp.port, &format!("/api/layout/runs/{id}")).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["status"], "done");
    // The pin is written first, then the start.
    assert_eq!(r.json()["log"][0]["op"], "patch_profile");
    assert_eq!(r.json()["log"][1]["op"], "start");
    assert_eq!(r.json()["log"][1]["ok"], json!(true));

    // Applying the same layout again is a no-op run.
    let r = post(cp.port, "/api/layout/apply", &body).await;
    assert_eq!((r.status, r.json()["status"].clone()), (200, json!("noop")));
    assert_eq!(fleet.state.lock().unwrap().spawns.len(), 1);
}

#[tokio::test]
async fn layout_apply_rolls_back_when_health_never_comes() {
    let cp = start_cp(AuthConfig::default()).await;
    let (fleet, _healthy, sick) = layout_fleet(&cp).await;
    let (before, _) = profile_json(&cp, "sick");
    let body = json!({"desired": [{"profile": "sick", "node_id": "a", "gpus": [0]}],
                      "profile_patches": {"sick": {"description": "patched"}},
                      "confirm": true, "health_timeout_s": 1, "wait_s": 60});
    let r = post(cp.port, "/api/layout/apply", &body).await;
    assert_eq!(r.status, 409, "{}", r.body);
    let run = r.json();
    assert_eq!(run["status"], "rolled_back", "{}", r.body);
    assert!(
        run["result"]["error"]
            .as_str()
            .unwrap()
            .contains("did not become healthy within 1s"),
        "{}",
        r.body
    );
    assert!(sick.probes() >= 1);
    // The started service was stopped and the patch (and pin) reverted.
    {
        let s = fleet.state.lock().unwrap();
        assert!(s.services.is_empty());
        assert_eq!(s.stops, vec!["svc-1".to_owned()]);
    }
    let (after, version) = profile_json(&cp, "sick");
    assert_eq!(after, before);
    assert_eq!(version, 3);

    // A refused spawn rolls back too, without anything to stop.
    fleet.state.lock().unwrap().refuse.push("chat".into());
    let r = post(
        cp.port,
        "/api/layout/apply",
        &json!({"desired": [{"profile": "chat", "node_id": "a", "gpus": [0]}],
                "confirm": true, "pin": false, "wait_s": 60}),
    )
    .await;
    assert_eq!(r.status, 409, "{}", r.body);
    assert_eq!(r.json()["status"], "rolled_back");
    assert!(
        r.json()["result"]["error"]
            .as_str()
            .unwrap()
            .starts_with("spawn 500")
    );
}

#[tokio::test]
async fn layout_apply_background_runs_and_busy_guard() {
    let cp = start_cp(AuthConfig::default()).await;
    let (_fleet, _healthy, _sick) = layout_fleet(&cp).await;
    // A run already in progress (fresh) blocks another apply.
    exec(
        &cp,
        "insert into layout_runs (id, status, request_json, started_at) \
         values ('0123456789abcdef', 'running', '{}', datetime('now'))",
    );
    let body = json!({"desired": [{"profile": "chat", "node_id": "a", "gpus": [0]}],
                      "confirm": true, "wait_s": 0});
    let r = post(cp.port, "/api/layout/apply", &body).await;
    assert_eq!(r.status, 409, "{}", r.body);
    assert_eq!(
        r.json(),
        json!({"error": "a layout apply is already running", "run_id": "0123456789abcdef"})
    );
    // Older than two hours: no longer counts as running.
    exec(
        &cp,
        "update layout_runs set started_at = datetime('now', '-3 hours')",
    );
    let r = post(cp.port, "/api/layout/apply", &body).await;
    assert_eq!(r.status, 202, "{}", r.body);
    let id = r.json()["run_id"].as_str().unwrap().to_owned();
    assert!(r.json()["note"].as_str().unwrap().contains(&id));
    let started = Instant::now();
    loop {
        let r = get(cp.port, &format!("/api/layout/runs/{id}")).await;
        assert_eq!(r.status, 200);
        if r.json()["status"] != "running" {
            assert_eq!(r.json()["status"], "done", "{}", r.body);
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(60));
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let r = get(cp.port, "/api/layout/runs/").await;
    assert_eq!(r.status, 200, "{}", r.body);
}

fn layout_run_count(cp: &Cp) -> i64 {
    cp.app
        .db()
        .query_row("select count(*) from layout_runs", [], |r| r.get(0))
        .unwrap()
}

/// C67 (#47), C69 (#49): apply inputs are checked before a run exists.
#[tokio::test]
async fn layout_apply_refuses_bad_wait_s_and_health_timeout_before_starting() {
    let cp = start_cp(AuthConfig::default()).await;
    let (fleet, _healthy, _sick) = layout_fleet(&cp).await;
    let desired = json!([{"profile": "chat", "node_id": "a", "gpus": [1]}]);
    let bound = "health_timeout_s must be an integer 1-3600 (seconds)";
    for (extra, message) in [
        (
            json!({"wait_s": "soon"}),
            "wait_s must be an integer (seconds)",
        ),
        (
            json!({"wait_s": [5]}),
            "wait_s must be an integer (seconds)",
        ),
        (json!({"health_timeout_s": 3601}), bound),
        (json!({"health_timeout_s": 1_000_000_000}), bound),
        (json!({"health_timeout_s": -1}), bound),
        (json!({"health_timeout_s": 0}), bound),
        (json!({"health_timeout_s": "later"}), bound),
    ] {
        let mut body = json!({"desired": desired, "confirm": true, "wait_s": 0});
        for (k, v) in extra.as_object().unwrap() {
            body[k] = v.clone();
        }
        let r = post(cp.port, "/api/layout/apply", &body).await;
        assert_eq!(r.status, 400, "{extra}: {}", r.body);
        assert_eq!(r.json(), json!({"error": message}), "{extra}");
        assert_eq!(layout_run_count(&cp), 0, "{extra}: a run row was created");
    }
    // Through the MCP tool: a non-integer is refused by the tool's
    // inputSchema (C76, -32602), a schema-valid out-of-range value by the
    // route (a tool error); no run either way.
    let (code, text) = tool_refused(
        cp.port,
        &[],
        "apply_layout",
        json!({"desired": desired, "confirm": true, "wait_s": "soon"}),
    )
    .await;
    assert_eq!(
        (code, text.as_str()),
        (
            -32602,
            "invalid params: apply_layout: arguments.wait_s must be an integer (got string)"
        )
    );
    let (is_error, text) = tool(
        cp.port,
        &[],
        "apply_layout",
        json!({"desired": desired, "confirm": true, "health_timeout_s": 3601}),
    )
    .await;
    assert_eq!(is_error, json!(true), "{text}");
    assert_eq!(text, format!(r#"{{"error":"{bound}"}}"#));
    assert_eq!(layout_run_count(&cp), 0);
    assert!(fleet.state.lock().unwrap().spawns.is_empty());
    // The bound itself is accepted, and the run goes ahead.
    let body = json!({"desired": desired, "confirm": true, "wait_s": 60,
                      "health_timeout_s": 3600});
    let r = post(cp.port, "/api/layout/apply", &body).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["status"], "done", "{}", r.body);
    assert_eq!(layout_run_count(&cp), 1);
}

/// C68 (#48): a run left `running` by an earlier CP process is finished
/// at startup (`failed`, v0.9.7's own status) and does not block applies.
#[tokio::test]
async fn layout_runs_interrupted_by_a_restart_are_finished_at_startup() {
    let scratch = Scratch::new();
    {
        let db = db::open(&scratch.0.join("witchgrid.db")).unwrap();
        db.execute_batch(
            "insert into layout_runs (id, status, request_json, log_json, started_at) \
             values ('00000000000000aa', 'running', '{\"desired\":[]}', '[{\"op\":\"start\"}]', \
                     datetime('now', '-5 minutes'));
             insert into layout_runs (id, status, request_json, started_at) \
             values ('00000000000000bb', 'running', '{}', datetime('now', '-3 hours'));",
        )
        .unwrap();
    }
    let cp = start_cp_in(scratch, AuthConfig::default(), None, Tuning::default()).await;
    let r = get(cp.port, "/api/layout/runs/00000000000000aa").await;
    assert_eq!(r.status, 200, "{}", r.body);
    let run = r.json();
    assert_eq!(run["status"], "failed", "{}", r.body);
    assert!(run["finished_at"].is_string(), "{}", r.body);
    assert_eq!(
        run["result"],
        json!({"ok": false, "error": "interrupted by a CP restart"})
    );
    assert_eq!(run["log"], json!([{"op": "start"}]));
    let r = get(cp.port, "/api/layout/runs/00000000000000bb").await;
    assert_eq!(r.json()["status"], "failed", "{}", r.body);
    let running: i64 = cp
        .app
        .db()
        .query_row(
            "select count(*) from layout_runs where status = 'running'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(running, 0);
    // The next apply is not refused as busy.
    let (_fleet, _healthy, _sick) = layout_fleet(&cp).await;
    let body = json!({"desired": [{"profile": "chat", "node_id": "a", "gpus": [0]}],
                      "confirm": true, "wait_s": 60});
    let r = post(cp.port, "/api/layout/apply", &body).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["status"], "done", "{}", r.body);
}

// ── settings, catalog, transfers and HuggingFace ─────────────────────

/// A fake `curl` on a private `PATH`: it appends its argv (one JSON array
/// per line) to `argv.log` and answers from `routes.json` next to it: the
/// first route whose `match` is a substring of the URL (the last argument)
/// wins. A route either gives `body` + `status` (written as curl's
/// `-w "\n%{http_code}"` would) or raw `stdout`, plus optional `stderr`,
/// `exit` and `repeat` (bytes of `x` before the body, for size limits).
const FAKE_CURL: &str = r#"#!/usr/bin/python3 -I
import json, sys
from pathlib import Path
here = Path(__file__).resolve().parent
args = sys.argv[1:]
with open(here / "argv.log", "a") as log:
    log.write(json.dumps(args) + "\n")
routes = json.loads((here / "routes.json").read_text())
url = args[-1] if args else ""
fmt = args[args.index("-w") + 1] if "-w" in args else ""
route = next((r for r in routes if r.get("match", "") in url), {"status": 404, "body": "{}"})
if "stderr" in route:
    sys.stderr.write(route["stderr"])
out = sys.stdout
if route.get("repeat"):
    chunk = "x" * (1 << 20)
    for _ in range(route["repeat"]):
        out.write(chunk)
if "stdout" in route:
    out.write(route["stdout"])
else:
    out.write(route.get("body", "") + fmt.replace("%{http_code}", str(route.get("status", 200))))
out.flush()
sys.exit(route.get("exit", 0))
"#;

struct FakeCurl {
    dir: Scratch,
}

impl FakeCurl {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;
        let dir = Scratch::new();
        let script = dir.0.join("curl");
        std::fs::write(&script, FAKE_CURL).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let fake = FakeCurl { dir };
        fake.routes(json!([]));
        fake
    }

    fn search_path(&self) -> String {
        format!("{}:/usr/bin:/bin", self.dir.0.display())
    }

    fn routes(&self, routes: Value) {
        std::fs::write(self.dir.0.join("routes.json"), routes.to_string()).unwrap();
    }

    fn argv(&self) -> Vec<Vec<String>> {
        std::fs::read_to_string(self.dir.0.join("argv.log"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn urls(&self) -> Vec<String> {
        self.argv()
            .into_iter()
            .map(|a| a.last().cloned().unwrap_or_default())
            .collect()
    }
}

fn hf_argv(url: &str) -> Vec<String> {
    ["-sSL", "--max-time", "30", "-w", "\n%{http_code}", url]
        .iter()
        .map(|s| s.to_string())
        .collect()
}

async fn put(port: u16, path: &str, body: &str) -> Reply {
    call(port, "PUT", path, &[], body).await
}

#[tokio::test]
async fn settings_seed_update_config_and_trusted_authors() {
    let curl = FakeCurl::new();
    let cp = start_cp_with(
        AuthConfig {
            shared_secret: "topsecret".into(),
            protect_read: false,
            protect_inference: true,
        },
        Some(curl.search_path()),
    )
    .await;
    let bearer = [("Authorization", "Bearer topsecret")];
    let r = get(cp.port, "/api/settings").await;
    assert_eq!(r.status, 200);
    assert_eq!(r.headers["content-type"], "application/json");
    // Release member order: keys sorted, `{value, updated_at}` each.
    let positions: Vec<usize> = [
        "db_backup_dir",
        "db_backup_interval_min",
        "db_backup_keep",
        "db_backup_last_at",
        "db_backup_last_path",
        "hf_trusted_authors",
    ]
    .iter()
    .map(|k| r.body.find(&format!("\"{k}\":{{\"value\":")).unwrap())
    .collect();
    assert!(positions.windows(2).all(|w| w[0] < w[1]), "{}", r.body);
    assert_eq!(r.json().as_object().unwrap().len(), 6);
    assert_eq!(r.json()["db_backup_keep"]["value"], "24");

    // Control tier: no bearer → 401. Valid values are stored as text.
    assert_eq!(put(cp.port, "/api/settings", "{}").await.status, 401);
    let body = r#"{"hf_trusted_authors":" Other , ,x","db_backup_keep":5,"db_backup_dir":"./bk","db_backup_interval_min":"0"}"#;
    let r = call(cp.port, "PUT", "/api/settings", &bearer, body).await;
    assert_eq!(
        (r.status, r.body.as_str()),
        (
            200,
            r#"{"updated":["hf_trusted_authors","db_backup_keep","db_backup_dir","db_backup_interval_min"]}"#
        )
    );
    let stored = || {
        cp.app
            .db()
            .prepare("select key, value, updated_at from cp_settings order by rowid")
            .unwrap()
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    let before = stored();

    // C72 (#50): refused bodies are 400 {error} and write nothing, not even
    // the valid members next to the bad one.
    for (bad, why) in [
        ("[1]", "body must be a JSON object"),
        ("5", "body must be a JSON object"),
        ("null", "body must be a JSON object"),
        ("\"s\"", "body must be a JSON object"),
        ("", "bad json"),
        ("x", "bad json"),
        (
            r#"{"hf_trusted_authors":"y","bogus":1,"db_backup_keep":0}"#,
            "db_backup_keep must be an integer 1-2147483647",
        ),
        (r#"{"bogus":1,"bogus":2}"#, "duplicate setting: bogus"),
        (
            r#"{"db_backup_keep":"1","db_backup_keep":"2"}"#,
            "duplicate setting: db_backup_keep",
        ),
        (
            r#"{"hf_trusted_authors":"y","db_backup_dir":{"a":[1,2.5]}}"#,
            "db_backup_dir must be 1-256 characters of A-Z a-z 0-9 / . - _",
        ),
        (
            r#"{"db_backup_interval_min":null}"#,
            "db_backup_interval_min must be an integer 0-2147483647 (minutes; 0 disables backups)",
        ),
        (
            r#"{"db_backup_keep":true}"#,
            "db_backup_keep must be an integer 1-2147483647",
        ),
        (
            r#"{"hf_trusted_authors":5}"#,
            "hf_trusted_authors must be a string",
        ),
    ] {
        let r = call(cp.port, "PUT", "/api/settings", &bearer, bad).await;
        assert_eq!(r.status, 400, "{bad}: {}", r.body);
        assert_eq!(r.json(), json!({"error": why}), "{bad}");
        assert_eq!(stored(), before, "{bad}");
    }
    // Every write is a 200 with the dashboard's exact bodies
    // (dashboard/settings.html save(), saveTrusted(), and importConfig() of
    // an exportConfig() file, which carries the CP's own stamps).
    for (body, updated) in [
        (
            r#"{"db_backup_interval_min":"0","db_backup_dir":"./backups","db_backup_keep":"24"}"#,
            json!(["db_backup_interval_min", "db_backup_dir", "db_backup_keep"]),
        ),
        (
            r#"{"hf_trusted_authors":"bartowski,mradermacher,unsloth"}"#,
            json!(["hf_trusted_authors"]),
        ),
        (
            r#"{"db_backup_dir":"./bk","db_backup_interval_min":"0","db_backup_keep":"5","db_backup_last_at":"","db_backup_last_path":"","hf_trusted_authors":" Other , ,x"}"#,
            json!([
                "db_backup_dir",
                "db_backup_interval_min",
                "db_backup_keep",
                "hf_trusted_authors"
            ]),
        ),
    ] {
        let r = call(cp.port, "PUT", "/api/settings", &bearer, body).await;
        assert_eq!(r.status, 200, "{body}: {}", r.body);
        // A fully known body: v0.9.7's exact reply, no `ignored` member.
        assert_eq!(r.body, json!({ "updated": updated }).to_string(), "{body}");
    }
    // C72: unknown keys are skipped, as the dashboard's import promises,
    // and listed in body order (dashboard_browser.py's import body first).
    for (body, updated, ignored) in [
        (
            r#"{"db_backup_keep":"9","db_backup_dir":"./bk-import","unknown_key":"x"}"#,
            json!(["db_backup_keep", "db_backup_dir"]),
            json!(["unknown_key"]),
        ),
        (
            r#"{"zz":null,"db_backup_last_at":"t","bogus":{"a":[1]}}"#,
            json!([]),
            json!(["zz", "bogus"]),
        ),
    ] {
        let r = call(cp.port, "PUT", "/api/settings", &bearer, body).await;
        assert_eq!(r.status, 200, "{body}: {}", r.body);
        assert_eq!(
            r.json(),
            json!({"updated": updated, "ignored": ignored}),
            "{body}"
        );
    }
    let r = get(cp.port, "/api/settings").await.json();
    assert!(r.get("unknown_key").is_none() && r.get("zz").is_none());
    let body = r#"{"db_backup_dir":"./bk","db_backup_keep":"5"}"#;
    assert_eq!(
        call(cp.port, "PUT", "/api/settings", &bearer, body)
            .await
            .status,
        200
    );
    let r = get(cp.port, "/api/settings").await.json();
    assert_eq!(r["db_backup_dir"]["value"], "./bk");
    assert_eq!(r["db_backup_keep"]["value"], "5");
    assert_eq!(r["db_backup_last_at"]["value"], "");
    assert!(r.get("bogus").is_none());

    let r = get(cp.port, "/api/config").await;
    assert_eq!(r.headers["content-type"], "application/json");
    assert!(!r.body.contains("topsecret"));
    assert_eq!(
        r.json(),
        json!({"version": env!("CARGO_PKG_VERSION"), "host": "127.0.0.1", "port": 0, "auth_enabled": true,
               "auth_protect_read": false, "auth_protect_inference": true,
               "stale_node_seconds": 90, "hf_trusted_authors": " Other , ,x",
               "settings": {"db_backup_dir": "./bk", "db_backup_interval_min": "0",
                            "db_backup_keep": "5", "db_backup_last_at": "",
                            "db_backup_last_path": "",
                            "hf_trusted_authors": " Other , ,x"}})
    );

    // Discover reads the trusted list on every request.
    curl.routes(json!([{"match": "filter=gguf", "status": 200,
                        "body": "[{\"id\":\"OTHER/a\"},{\"id\":\"bartowski/b\"}]"}]));
    let trusted = |r: &Reply| -> Vec<bool> {
        r.json()
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["trusted"].as_bool().unwrap())
            .collect()
    };
    let r = call(cp.port, "POST", "/api/hf/discover", &bearer, "{}").await;
    assert_eq!(trusted(&r), [true, false]);
    call(
        cp.port,
        "PUT",
        "/api/settings",
        &bearer,
        r#"{"hf_trusted_authors":"BARTOWSKI"}"#,
    )
    .await;
    let r = call(cp.port, "POST", "/api/hf/discover", &bearer, "{}").await;
    assert_eq!(trusted(&r), [false, true]);
}

#[tokio::test]
async fn hf_routes_exec_curl_from_path_with_the_release_argv() {
    let curl = FakeCurl::new();
    let cp = start_cp_with(AuthConfig::default(), Some(curl.search_path())).await;
    curl.routes(json!([
        {"match": "search=err", "stdout": "partial", "stderr": "curl: (6) nope\n", "exit": 6},
        {"match": "search=bad", "status": 200, "body": "not json"},
        {"match": "search=down", "status": 503, "body": "{\"error\":\"x\"}"},
        {"match": "search=huge", "repeat": 65, "status": 200, "body": "[]"},
        {"match": "search=", "status": 200,
         "body": "[{\"id\":\"a/b\",\"downloads\":5,\"likes\":1,\"lastModified\":\"2024\"},{\"id\":\"c/d\"}]"},
        {"match": "/tree/main", "status": 200,
         "body": "[{\"type\":\"file\",\"path\":\"Q4-00001-of-00002.gguf\",\"size\":10},{\"type\":\"file\",\"path\":\"README.md\"}]"},
        {"match": "/api/models/o/n", "status": 200,
         "body": "{\"downloads\":2,\"tags\":[\"gguf\",\"license:mit\"],\"pipeline_tag\":\"text-generation\"}"},
        {"match": "co/o/n/raw/main/README.md", "status": 200,
         "body": "![x](img/a.png)\nA summary line that is long enough to be picked as the card text."},
        {"match": "sort=likes", "status": 500, "body": "{}"},
    ]));
    let r = post(cp.port, "/api/hf/search", &json!({"q": "a b+é"})).await;
    assert_eq!(
        (r.status, r.body.as_str()),
        (
            200,
            r#"[{"id":"a/b","downloads":5,"likes":1,"updated":"2024"},{"id":"c/d","downloads":0,"likes":0,"updated":null}]"#
        )
    );
    assert_eq!(
        curl.argv(),
        [hf_argv(
            "https://huggingface.co/api/models?search=a%20b%2B%C3%A9&filter=gguf&limit=20"
        )]
    );
    // Only stdout is part of the error text, as in the release.
    let r = post(cp.port, "/api/hf/search", &json!({"q": "err"})).await;
    assert_eq!(
        (r.status, r.json()),
        (
            502,
            json!({"error": "HF unreachable: curl exit 6: partial"})
        )
    );
    let r = post(cp.port, "/api/hf/search", &json!({"q": "bad"})).await;
    assert_eq!(
        r.json(),
        json!({"error": "HF unreachable: Unexpected character 'n' in JSON"})
    );
    let r = post(cp.port, "/api/hf/search", &json!({"q": "down"})).await;
    assert_eq!(
        (r.status, r.json()),
        (
            502,
            json!({"error": "HF search 503", "body": "{\"error\":\"x\"}"})
        )
    );
    // Safety bound: the release buffers any amount of curl output.
    let r = post(cp.port, "/api/hf/search", &json!({"q": "huge"})).await;
    assert_eq!(
        (r.status, r.json()),
        (
            502,
            json!({"error": "HF unreachable: curl output exceeds 64 MiB"})
        )
    );
    for (body, status) in [
        ("{}", 400),
        (r#"{"q":""}"#, 400),
        (r#"{"q":5}"#, 500),
        ("", 500),
    ] {
        assert_eq!(
            call(cp.port, "POST", "/api/hf/search", &[], body)
                .await
                .status,
            status,
            "{body}"
        );
    }

    let r = post(cp.port, "/api/hf/files", &json!({"repo": "o/n"})).await;
    assert_eq!(
        r.body,
        r#"[{"path":"Q4-00001-of-00002.gguf","size":10,"sharded":true}]"#
    );
    for repo in [json!("o"), json!("o/.."), json!("-o/n"), json!([])] {
        let r = post(cp.port, "/api/hf/files", &json!({ "repo": repo })).await;
        assert_eq!(
            r.json(),
            json!({"error": "invalid repo (expected org/name)"})
        );
    }
    assert_eq!(
        post(cp.port, "/api/hf/files", &json!({"repo": true}))
            .await
            .status,
        500
    );

    // Card: scraped once, then served from hf_card_cache for 14 days.
    let before = curl.argv().len();
    let expected = r#"{"id":"o/n","downloads":2,"likes":0,"pipeline_tag":"text-generation","license":"mit","tags":["gguf"],"summary":"A summary line that is long enough to be picked as the card text.","image":"https://huggingface.co/o/n/resolve/main/img/a.png"}"#;
    let r = post(cp.port, "/api/hf/card", &json!({"repo": "o/n"})).await;
    assert_eq!((r.status, r.body.as_str()), (200, expected));
    assert_eq!(
        curl.urls()[before..],
        [
            "https://huggingface.co/api/models/o/n",
            "https://huggingface.co/o/n/raw/main/README.md"
        ]
    );
    let r = post(cp.port, "/api/hf/card", &json!({"repo": "o/n"})).await;
    assert_eq!((r.status, r.body.as_str()), (200, expected));
    assert_eq!(curl.argv().len(), before + 2);
    exec(
        &cp,
        "update hf_card_cache set fetched_at = datetime('now', '-15 days')",
    );
    post(cp.port, "/api/hf/card", &json!({"repo": "o/n"})).await;
    assert_eq!(curl.argv().len(), before + 4);
    let rows: i64 = cp
        .app
        .db()
        .query_row(
            "select count(*) from hf_card_cache where repo = 'o/n' \
             and fetched_at > datetime('now', '-1 minute')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rows, 1);
    let r = post(cp.port, "/api/hf/card", &json!({"repo": "x"})).await;
    assert_eq!(
        (r.status, r.json()),
        (400, json!({"error": "invalid repo"}))
    );

    let r = post(
        cp.port,
        "/api/hf/discover",
        &json!({"sort": "likes", "author": "TheBloke"}),
    )
    .await;
    // C74 (#53): discover quotes the upstream body like search and files.
    assert_eq!(
        (r.status, r.json()),
        (502, json!({"error": "HF discover 500", "body": "{}"}))
    );
    assert_eq!(
        curl.urls().last().unwrap(),
        "https://huggingface.co/api/models?filter=gguf&sort=likes&direction=-1&limit=24&author=TheBloke"
    );
    let r = post(cp.port, "/api/hf/discover", &json!({"author": "a b"})).await;
    assert_eq!(
        (r.status, r.json()),
        (400, json!({"error": "invalid author"}))
    );
}

fn card_row(cp: &Cp, repo: &str) -> Option<(String, String)> {
    cp.app
        .db()
        .query_row(
            "select card_json, fetched_at from hf_card_cache where repo = ?",
            [repo],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok()
}

/// C74 (#51): only a card whose fetches succeeded is written to
/// hf_card_cache; one built from a failed fetch is answered, kept in memory
/// for `hf_card_retry` and never persisted (v0.9.7 caches it for 14 days).
#[tokio::test]
async fn hf_card_failed_fetch_is_not_persisted_c74() {
    let curl = FakeCurl::new();
    let cp = start_cp_tuned(
        AuthConfig::default(),
        Some(curl.search_path()),
        Tuning {
            hf_card_retry: Duration::ZERO,
            ..Tuning::default()
        },
    )
    .await;
    let readme = "A summary line that is long enough to be picked as the card text.";
    curl.routes(json!([
        {"match": "/api/models/o/good", "status": 200, "body": "{\"likes\":4,\"tags\":[\"license:mit\"]}"},
        {"match": "co/o/good/raw/main/README.md", "status": 200, "body": readme},
        {"match": "/api/models/o/noreadme", "status": 200, "body": "{\"likes\":1}"},
        {"match": "co/o/noreadme/raw", "status": 404, "body": "Entry not found"},
        {"match": "/api/models/o/metadown", "stdout": "", "exit": 7},
        {"match": "co/o/metadown/raw", "status": 200, "body": readme},
        {"match": "/api/models/o/meta503", "status": 503, "body": "busy"},
        {"match": "/api/models/o/metajunk", "status": 200, "body": "<html>captive</html>"},
        {"match": "/api/models/o/readme500", "status": 200, "body": "{}"},
        {"match": "co/o/readme500/raw", "status": 500, "body": "oops"},
        {"match": "/api/models/o/readmedown", "status": 200, "body": "{}"},
        {"match": "co/o/readmedown/raw", "stdout": "", "exit": 28},
        {"match": "/api/models/o/gated", "status": 200, "body": "{}"},
        {"match": "co/o/gated/raw", "status": 401, "body": "gated"},
        {"match": "/api/models/o/", "status": 200, "body": "{}"},
    ]));
    let r = post(cp.port, "/api/hf/card", &json!({"repo": "o/good"})).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["license"], "mit");
    let (stored, _) = card_row(&cp, "o/good").expect("a good card is cached");
    assert_eq!(stored, r.body);
    // A repo without a README whose metadata fetched fine is a valid card.
    let r = post(cp.port, "/api/hf/card", &json!({"repo": "o/noreadme"})).await;
    assert_eq!((r.status, r.json()["likes"].clone()), (200, json!(1)));
    assert_eq!(card_row(&cp, "o/noreadme").map(|c| c.0), Some(r.body));
    for repo in [
        "o/metadown",
        "o/meta503",
        "o/metajunk",
        "o/readme500",
        "o/readmedown",
        "o/gated",
    ] {
        let r = post(cp.port, "/api/hf/card", &json!({ "repo": repo })).await;
        assert_eq!(r.status, 200, "{repo}");
        assert_eq!(r.json()["id"], repo);
        assert_eq!(card_row(&cp, repo), None, "{repo}");
    }
    // The card the client got from the failed metadata fetch still has its
    // README part, as v0.9.7 builds it.
    let r = post(cp.port, "/api/hf/card", &json!({"repo": "o/metadown"})).await;
    assert_eq!(r.json()["summary"], readme);
    // Not cached, so it is fetched again; once HF answers it is persisted.
    let before = curl.argv().len();
    curl.routes(json!([
        {"match": "/api/models/o/metadown", "status": 200, "body": "{\"likes\":9}"},
        {"match": "co/o/metadown/raw", "status": 200, "body": readme},
    ]));
    let r = post(cp.port, "/api/hf/card", &json!({"repo": "o/metadown"})).await;
    assert_eq!(curl.argv().len(), before + 2);
    assert_eq!(r.json()["likes"], 9);
    assert_eq!(card_row(&cp, "o/metadown").map(|c| c.0), Some(r.body));
    // A failed refetch of a stale row answers the stale card and leaves
    // the row as it was (not refreshed, so it stays stale and is retried;
    // v0.9.7 overwrites it with the empty card for 14 days).
    exec(
        &cp,
        "update hf_card_cache set fetched_at = '2020-01-01 00:00:00' where repo = 'o/good'",
    );
    let (good, _) = card_row(&cp, "o/good").unwrap();
    curl.routes(json!([{"match": "huggingface.co", "stdout": "", "exit": 6}]));
    let before = curl.argv().len();
    let r = post(cp.port, "/api/hf/card", &json!({"repo": "o/good"})).await;
    assert_eq!(curl.argv().len(), before + 2);
    assert_eq!((r.status, r.body.as_str()), (200, good.as_str()));
    assert_eq!(
        card_row(&cp, "o/good"),
        Some((good, "2020-01-01 00:00:00".to_owned()))
    );
}

/// C74 (#51): with the default retry time a failed card is answered from
/// memory, so an outage is not asked again on every view.
#[tokio::test]
async fn hf_card_failed_fetch_is_retried_from_memory_c74() {
    let curl = FakeCurl::new();
    let cp = start_cp_with(AuthConfig::default(), Some(curl.search_path())).await;
    curl.routes(json!([{"match": "huggingface.co", "stdout": "", "exit": 6}]));
    let first = post(cp.port, "/api/hf/card", &json!({"repo": "o/down"})).await;
    assert_eq!(curl.argv().len(), 2);
    let again = post(cp.port, "/api/hf/card", &json!({"repo": "o/down"})).await;
    assert_eq!((again.status, again.body), (200, first.body));
    assert_eq!(curl.argv().len(), 2);
    assert_eq!(card_row(&cp, "o/down"), None);
    assert_eq!(cp.app.failed_cards.len(), 1);
}

/// C74 (#52): metadata that is not an object, `tags` that is not an
/// array and non-string tags give a 200 card from what is valid (v0.9.7:
/// 500 and nothing cached). These fetches succeeded, so the card is cached.
#[tokio::test]
async fn hf_card_odd_metadata_and_tags_are_200_c74() {
    let curl = FakeCurl::new();
    let cp = start_cp_with(AuthConfig::default(), Some(curl.search_path())).await;
    curl.routes(json!([
        {"match": "/api/models/o/arr", "status": 200, "body": "[1]"},
        {"match": "/api/models/o/num", "status": 200, "body": "5"},
        {"match": "/api/models/o/tagnum", "status": 200, "body": "{\"tags\":5,\"likes\":2}"},
        {"match": "/api/models/o/tagobj", "status": 200, "body": "{\"tags\":{\"a\":\"b\"}}"},
        {"match": "/api/models/o/tagstr", "status": 200, "body": "{\"tags\":\"xy\"}"},
        {"match": "/api/models/o/mixed", "status": 200,
         "body": "{\"tags\":[5,\"gguf\",null,\"license:mit\",[\"x\"],{\"y\":1}],\"pipeline_tag\":\"text-generation\"}"},
        {"match": "/raw/main/README.md", "status": 404, "body": "nf"},
    ]));
    let bare = |repo: &str, likes: i64| {
        json!({"id": repo, "downloads": 0, "likes": likes, "pipeline_tag": null, "license": "",
               "tags": [], "summary": "", "image": ""})
    };
    for (repo, likes) in [
        ("o/arr", 0),
        ("o/num", 0),
        ("o/tagnum", 2),
        ("o/tagobj", 0),
        ("o/tagstr", 0),
    ] {
        let r = post(cp.port, "/api/hf/card", &json!({ "repo": repo })).await;
        assert_eq!((r.status, r.json()), (200, bare(repo, likes)), "{repo}");
        assert_eq!(card_row(&cp, repo).map(|c| c.0), Some(r.body), "{repo}");
    }
    let r = post(cp.port, "/api/hf/card", &json!({"repo": "o/mixed"})).await;
    assert_eq!(
        (r.status, r.json()),
        (
            200,
            json!({"id": "o/mixed", "downloads": 0, "likes": 0, "pipeline_tag": "text-generation",
                   "license": "mit", "tags": ["gguf"], "summary": "", "image": ""})
        )
    );
}

/// C74 (#53): a non-200 HF answer is the same 502 `{error, body}` on
/// search, files and discover, the body cut to 4 KiB on a UTF-8 boundary.
#[tokio::test]
async fn hf_upstream_errors_share_a_bounded_shape_c74() {
    let curl = FakeCurl::new();
    let cp = start_cp_with(AuthConfig::default(), Some(curl.search_path())).await;
    let long = format!("{}é{}", "a".repeat(4095), "z".repeat(5000));
    curl.routes(json!([
        {"match": "search=small", "status": 404, "body": "Not Found"},
        {"match": "search=big", "status": 503, "body": long},
        {"match": "/api/models/o/small/tree", "status": 404, "body": "Not Found"},
        {"match": "/api/models/o/big/tree", "status": 503, "body": long},
        {"match": "author=small", "status": 404, "body": "Not Found"},
        {"match": "author=big", "status": 503, "body": long},
    ]));
    let cut = "a".repeat(4095);
    for (path, small, big, label) in [
        (
            "/api/hf/search",
            json!({"q": "small"}),
            json!({"q": "big"}),
            "HF search",
        ),
        (
            "/api/hf/files",
            json!({"repo": "o/small"}),
            json!({"repo": "o/big"}),
            "HF tree",
        ),
        (
            "/api/hf/discover",
            json!({"author": "small"}),
            json!({"author": "big"}),
            "HF discover",
        ),
    ] {
        let r = post(cp.port, path, &small).await;
        assert_eq!(
            (r.status, r.json()),
            (
                502,
                json!({"error": format!("{label} 404"), "body": "Not Found"})
            ),
            "{path}"
        );
        let r = post(cp.port, path, &big).await;
        assert_eq!(
            (r.status, r.json()),
            (502, json!({"error": format!("{label} 503"), "body": cut})),
            "{path}"
        );
    }
}

#[tokio::test]
async fn hf_routes_report_a_missing_curl() {
    let empty = Scratch::new();
    let cp = start_cp_with(AuthConfig::default(), Some(empty.0.display().to_string())).await;
    let r = post(cp.port, "/api/hf/search", &json!({"q": "x"})).await;
    // As the release: the forked child's failed exec is exit 127.
    assert_eq!(
        (r.status, r.json()),
        (502, json!({"error": "HF unreachable: curl exit 127: "}))
    );
}

async fn agent_with_models(cp: &Cp, node: &str, models: Value) -> Fake {
    let agent = Fake::start().await;
    let r = post(
        cp.port,
        "/register",
        &json!({"node_id": node, "hostname": node, "agent_url": agent.url(), "models": models}),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    agent
}

#[tokio::test]
async fn catalog_capabilities_and_transfers_fan_out() {
    let cp = start_cp(AuthConfig::default()).await;
    let a = agent_with_models(
        &cp,
        "n1",
        json!([{"alias": "b", "path": "/m/b1.gguf", "size_mb": 21, "architecture": "llama"},
               {"alias": "a", "path": "/m/a.gguf", "size_mb": 10}]),
    )
    .await;
    let b = agent_with_models(
        &cp,
        "n2",
        json!([{"alias": "b", "path": "/m/b2.gguf", "size_mb": 20}]),
    )
    .await;
    let r = get(cp.port, "/api/catalog").await;
    assert_eq!(r.status, 200);
    assert_eq!(
        r.body,
        r#"[{"alias":"a","size_mb":10,"architecture":null,"claimed_context":null,"general_name":null,"source_url":null,"on_nodes":[{"node_id":"n1","path":"/m/a.gguf"}]},{"alias":"b","size_mb":21,"architecture":"llama","claimed_context":null,"general_name":null,"source_url":null,"on_nodes":[{"node_id":"n1","path":"/m/b1.gguf"},{"node_id":"n2","path":"/m/b2.gguf"}]}]"#
    );

    a.set(
        "/capabilities",
        200,
        r#"{"llama-server":{"--ctx-size":{"short":"-c"}}}"#,
    );
    b.set("/capabilities", 500, "{}");
    a.set(
        "/models/transfers",
        200,
        r#"[{"id":"t1","state":"running"},{"id":"t2","node_id":"spoof"}]"#,
    );
    b.set("/models/transfers", 200, "not json");
    // A stale node is not asked at all.
    let stale = agent_with_models(&cp, "n3", json!([])).await;
    stale.set("/models/transfers", 200, r#"[{"id":"t9"}]"#);
    exec(
        &cp,
        "update nodes set last_seen_at = datetime('now', '-1 hour') where node_id = 'n3'",
    );
    let r = get(cp.port, "/api/capabilities").await;
    assert_eq!(r.headers["content-type"], "application/json");
    assert_eq!(
        r.json(),
        json!({"n1": {"llama-server": {"--ctx-size": {"short": "-c"}}}})
    );
    let r = get(cp.port, "/api/transfers").await;
    assert_eq!(
        r.body,
        r#"[{"id":"t1","state":"running","node_id":"n1"},{"id":"t2","node_id":"n1"}]"#
    );
    assert!(stale.seen("/models/transfers").is_empty());
    b.set("/models/transfers", 200, r#"[{"id":"t3"}]"#);
    let ids: Vec<Value> = get(cp.port, "/api/transfers")
        .await
        .json()
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["node_id"].clone())
        .collect();
    assert_eq!(ids, [json!("n1"), json!("n1"), json!("n2")]);
}

#[tokio::test]
async fn dashboard_transfers_fragment_uses_the_fast_budget_c92() {
    let cp = start_cp(AuthConfig::default()).await;
    let good = agent_with_models(&cp, "good", json!([])).await;
    good.set(
        "/models/transfers",
        200,
        r#"[{"id":"g1","alias":"healthy-row"}]"#,
    );
    // Accepts the connection, then never answers.
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let silent_url = format!("http://{}", silent.local_addr().unwrap());
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = silent.accept().await {
            held.push(stream);
        }
    });
    assert_eq!(register(&cp, "silent", &silent_url).await.status, 200);
    // Answers after 20 s.
    let slow = agent_with_models(&cp, "slow", json!([])).await;
    slow.set(
        "/models/transfers",
        200,
        r#"[{"id":"s1","alias":"slow-row"}]"#,
    );
    slow.delay("GET /models/transfers", Duration::from_secs(20));

    let started = Instant::now();
    let r = get(cp.port, "/ui/transfers").await;
    let took = started.elapsed();
    assert!(took < Duration::from_secs(8), "took {took:?}");
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.headers["content-type"].starts_with("text/html"));
    assert!(r.body.contains("healthy-row"), "{}", r.body);
    assert!(!r.body.contains("slow-row"), "{}", r.body);
    // /ui/capabilities fans out with the same budget.
    good.set("/capabilities", 200, r#"{"llama-server":{}}"#);
    let started = Instant::now();
    let r = get(cp.port, "/ui/capabilities").await;
    assert!(started.elapsed() < Duration::from_secs(8));
    assert_eq!(r.status, 200, "{}", r.body);

    // The API route keeps cp_get (60 s): an agent answering after 7 s,
    // past the 6 s dashboard budget, is still merged there.
    slow.delay("GET /models/transfers", Duration::from_secs(7));
    silent_drop_out(&cp).await;
    let (api, ui) = tokio::join!(
        get(cp.port, "/api/transfers"),
        get(cp.port, "/ui/transfers")
    );
    assert_eq!(api.status, 200, "{}", api.body);
    assert_eq!(
        api.json(),
        json!([{"id": "g1", "alias": "healthy-row", "node_id": "good"},
               {"id": "s1", "alias": "slow-row", "node_id": "slow"}])
    );
    assert_eq!(ui.status, 200, "{}", ui.body);
    assert!(ui.body.contains("healthy-row"), "{}", ui.body);
    assert!(!ui.body.contains("slow-row"), "{}", ui.body);
}

/// Take the silent agent out of the fan-out (stale heartbeat) so the API
/// call above is bounded by the slow agent, not by the 60 s budget.
async fn silent_drop_out(cp: &Cp) {
    exec(
        cp,
        "update nodes set last_seen_at = datetime('now', '-1 hour') where node_id = 'silent'",
    );
}

#[tokio::test]
async fn fan_outs_name_failed_nodes_and_keep_valid_transfers_c75() {
    let cp = start_cp(AuthConfig::default()).await;
    let good = agent_with_models(&cp, "good", json!([])).await;
    let text = agent_with_models(&cp, "text", json!([])).await;
    let mixed = agent_with_models(&cp, "mixed", json!([])).await;
    let down = agent_with_models(&cp, "down", json!([])).await;
    let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_url = format!("http://{}", dead.local_addr().unwrap());
    drop(dead);
    assert_eq!(register(&cp, "dead", &dead_url).await.status, 200);
    good.set("/models/transfers", 200, r#"[{"id":"g1"}]"#);
    // v0.9.7: a JSON string is merged character by character and the
    // request is a 500; Rust drops the node and names it.
    text.set("/models/transfers", 200, r#""running""#);
    // v0.9.7: everything after the string element is lost.
    mixed.set(
        "/models/transfers",
        200,
        r#"[{"id":"m1"},"s",null,7,{"id":"m2"}]"#,
    );
    down.set("/models/transfers", 500, r#"{"error":"x"}"#);
    let r = get(cp.port, "/api/transfers").await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        r.json(),
        json!([{"id": "g1", "node_id": "good"}, {"id": "m1", "node_id": "mixed"},
               {"id": "m2", "node_id": "mixed"}])
    );
    let mut failed: Vec<&str> = r.headers["x-witchgrid-unreachable"].split(',').collect();
    failed.sort_unstable();
    assert_eq!(failed, ["dead", "down", "text"]);
    // An object answer is not a list either.
    text.set("/models/transfers", 200, r#"{"k":{"id":"t5"}}"#);
    let r = get(cp.port, "/api/transfers").await;
    assert!(!r.body.contains("t5"), "{}", r.body);
    assert!(r.headers["x-witchgrid-unreachable"].contains("text"));
    // The fragment reads the same merge: no 500, the valid rows rendered.
    text.set("/models/transfers", 200, r#""running""#);
    let r = get(cp.port, "/ui/transfers").await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(!r.headers.contains_key("x-witchgrid-unreachable"));

    good.set("/capabilities", 200, r#"{"llama-server":{}}"#);
    text.set("/capabilities", 200, "not json");
    mixed.set("/capabilities", 200, "[1]");
    down.set("/capabilities", 503, "{}");
    let r = get(cp.port, "/api/capabilities").await;
    assert_eq!(r.status, 200);
    // The body is v0.9.7's: parsable 2xx answers keyed by node id.
    assert_eq!(
        r.json(),
        json!({"good": {"llama-server": {}}, "mixed": [1]})
    );
    let mut failed: Vec<&str> = r.headers["x-witchgrid-unreachable"].split(',').collect();
    failed.sort_unstable();
    assert_eq!(failed, ["dead", "down", "text"]);

    // Every node answering: no header, bodies as before.
    exec(
        &cp,
        "delete from nodes where node_id in ('text', 'down', 'dead')",
    );
    mixed.set("/models/transfers", 200, "[]");
    let r = get(cp.port, "/api/transfers").await;
    assert_eq!(r.body, r#"[{"id":"g1","node_id":"good"}]"#);
    assert!(!r.headers.contains_key("x-witchgrid-unreachable"));
    let r = get(cp.port, "/api/capabilities").await;
    assert!(!r.headers.contains_key("x-witchgrid-unreachable"));
}

#[tokio::test]
async fn distribute_and_pull_hf_refuse_unusable_targets_c75() {
    let cp = start_cp(AuthConfig::default()).await;
    let peer = agent_with_models(
        &cp,
        "peer",
        json!([{"alias": "m", "path": "/m/m.gguf", "size_mb": 1}]),
    )
    .await;
    let mut targets = Vec::new();
    for node in ["off", "old", "drain"] {
        let fake = agent_with_models(&cp, node, json!([])).await;
        fake.set("/models/pull", 202, r#"{"transfer_id":"t1"}"#);
        targets.push(fake);
    }
    let body = json!({"node_id": "nourl", "hostname": "nourl", "agent_url": null});
    assert_eq!(post(cp.port, "/register", &body).await.status, 200);
    exec(
        &cp,
        "update nodes set state = 'disabled' where node_id = 'off'; \
         update nodes set state = 'draining' where node_id = 'drain'; \
         update nodes set last_seen_at = datetime('now', '-91 seconds') where node_id = 'old'",
    );
    for (path, base) in [
        ("/models/distribute", json!({"alias": "m"})),
        (
            "/models/pull_hf",
            json!({"repo": "o/n", "file": "f.gguf", "alias": "m"}),
        ),
    ] {
        let send = |target: Value| {
            let mut body = base.clone();
            body["target_node"] = target;
            let port = cp.port;
            async move { post(port, path, &body).await }
        };
        for target in [json!(5), json!(true), json!([]), json!({}), json!(1.5)] {
            let r = send(target.clone()).await;
            assert_eq!(
                (r.status, r.json()),
                (400, json!({"error": "target_node must be a string"})),
                "{path} {target}"
            );
        }
        for (target, error) in [
            ("ghost", "no agent for target_node: ghost"),
            ("nourl", "no agent for target_node: nourl"),
            (
                "off",
                "target_node off is disabled (set it active to pull models to it)",
            ),
            (
                "old",
                "target_node old is stale (no heartbeat in the last 90 s)",
            ),
        ] {
            let r = send(json!(target)).await;
            assert_eq!(
                (r.status, r.json()),
                (404, json!({"error": error})),
                "{path} {target}"
            );
        }
        let r = send(json!("drain")).await;
        assert_eq!(r.status, 202, "{path}: draining only stops new spawns");
        assert_eq!(r.json()["target_node"], "drain");
    }
    // Only the draining node was asked to pull, once per route.
    for (fake, pulls) in targets.iter().zip([0, 0, 2]) {
        assert_eq!(fake.count("POST", "/models/pull"), pulls);
    }
    assert_eq!(peer.count("POST", "/models/pull"), 0);
}

#[tokio::test]
async fn pull_replies_report_acceptance_and_keep_agent_errors_c75() {
    let cp = start_cp(AuthConfig::default()).await;
    agent_with_models(
        &cp,
        "peer",
        json!([{"alias": "m", "path": "/m/m.gguf", "size_mb": 1}]),
    )
    .await;
    let target = agent_with_models(&cp, "target", json!([])).await;
    let routes = [
        (
            "/models/distribute",
            json!({"alias": "m", "target_node": "target"}),
        ),
        (
            "/models/pull_hf",
            json!({"repo": "o/n", "file": "f.gguf", "target_node": "target"}),
        ),
    ];
    for (path, body) in &routes {
        for (status, reply, want_status) in [
            (200, r#""queued""#, 200),
            (200, "[1,2]", 200),
            (202, "not json", 202),
            (204, "", 200),
        ] {
            target.set("/models/pull", status, reply);
            let r = post(cp.port, path, body).await;
            assert_eq!(r.status, want_status, "{path} {reply}: {}", r.body);
            let got = r.json();
            assert_eq!(got["target_node"], "target", "{path} {reply}");
            let agent_reply =
                serde_json::from_str(reply).unwrap_or_else(|_| Value::String(reply.into()));
            assert_eq!(got["agent_reply"], agent_reply, "{path} {reply}");
            assert!(got.get("error").is_none());
        }
        target.set("/models/pull", 202, r#"{"transfer_id":"t9"}"#);
        let got = post(cp.port, path, body).await.json();
        assert_eq!(
            (&got["transfer_id"], &got["target_node"]),
            (&json!("t9"), &json!("target"))
        );
        assert!(got.get("agent_reply").is_none());
        // Non-2xx: the agent's status and body with its own type relayed
        // (C80 #22), but never an agent's text/html served from the CP's
        // origin (C75 review): that is sniffed, here to text/plain.
        for (content_type, reply, want) in [
            (
                "text/plain; charset=utf-8",
                "busy",
                "text/plain; charset=utf-8",
            ),
            (
                "text/html",
                "<script>x</script>",
                "text/plain; charset=utf-8",
            ),
        ] {
            target.set_typed("/models/pull", 409, content_type, reply);
            let r = post(cp.port, path, body).await;
            assert_eq!(
                (
                    r.status,
                    r.body.as_str(),
                    r.headers["content-type"].as_str()
                ),
                (409, reply, want),
                "{path} {content_type}"
            );
        }
        target.set_typed(
            "/models/pull",
            500,
            "application/json",
            r#"{"error":"disk full"}"#,
        );
        let r = post(cp.port, path, body).await;
        assert_eq!(
            (r.status, r.json(), r.headers["content-type"].as_str()),
            (500, json!({"error": "disk full"}), "application/json")
        );
    }
}

#[tokio::test]
async fn catalog_lists_only_reachable_nodes_c75() {
    let cp = start_cp(AuthConfig::default()).await;
    for node in ["live", "off", "old"] {
        agent_with_models(
            &cp,
            node,
            json!([{"alias": "m", "path": format!("/{node}/m.gguf"), "size_mb": 1}]),
        )
        .await;
    }
    let body = json!({"node_id": "nourl", "hostname": "nourl", "agent_url": null,
                      "models": [{"alias": "y", "path": "/y", "size_mb": 2}]});
    assert_eq!(post(cp.port, "/register", &body).await.status, 200);
    exec(
        &cp,
        "update nodes set state = 'disabled' where node_id = 'off'; \
         update nodes set last_seen_at = datetime('now', '-1 hour') where node_id = 'old'",
    );
    let r = get(cp.port, "/api/catalog").await;
    assert_eq!(r.status, 200);
    let catalog = r.json();
    let entries = catalog.as_array().unwrap();
    assert_eq!(entries.len(), 1, "{catalog}");
    assert_eq!(entries[0]["alias"], "m");
    // The disabled node is still listed: it still serves its blobs, and the
    // dashboard's per-node delete is offered from on_nodes.
    assert_eq!(
        entries[0]["on_nodes"],
        json!([{"node_id": "live", "path": "/live/m.gguf"}, {"node_id": "off", "path": "/off/m.gguf"}])
    );
    // MCP list_catalog answers the same document.
    let (_, text) = tool(cp.port, &[], "list_catalog", json!({})).await;
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), catalog);
    // The rows themselves are kept (no DB write), so the node reappears
    // with its next heartbeat.
    let rows: i64 = cp
        .app
        .db()
        .query_row("select count(*) from node_models", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 4);
}

/// The `<option value="…">` values of `html`, the empty placeholder left out.
fn option_values(html: &str) -> Vec<String> {
    html.split("<option value=\"")
        .skip(1)
        .filter_map(|rest| rest.split('"').next())
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .collect()
}

#[tokio::test]
async fn dashboard_targets_are_live_nodes_only_but_every_node_is_drawn_c91() {
    // C91 (#61): v0.9.7's /ui/catalog and /ui/missing offer every registered
    // node as a distribute/pull target, stale, disabled and URL-less ones
    // included, and its pickers fill from GET /nodes. Targets are now the
    // nodes the CP accepts for the action, served to the pickers as
    // GET /ui/targets: spawn targets as the planner's node_is_live (draining
    // excluded), pull targets as pull_target (draining allowed). The nodes
    // are still drawn, and GET /nodes is unchanged.
    let cp = start_cp(AuthConfig::default()).await;
    let m = |node: &str| json!([{"alias": "m", "path": format!("/{node}/m.gguf"), "size_mb": 1}]);
    let _live = agent_with_models(&cp, "live", m("live")).await;
    let _spare = agent_with_models(&cp, "spare", json!([])).await;
    let _off = agent_with_models(&cp, "off", m("off")).await;
    let _old = agent_with_models(&cp, "old", json!([])).await;
    let _drain = agent_with_models(&cp, "drain", json!([])).await;
    let body = json!({"node_id": "nourl", "hostname": "nourl", "agent_url": null});
    assert_eq!(post(cp.port, "/register", &body).await.status, 200);
    exec(
        &cp,
        "update nodes set state = 'disabled' where node_id = 'off'; \
         update nodes set state = 'draining' where node_id = 'drain'; \
         update nodes set last_seen_at = datetime('now', '-1 hour') where node_id = 'old'",
    );
    let profile = json!({"name": "gone", "profile": {
        "binary": "llama-server", "model_alias": "gone",
        "hf_source": {"repo": "org/gone", "file": "gone.gguf"}}});
    assert_eq!(post(cp.port, "/api/profiles", &profile).await.status, 201);
    let all = ["drain", "live", "nourl", "off", "old", "spare"];

    let targets = get(cp.port, "/ui/targets").await;
    assert_eq!(targets.status, 200, "{}", targets.body);
    assert_eq!(targets.headers["content-type"], "application/json");
    let targets = targets.json();
    let sorted = |kind: &str| {
        let mut ids: Vec<String> = serde_json::from_value(targets[kind].clone()).unwrap();
        ids.sort();
        ids
    };
    assert_eq!(sorted("spawn"), ["live", "spare"], "{targets}");
    assert_eq!(sorted("pull"), ["drain", "live", "spare"], "{targets}");
    assert_eq!(targets.as_object().unwrap().len(), 2, "{targets}");

    // GET /nodes (CLI, v0.9.7 peers) still lists every node, state as stored.
    let nodes = get(cp.port, "/nodes").await.json();
    let mut listed: Vec<&str> = nodes
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["node_id"].as_str().unwrap())
        .collect();
    listed.sort_unstable();
    assert_eq!(listed, all);

    // /ui/catalog: `m` is drawn on both nodes holding it (the disabled one
    // too); only the pull targets without it are offered for a copy.
    let catalog = get(cp.port, "/ui/catalog").await;
    assert_eq!(catalog.status, 200, "{}", catalog.body);
    for holder in ["live", "off"] {
        assert!(
            catalog.body.contains(&format!(
                "<div class=\"catalog-node\"><strong>{holder}</strong> <code class=\"meta\">/{holder}/m.gguf</code></div>"
            )),
            "{}",
            catalog.body
        );
    }
    assert!(catalog.body.contains("<select id=\"tgt-m\">"));
    let mut offered = option_values(&catalog.body);
    offered.sort();
    assert_eq!(offered, ["drain", "spare"], "{}", catalog.body);

    // /ui/missing: the HF pull offers the pull targets only.
    let missing = get(cp.port, "/ui/missing").await;
    assert_eq!(missing.status, 200, "{}", missing.body);
    assert!(
        missing.body.contains("<select id=\"miss-gone\">"),
        "{}",
        missing.body
    );
    // Every seeded profile's model is missing too; check this row's select
    // (each row offers the same nodes).
    let row = missing
        .body
        .split("<select id=\"miss-gone\">")
        .nth(1)
        .unwrap();
    let mut offered = option_values(row.split("</select>").next().unwrap());
    offered.sort();
    assert!(
        !option_values(&missing.body)
            .iter()
            .any(|v| ["off", "old", "nourl"].contains(&v.as_str()))
    );
    assert_eq!(offered, ["drain", "live", "spare"], "{}", missing.body);

    // /ui/nodes still draws every node, the stale one marked stale.
    let cards = get(cp.port, "/ui/nodes").await;
    assert_eq!(cards.status, 200, "{}", cards.body);
    for node in all {
        assert!(
            cards
                .body
                .contains(&format!("data-detail-key=\"node-{node}\"")),
            "{node}: {}",
            cards.body
        );
    }
    assert!(cards.body.contains("<span class=\"node-card-age stale\">"));
}

#[tokio::test]
async fn distribute_and_pull_hf_forward_to_the_target_agent() {
    let cp = start_cp(AuthConfig {
        shared_secret: "s".into(),
        ..AuthConfig::default()
    })
    .await;
    let bearer = [("Authorization", "Bearer s")];
    let reg = |node: &str, url: String, models: Value| {
        json!({"node_id": node, "hostname": node, "agent_url": url, "models": models}).to_string()
    };
    let peer = Fake::start().await;
    let target = Fake::start().await;
    for body in [
        reg(
            "peer",
            peer.url(),
            json!([{"alias": "m", "path": "/m/m.gguf", "size_mb": 1}]),
        ),
        reg("target", target.url(), json!([])),
    ] {
        assert_eq!(
            call(cp.port, "POST", "/register", &bearer, &body)
                .await
                .status,
            200
        );
    }
    create_profile_with(
        &cp,
        &bearer,
        "hfp",
        json!({"binary": "llama-server", "model_alias": "h",
               "hf_source": {"repo": "o/n", "file": "h.gguf"}}),
    )
    .await;
    target.set("/models/pull", 202, r#"{"transfer_id":"t1"}"#);
    let dist = |body: Value| {
        let port = cp.port;
        async move {
            call(
                port,
                "POST",
                "/models/distribute",
                &bearer,
                &body.to_string(),
            )
            .await
        }
    };
    let r = dist(json!({"alias": "m", "target_node": "target"})).await;
    assert_eq!(
        (r.status, r.json()),
        (
            202,
            json!({"transfer_id": "t1", "target_node": "target",
                   "source": {"kind": "peer", "url": format!("{}/models/m/blob", peer.url())}})
        )
    );
    let r = dist(json!({"alias": "h", "target_node": "target"})).await;
    assert_eq!(
        r.json()["source"],
        json!({"kind": "huggingface", "repo": "o/n", "file": "h.gguf"})
    );
    let r = dist(json!({"alias": "m", "target_node": "peer"})).await;
    assert_eq!(r.status, 422, "the target itself is never a peer source");
    assert_eq!(
        dist(json!({"alias": "m", "target_node": "target", "source_kind": "ftp"}))
            .await
            .json(),
        json!({"error": "unknown source_kind: ftp (expected 'peer' or 'huggingface')"})
    );
    assert_eq!(
        dist(json!({"alias": "../x", "target_node": "target"}))
            .await
            .status,
        400
    );
    assert_eq!(
        dist(json!({"alias": "m", "target_node": "ghost"}))
            .await
            .json(),
        json!({"error": "no agent for target_node: ghost"})
    );
    let sent: Vec<Value> = target
        .seen("/models/pull")
        .into_iter()
        .map(|(auth, body)| {
            assert_eq!(auth.as_deref(), Some("Bearer s"));
            serde_json::from_str(&body).unwrap()
        })
        .collect();
    assert_eq!(
        sent,
        [
            json!({"alias": "m", "source": {"kind": "peer", "url": format!("{}/models/m/blob", peer.url())}, "_auth_token": "s"}),
            json!({"alias": "h", "source": {"kind": "huggingface", "repo": "o/n", "file": "h.gguf"}, "_auth_token": "s"}),
        ]
    );

    let pull = |body: Value| {
        let port = cp.port;
        async move { call(port, "POST", "/models/pull_hf", &bearer, &body.to_string()).await }
    };
    let r = pull(
        json!({"repo": "o/n", "file": "dir/Q4_K-00001-of-00002.gguf", "target_node": "target"}),
    )
    .await;
    assert_eq!(
        (r.status, r.json()),
        (
            202,
            json!({"transfer_id": "t1", "target_node": "target", "alias": "q4_k",
                   "source": {"kind": "huggingface", "repo": "o/n", "file": "dir/Q4_K-00001-of-00002.gguf"}})
        )
    );
    for (body, error) in [
        (
            json!({"repo": "o/n", "file": "f.gguf"}),
            "repo + file + target_node required",
        ),
        (
            json!({"repo": "o", "file": "f.gguf", "target_node": "target"}),
            "invalid repo (expected org/name)",
        ),
        (
            json!({"repo": "o/n", "file": "../f.gguf", "target_node": "target"}),
            "invalid file path",
        ),
        (
            json!({"repo": "o/n", "file": "f.gguf", "alias": "a/b", "target_node": "target"}),
            "invalid alias: single segment of [A-Za-z0-9._-], no '..'",
        ),
    ] {
        let r = pull(body).await;
        assert_eq!((r.status, r.json()), (400, json!({ "error": error })));
    }
    target.set("/models/pull", 409, "busy");
    let r = pull(json!({"repo": "o/n", "file": "f.gguf", "target_node": "target"})).await;
    assert_eq!((r.status, r.body.as_str()), (409, "busy"));
    // A 2xx answer that is not JSON is the agent accepting the pull (C75,
    // #55; v0.9.7 answers 502 target agent unreachable).
    target.set("/models/pull", 200, "not json");
    let r = pull(json!({"repo": "o/n", "file": "f.gguf", "target_node": "target"})).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["agent_reply"], "not json");
}

async fn create_profile_with(cp: &Cp, headers: &[(&str, &str)], name: &str, profile: Value) {
    let body = json!({"name": name, "profile": profile}).to_string();
    let r = call(cp.port, "POST", "/api/profiles", headers, &body).await;
    assert_eq!(r.status, 201, "{}", r.body);
}

// ── observability: /metrics, /api/state, /events ──────────────────────

fn count(fake: &Fake, method: &str, path: &str) -> usize {
    fake.state
        .lock()
        .unwrap()
        .seen
        .iter()
        .filter(|(m, p, _, _)| m == method && p == path)
        .count()
}

#[tokio::test]
async fn metrics_render_the_registry_with_release_numbers_and_escaped_labels() {
    let cp = start_cp(AuthConfig::default()).await;
    let hardware = json!({
        "ram_free_mb": 1.0, "ram_total_mb": 1.5, "cpu_cores": 8, "cpu_temp_c": 1e20,
        "gpus": [{"index": 0, "free_mb": 0.5, "total_mb": 250.5, "power_draw_w": 0.1, "temp_c": 40},
                 {"index": 1, "free_mb": 10.0, "total_mb": 20}]});
    for (node, extra) in [
        ("gpu", json!({"hardware": hardware, "auto_restart": true})),
        ("q\"x\nfake_metric 1", json!({"auto_restart": false})),
        ("old", json!({})),
    ] {
        let mut body = json!({"node_id": node, "hostname": "h", "agent_url": null});
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        assert_eq!(post(cp.port, "/register", &body).await.status, 200);
    }
    exec(
        &cp,
        "update nodes set registered_at = '2000-01-01 00:00:03' where node_id = 'gpu';
         update nodes set registered_at = '2000-01-01 00:00:02' where node_id like 'q%';
         update nodes set registered_at = '2000-01-01 00:00:01',
           last_seen_at = datetime('now', '-500 seconds') where node_id = 'old';",
    );
    let r = get(cp.port, "/metrics").await;
    assert_eq!(r.status, 200);
    assert_eq!(
        header(&r, "content-type"),
        Some("text/plain; version=0.0.4; charset=utf-8")
    );
    let series: Vec<&str> = r.body.lines().filter(|l| !l.starts_with('#')).collect();
    assert_eq!(
        series,
        [
            BUILD_INFO,
            "witchgrid_up 1",
            "witchgrid_nodes_total 3",
            "witchgrid_node_up{node=\"gpu\"} 1",
            "witchgrid_node_up{node=\"q\\\"x\\nfake_metric 1\"} 1",
            "witchgrid_node_up{node=\"old\"} 0",
            "witchgrid_node_last_seen_seconds{node=\"gpu\"} 0",
            "witchgrid_node_last_seen_seconds{node=\"q\\\"x\\nfake_metric 1\"} 0",
            "witchgrid_node_last_seen_seconds{node=\"old\"} 500",
            "witchgrid_node_auto_restart{node=\"gpu\"} 1",
            "witchgrid_node_auto_restart{node=\"q\\\"x\\nfake_metric 1\"} 0",
            "witchgrid_node_cpu_cores{node=\"gpu\"} 8",
            "witchgrid_node_ram_free_mb{node=\"gpu\"} 1",
            "witchgrid_node_ram_total_mb{node=\"gpu\"} 1.5",
            "witchgrid_gpu_free_mb{node=\"gpu\",gpu=\"0\"} 0.5",
            "witchgrid_gpu_free_mb{node=\"gpu\",gpu=\"1\"} 10",
            "witchgrid_gpu_total_mb{node=\"gpu\",gpu=\"0\"} 250.5",
            "witchgrid_gpu_total_mb{node=\"gpu\",gpu=\"1\"} 20",
            "witchgrid_gpu_used_mb{node=\"gpu\",gpu=\"0\"} 250.0",
            "witchgrid_gpu_used_mb{node=\"gpu\",gpu=\"1\"} 10",
            "witchgrid_gpu_power_watts{node=\"gpu\",gpu=\"0\"} 0.1",
            "witchgrid_gpu_temp_celsius{node=\"gpu\",gpu=\"0\"} 40",
            "witchgrid_node_cpu_temp_celsius{node=\"gpu\"} 1e+20",
        ]
    );
    assert!(!r.body.lines().any(|l| l.starts_with("fake_metric")));
    // A GPU entry the release cannot subtract made its whole scrape 500;
    // here only that entry is skipped (C60).
    exec(
        &cp,
        "update nodes set hardware_json = '{\"gpus\":[{\"index\":0,\"free_mb\":\"5\",\"total_mb\":10}]}' \
         where node_id = 'old'",
    );
    let skipped = get(cp.port, "/metrics").await;
    assert_eq!(skipped.status, 200, "{}", skipped.body);
    let without: Vec<&str> = skipped
        .body
        .lines()
        .filter(|l| !l.starts_with('#'))
        .collect();
    assert_eq!(without, series);
}

#[tokio::test]
async fn metrics_skip_malformed_gpu_entries_for_their_node_only() {
    let cp = start_cp(AuthConfig::default()).await;
    for node in ["good", "bad", "worse"] {
        assert_eq!(
            post(
                cp.port,
                "/register",
                &json!({"node_id": node, "hostname": node})
            )
            .await
            .status,
            200
        );
    }
    exec(
        &cp,
        r#"update nodes set registered_at = '2000-01-01 00:00:03',
             hardware_json = '{"ram_free_mb":5,"gpus":[{"index":0,"free_mb":1,"total_mb":3,"temp_c":40}]}'
             where node_id = 'good';
           update nodes set registered_at = '2000-01-01 00:00:02',
             hardware_json = '{"cpu_cores":4,"gpus":[{"index":0,"total_mb":3,"temp_c":41},
               {"free_mb":1,"total_mb":2},{"index":2,"free_mb":1},{"index":3,"free_mb":1,"total_mb":9}]}'
             where node_id = 'bad';
           update nodes set registered_at = '2000-01-01 00:00:01',
             hardware_json = '{"gpus":7}' where node_id = 'worse';"#,
    );
    let r = get(cp.port, "/metrics").await;
    assert_eq!(r.status, 200, "{}", r.body);
    let series: Vec<&str> = r.body.lines().filter(|l| !l.starts_with('#')).collect();
    assert_eq!(
        series,
        [
            BUILD_INFO,
            "witchgrid_up 1",
            "witchgrid_nodes_total 3",
            "witchgrid_node_up{node=\"good\"} 1",
            "witchgrid_node_up{node=\"bad\"} 1",
            "witchgrid_node_up{node=\"worse\"} 1",
            "witchgrid_node_last_seen_seconds{node=\"good\"} 0",
            "witchgrid_node_last_seen_seconds{node=\"bad\"} 0",
            "witchgrid_node_last_seen_seconds{node=\"worse\"} 0",
            "witchgrid_node_cpu_cores{node=\"bad\"} 4",
            "witchgrid_node_ram_free_mb{node=\"good\"} 5",
            "witchgrid_gpu_free_mb{node=\"good\",gpu=\"0\"} 1",
            "witchgrid_gpu_free_mb{node=\"bad\",gpu=\"3\"} 1",
            "witchgrid_gpu_total_mb{node=\"good\",gpu=\"0\"} 3",
            "witchgrid_gpu_total_mb{node=\"bad\",gpu=\"3\"} 9",
            "witchgrid_gpu_used_mb{node=\"good\",gpu=\"0\"} 2",
            "witchgrid_gpu_used_mb{node=\"bad\",gpu=\"3\"} 8",
            "witchgrid_gpu_temp_celsius{node=\"good\",gpu=\"0\"} 40",
        ]
    );
    // Still 15 HELP/TYPE pairs, one per metric.
    assert_eq!(r.body.matches("# TYPE ").count(), 15);
    assert_eq!(r.body.matches("# HELP ").count(), 15);
}

/// An open `/events` connection: the response head and the decoded body
/// received so far.
struct EventStream {
    stream: TcpStream,
    raw: Vec<u8>,
}

impl EventStream {
    async fn open(port: u16) -> Self {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream
            .write_all(b"GET /events HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .unwrap();
        EventStream {
            stream,
            raw: Vec::new(),
        }
    }

    fn split(&self) -> Option<(String, String)> {
        let end = self.raw.windows(4).position(|w| w == b"\r\n\r\n")?;
        let head = String::from_utf8_lossy(&self.raw[..end]).into_owned();
        let mut rest = &self.raw[end + 4..];
        let mut body = Vec::new();
        while let Some(line_end) = rest.windows(2).position(|w| w == b"\r\n") {
            let size =
                usize::from_str_radix(std::str::from_utf8(&rest[..line_end]).unwrap(), 16).unwrap();
            if rest.len() < line_end + 2 + size + 2 {
                break;
            }
            body.extend_from_slice(&rest[line_end + 2..line_end + 2 + size]);
            rest = &rest[line_end + 2 + size + 2..];
        }
        Some((head, String::from_utf8(body).unwrap()))
    }

    /// Read until the decoded body satisfies `done`.
    async fn until(&mut self, done: impl Fn(&str) -> bool) -> (String, String) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some((head, body)) = self.split()
                && done(&body)
            {
                return (head, body);
            }
            let mut chunk = [0u8; 4096];
            let left = deadline.saturating_duration_since(Instant::now());
            let n = tokio::time::timeout(left, self.stream.read(&mut chunk))
                .await
                .expect("event stream deadline")
                .unwrap();
            assert!(n > 0, "event stream closed");
            self.raw.extend_from_slice(&chunk[..n]);
        }
    }
}

async fn wait_for(what: &str, check: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn state_snapshot_and_event_stream_push_changes_keepalive_and_stop() {
    let tuning = Tuning {
        sse_poll: Duration::from_millis(50),
        sse_keepalive_ticks: 3,
        ..Tuning::default()
    };
    let cp = start_cp_tuned(
        AuthConfig {
            shared_secret: "sek".into(),
            ..AuthConfig::default()
        },
        None,
        tuning,
    )
    .await;
    let bearer = [("Authorization", "Bearer sek")];
    let agent = Fake::start().await;
    agent.set(
        "/services",
        200,
        r#"[{"id":"s1","profile":"p","port":18080,"alive":true,"device":"gpu","extra":1},
            {"id":"s2","profile":"q","port":1.5,"alive":1},{"id":"bad"},{"id":"s3","profile":"r","port":1,"alive":true}]"#,
    );
    let broken = Fake::start().await;
    broken.set("/services", 500, "[]");
    let dead = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_url = format!("http://127.0.0.1:{}", dead.local_addr().unwrap().port());
    drop(dead);
    for (node, url) in [("a", agent.url()), ("b", broken.url()), ("dead", dead_url)] {
        let body = json!({"node_id": node, "hostname": node, "agent_url": url, "role": "gpu"});
        let r = call(cp.port, "POST", "/register", &bearer, &body.to_string()).await;
        assert_eq!(r.status, 200);
    }
    let r = call(
        cp.port,
        "POST",
        "/register",
        &bearer,
        r#"{"node_id":"cold","hostname":"c"}"#,
    )
    .await;
    assert_eq!(r.status, 200);
    exec(
        &cp,
        "update nodes set last_seen_at = datetime('now', '-500 seconds') where node_id = 'cold'",
    );
    let r = get(cp.port, "/api/state").await;
    assert_eq!(r.status, 200);
    assert_eq!(header(&r, "content-type"), Some("application/json"));
    let expected = r#"{"services":[{"id":"s1","profile":"p","node":"a","port":18080,"alive":true,"device":"gpu","state":null},{"id":"s2","profile":"q","node":"a","port":1.5,"alive":1,"device":null,"state":null}],"nodes":[{"node_id":"a","role":"gpu","up":true},{"node_id":"b","role":"gpu","up":true},{"node_id":"dead","role":"gpu","up":true},{"node_id":"cold","role":"worker","up":false}]}"#;
    assert_eq!(r.body, expected);
    // The fan-out carries the bearer.
    assert_eq!(agent.seen("/services")[0].0.as_deref(), Some("Bearer sek"));

    let mut events = EventStream::open(cp.port).await;
    let (head, body) = events.until(|b| b.contains("\n\n") && b.len() > 14).await;
    assert!(head.starts_with("HTTP/1.1 200 "));
    for line in [
        "content-type: text/event-stream",
        "cache-control: no-cache",
        "connection: keep-alive",
        "x-accel-buffering: no",
    ] {
        assert!(head.contains(line), "{line} missing from {head}");
    }
    assert!(body.starts_with(&format!(
        "retry: 3000\n\nevent: state\ndata: {expected}\n\n"
    )));
    // Unchanged ticks: a keepalive after three of them, no second event.
    let (_, body) = events.until(|b| b.contains(": keepalive\n\n")).await;
    assert_eq!(body.matches("event: state").count(), 1);
    // A change is pushed on the next tick.
    agent.set(
        "/services",
        200,
        r#"[{"id":"s9","profile":"p","port":1,"alive":false}]"#,
    );
    let (_, body) = events
        .until(|b| b.matches("event: state").count() == 2)
        .await;
    assert!(body.contains(r#"data: {"services":[{"id":"s9","profile":"p","node":"a","port":1,"alive":false,"device":null,"state":null}],"#));
    assert_eq!(cp.app.sse_streams.load(Ordering::SeqCst), 1);

    // The client goes away: the producer ends and agent polling stops.
    drop(events);
    wait_for("the /events producer to stop", || {
        cp.app.sse_streams.load(Ordering::SeqCst) == 0
    })
    .await;
    let polled = count(&agent, "GET", "/services");
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(count(&agent, "GET", "/services"), polled);
}

#[tokio::test]
async fn event_stream_requires_the_bearer_when_reads_are_protected() {
    let cp = start_cp(AuthConfig {
        shared_secret: "sek".into(),
        protect_read: true,
        ..AuthConfig::default()
    })
    .await;
    for path in [
        "/events",
        "/api/state",
        "/metrics",
        "/api/bench",
        "/api/bench/x",
    ] {
        assert_eq!(get(cp.port, path).await.status, 401, "{path}");
    }
    let r = call(
        cp.port,
        "GET",
        "/metrics",
        &[("Authorization", "Bearer sek")],
        "",
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(
        call(cp.port, "POST", "/api/bench", &[], "{}").await.status,
        401
    );
    assert_eq!(cp.app.sse_streams.load(Ordering::SeqCst), 0);
}

// ── bench ─────────────────────────────────────────────────────────────

const COMPLETION: &str = r#"{"content":"hello","tokens_predicted":10,"timings":{"prompt_ms":12.7,"predicted_ms":500.0}}"#;

struct BenchFleet {
    cp: Cp,
    agent: Fake,
    workload: Workload,
}

async fn bench_fleet(secret: &str, ready_timeout_s: i64) -> BenchFleet {
    let cp = start_cp_tuned(
        AuthConfig {
            shared_secret: secret.into(),
            ..AuthConfig::default()
        },
        None,
        Tuning {
            bench_ready_timeout_s: ready_timeout_s,
            ..Tuning::default()
        },
    )
    .await;
    let workload = Workload::start(Act::Json(200, "application/json", COMPLETION.into())).await;
    workload.ready_in(Duration::ZERO);
    let agent = Fake::start().await;
    agent.set("GET /services", 200, "[]");
    agent.set("/port_check", 200, r#"{"available":true}"#);
    agent.set("POST /services", 201, r#"{"id":"svc-b"}"#);
    agent.set("/services/stop", 200, r#"{"ok":true}"#);
    let headers = [("Authorization", format!("Bearer {secret}"))];
    let headers: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let gpus = json!({"gpus": [{"index": 0, "free_mb": 20000, "total_mb": 24000},
                               {"index": 1, "free_mb": 4000, "total_mb": 8000}]});
    let model = json!([{"alias": "m7", "path": "/m/m7.gguf", "size_mb": 5000, "architecture": "llama",
                        "n_layers": 32, "n_heads": 32, "n_kv_heads": 8, "embedding_length": 4096}]);
    for body in [
        json!({"node_id": "n1", "hostname": "h", "agent_url": agent.url(), "hardware": gpus,
               "runtime": {"llama_server": {"build_hash": "abc123"}}, "models": model}),
        json!({"node_id": "cpu", "hostname": "h", "agent_url": agent.url(), "hardware": {},
               "models": model}),
    ] {
        let r = call(cp.port, "POST", "/register", &headers, &body.to_string()).await;
        assert_eq!(r.status, 200, "{}", r.body);
    }
    let base = json!({"binary": "llama-server", "intent": {"gpu_layers": 99}, "context": 4096,
                      "kv_type": "f16", "default_port": workload.port, "model_alias": "m7"});
    let mut nodp = base.clone();
    nodp.as_object_mut().unwrap().remove("default_port");
    let mut noctx = base.clone();
    noctx.as_object_mut().unwrap().remove("context");
    let mut badport = base.clone();
    badport["default_port"] = json!("18000");
    let mut big = base.clone();
    big["context"] = json!(100_000_000);
    for (name, profile) in [
        ("b1", base),
        ("nodp", nodp),
        ("noctx", noctx),
        ("badport", badport),
        ("big", big),
        (
            "nomodel",
            json!({"binary": "llama-server", "context": 4096, "kv_type": "f16", "default_port": 1}),
        ),
    ] {
        create_profile_with(&cp, &headers, name, profile).await;
    }
    BenchFleet {
        cp,
        agent,
        workload,
    }
}

impl BenchFleet {
    async fn start(&self, body: Value) -> Reply {
        let auth = self.cp.app.config.auth.shared_secret.clone();
        let bearer = format!("Bearer {auth}");
        call(
            self.cp.port,
            "POST",
            "/api/bench",
            &[("Authorization", bearer.as_str())],
            &body.to_string(),
        )
        .await
    }

    /// Start a run and wait until its row leaves `pending`.
    async fn run(&self, body: Value, settled: &[&str]) -> Value {
        let r = self.start(body).await;
        assert_eq!(r.status, 202, "{}", r.body);
        let id = r.json()["bench_id"].as_str().unwrap().to_owned();
        self.wait(&id, settled).await
    }

    async fn wait(&self, id: &str, settled: &[&str]) -> Value {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let row = get(self.cp.port, &format!("/api/bench/{id}")).await.json();
            if settled.contains(&row["status"].as_str().unwrap()) {
                return row;
            }
            assert!(Instant::now() < deadline, "bench {id} stuck at {row}");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

fn bench(extra: Value) -> Value {
    let mut body = json!({"target_node": "n1", "profile_name": "b1", "prompt": "hi",
                          "n_predict": 7, "repetitions": 3});
    body.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    body
}

#[tokio::test]
async fn bench_spawns_measures_stops_and_records_medians() {
    let fleet = bench_fleet("sek", 120).await;
    let r = fleet.start(bench(json!({}))).await;
    assert_eq!(r.status, 202);
    let id = r.json()["bench_id"].as_str().unwrap().to_owned();
    assert_eq!(id.len(), 16);
    assert!(
        id.chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_lowercase())
    );
    assert_eq!(
        r.body,
        format!(r#"{{"bench_id":"{id}","target_node":"n1","profile_name":"b1"}}"#)
    );
    let row = fleet.wait(&id, &["complete"]).await;
    assert_eq!(row["build_hash"], "abc123");
    assert_eq!(row["ttft_ms_median"], 12.0);
    assert_eq!(row["tok_per_sec_median"], 20.0);
    assert_eq!(row["tokens_predicted_median"], 10);
    assert_eq!(row["output_excerpt"], "hello");
    assert_eq!(row["error"], Value::Null);
    assert!(row["total_ms_median"].as_f64().unwrap() >= 0.0);
    // Release member order and number spelling (REAL 12.0 prints as 12).
    let text = get(fleet.cp.port, &format!("/api/bench/{id}")).await.body;
    assert!(
        text.starts_with(&format!(
            r#"{{"id":"{id}","node_id":"n1","profile_name":"b1","build_hash":"abc123","prompt":"hi","n_predict":7,"repetitions":3,"ttft_ms_median":12,"tok_per_sec_median":20,"total_ms_median":"#
        )),
        "{text}"
    );
    assert!(text.contains(r#","tokens_predicted_median":10,"output_excerpt":"hello","status":"complete","error":null,"started_at":""#));

    // Agent RPCs: listing, port check, spawn with the stamped profile, stop.
    let spawns: Vec<(Option<String>, String)> = fleet
        .agent
        .state
        .lock()
        .unwrap()
        .seen
        .iter()
        .filter(|(m, p, _, _)| m == "POST" && p == "/services")
        .map(|(_, _, a, b)| (a.clone(), b.clone()))
        .collect();
    assert_eq!(spawns.len(), 1);
    assert_eq!(count(&fleet.agent, "GET", "/services"), 1);
    assert_eq!(count(&fleet.agent, "POST", "/port_check"), 1);
    let spawn: Value = serde_json::from_str(&spawns[0].1).unwrap();
    assert_eq!(spawns[0].0.as_deref(), Some("Bearer sek"));
    assert_eq!(spawn["profile"]["__name"], "b1");
    assert_eq!(spawn["model"], "/m/m7.gguf");
    assert_eq!(spawn["port"], fleet.workload.port);
    assert_eq!(spawn["gpus"], json!([0]));
    assert_eq!(spawn["tensor_split"], Value::Null);
    assert_eq!(spawn["_auth_token"], "sek");
    let stops = fleet.agent.seen("/services/stop");
    assert_eq!(stops.len(), 1);
    assert_eq!(
        serde_json::from_str::<Value>(&stops[0].1).unwrap(),
        json!({"id": "svc-b", "_auth_token": "sek"})
    );
    // The completion request: the libwebsockets head, no bearer.
    let requests = fleet.workload.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[0],
        "POST /completion HTTP/1.1\r\nPragma: no-cache\r\nCache-Control: no-cache\r\nHost: 127.0.0.1\r\n\
         Origin: http://127.0.0.1\r\nconnection: close\r\nContent-Type: application/json\r\n\
         Content-Length: 44\r\n\r\n{\"prompt\":\"hi\",\"n_predict\":7,\"stream\":false}"
    );

    let list = get(fleet.cp.port, "/api/bench").await;
    assert_eq!(list.json().as_array().unwrap().len(), 1);
    let r = get(fleet.cp.port, "/api/bench/").await;
    assert_eq!(
        (r.status, r.body.as_str()),
        (400, r#"{"error":"bench id required"}"#)
    );
    // C79 (#21): the query is not part of the id (v0.9.7: 404 "id?x=1").
    let plain = get(fleet.cp.port, &format!("/api/bench/{id}")).await;
    let r = get(fleet.cp.port, &format!("/api/bench/{id}?x=1")).await;
    assert_eq!((r.status, r.json()), (200, plain.json()));
}

/// C70 (#68): bench readiness is a wall-clock budget. An upstream that
/// accepts and never answers holds each probe for the 5 s client timeout;
/// v0.9.7 counts probes, so its 120 "seconds" can last ~12 minutes. Here a
/// 2 s budget ends at 2 s, with the release's error text, and the service
/// is stopped.
#[tokio::test]
async fn bench_readiness_is_wall_clock_bounded_against_a_hanging_upstream_c70() {
    let fleet = bench_fleet("", 2).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hang_port = listener.local_addr().unwrap().port();
    let hold = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            held.push(socket);
        }
    });
    let profile = json!({"binary": "llama-server", "intent": {"gpu_layers": 99}, "context": 4096,
                         "kv_type": "f16", "default_port": hang_port, "model_alias": "m7"});
    create_profile_with(&fleet.cp, &[("Authorization", "Bearer ")], "hang", profile).await;
    let started = Instant::now();
    let row = fleet
        .run(bench(json!({"profile_name": "hang"})), &["error"])
        .await;
    let elapsed = started.elapsed();
    assert_eq!(
        row["error"].as_str(),
        Some("service didn't become ready in 2s")
    );
    assert!(elapsed >= Duration::from_secs(2), "{elapsed:?}");
    // Budget + one probe timeout (5 s) + 1 s margin; v0.9.7 takes ~12 s.
    assert!(elapsed < Duration::from_secs(2 + 5 + 1), "{elapsed:?}");
    assert_eq!(fleet.agent.seen("/services/stop").len(), 1);
    hold.abort();
}

fn bench_rows(fleet: &BenchFleet) -> i64 {
    fleet
        .cp
        .app
        .db()
        .query_row("select count(*) from bench_runs", [], |r| r.get(0))
        .unwrap()
}

/// The row an error ended: `error`, with completed_at (C71, #65).
fn assert_terminal_error(row: &Value, message: &str) {
    assert_eq!(row["status"], "error", "{row}");
    assert_eq!(row["error"].as_str(), Some(message), "{row}");
    assert!(row["completed_at"].is_string(), "completed_at unset: {row}");
}

#[tokio::test]
async fn bench_validation_error_paths_and_cleanup() {
    let fleet = bench_fleet("", 2).await;
    for (body, status, text) in [
        ("x", 400, r#"{"error":"bad json"}"#),
        ("", 400, r#"{"error":"bad json"}"#),
        (
            "null",
            400,
            r#"{"error":"target_node, profile_name, prompt required"}"#,
        ),
        (
            "{}",
            400,
            r#"{"error":"target_node, profile_name, prompt required"}"#,
        ),
        // v0.9.7: 500 internal for these (C71).
        ("[]", 400, r#"{"error":"body must be a JSON object"}"#),
        ("5", 400, r#"{"error":"body must be a JSON object"}"#),
        (
            r#"{"target_node":"n1","profile_name":"b1","prompt":{"a":1}}"#,
            400,
            r#"{"error":"prompt must be a string"}"#,
        ),
    ] {
        let r = call(fleet.cp.port, "POST", "/api/bench", &[], body).await;
        assert_eq!((r.status, r.body.as_str()), (status, text), "{body}");
    }
    assert_eq!(bench_rows(&fleet), 0);

    // Errors the task finds: terminal `error` rows with completed_at.
    for (body, message) in [
        (json!({"target_node": "ghost"}), "no agent for node: ghost"),
        (
            json!({"profile_name": "nomodel"}),
            "no model resolvable for profile nomodel on node n1",
        ),
        (
            json!({"profile_name": "big"}),
            "bench: no GPU subset on n1 fits this profile",
        ),
    ] {
        let row = fleet.run(bench(body), &["error"]).await;
        assert_terminal_error(&row, message);
        assert_eq!(row["build_hash"], Value::Null);
    }
    assert!(fleet.agent.seen("/services").is_empty());

    // Spawn refused, then spawned but never ready (stopped on the way out).
    fleet.agent.set("POST /services", 500, "boom");
    let row = fleet.run(bench(json!({})), &["error"]).await;
    assert_terminal_error(&row, "spawn HTTP 500: boom");
    assert_eq!(row["build_hash"], "abc123");
    fleet.agent.set("POST /services", 201, r#"{"id":"svc-b"}"#);
    fleet.workload.state.lock().unwrap().ready_at = None;
    let row = fleet.run(bench(json!({})), &["error"]).await;
    assert_terminal_error(&row, "service didn't become ready in 2s");
    assert_eq!(fleet.workload.probes(), 2);
    assert_eq!(fleet.agent.seen("/services/stop").len(), 1);

    // Completion failures are skipped: zeros and an empty excerpt.
    fleet.workload.ready_in(Duration::ZERO);
    *fleet.workload.act.lock().unwrap() = Act::Json(500, "application/json", "{}".into());
    let row = fleet
        .run(bench(json!({"repetitions": 2})), &["complete"])
        .await;
    for key in ["ttft_ms_median", "tok_per_sec_median", "total_ms_median"] {
        assert_eq!(row[key], 0.0, "{key}");
    }
    assert_eq!(row["tokens_predicted_median"], 0);
    assert_eq!(row["output_excerpt"], "");
    assert_eq!(fleet.agent.seen("/services/stop").len(), 2);

    // A 2xx answer the release cannot parse: its task dies with the
    // service running and the row `running`. Rust stops the service (C35)
    // and ends the row `error` (C71).
    *fleet.workload.act.lock().unwrap() = Act::Json(200, "text/plain", "not json".into());
    let row = fleet
        .run(bench(json!({"repetitions": 2})), &["error"])
        .await;
    assert!(row["completed_at"].is_string(), "{row}");
    assert!(
        row["error"]
            .as_str()
            .unwrap()
            .starts_with("bench aborted: "),
        "{row}"
    );
    assert_eq!(fleet.agent.seen("/services/stop").len(), 3);

    // An unreachable agent records the release's transport text.
    let dead = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_url = format!("http://127.0.0.1:{}", dead.local_addr().unwrap().port());
    drop(dead);
    exec(
        &fleet.cp,
        &format!("update nodes set agent_url = '{dead_url}' where node_id = 'n1'"),
    );
    let row = fleet.run(bench(json!({})), &["error"]).await;
    assert_terminal_error(&row, "spawn failed: HTTP request failed or timed out");
    let rows: i64 = fleet
        .cp
        .app
        .db()
        .query_row(
            "select count(*) from bench_runs where status != 'complete' \
             and (status != 'error' or completed_at is null)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rows, 0);
}

/// C71 (#65): what v0.9.7 accepts with a 202 and then leaves `queued` or
/// `spawning` forever is a 400 before any row exists; the bounds
/// themselves are accepted.
#[tokio::test]
async fn bench_refuses_bad_input_before_writing_a_row_c71() {
    let fleet = bench_fleet("", 2).await;
    for (body, message) in [
        (
            json!({"n_predict": "7"}),
            "n_predict must be an integer 1-131072",
        ),
        (
            json!({"n_predict": 3_000_000_000_i64}),
            "n_predict must be an integer 1-131072",
        ),
        (
            json!({"n_predict": 0}),
            "n_predict must be an integer 1-131072",
        ),
        (
            json!({"n_predict": 131_073}),
            "n_predict must be an integer 1-131072",
        ),
        (
            json!({"n_predict": [7]}),
            "n_predict must be an integer 1-131072",
        ),
        (
            json!({"repetitions": 3e9}),
            "repetitions must be an integer 1-1000",
        ),
        (
            json!({"repetitions": 0}),
            "repetitions must be an integer 1-1000",
        ),
        (
            json!({"repetitions": -1}),
            "repetitions must be an integer 1-1000",
        ),
        (
            json!({"repetitions": 1001}),
            "repetitions must be an integer 1-1000",
        ),
        (
            json!({"repetitions": "3"}),
            "repetitions must be an integer 1-1000",
        ),
        (json!({"target_node": [1]}), "target_node must be a string"),
        (json!({"profile_name": {}}), "profile_name must be a string"),
        (json!({"profile_name": "zz"}), "unknown profile: zz"),
        (json!({"profile_name": 5}), "unknown profile: 5"),
        (
            json!({"profile_name": "nodp"}),
            "profile nodp has no default_port (bench spawns on it)",
        ),
        (
            json!({"profile_name": "badport"}),
            "profile badport default_port must be an integer 1-65535",
        ),
    ] {
        let r = fleet.start(bench(body.clone())).await;
        assert_eq!(r.status, 400, "{body}: {}", r.body);
        assert_eq!(r.json(), json!({"error": message}), "{body}");
    }
    // The estimate cannot size a profile without context on a node that
    // holds its model.
    let r = fleet.start(bench(json!({"profile_name": "noctx"}))).await;
    assert_eq!(r.status, 400, "{}", r.body);
    let message = r.json()["error"].as_str().unwrap().to_owned();
    assert!(
        message
            .starts_with("profile noctx cannot be sized on node n1 (needs context and kv_type): "),
        "{message}"
    );
    assert_eq!(bench_rows(&fleet), 0);
    assert!(fleet.agent.state.lock().unwrap().seen.is_empty());

    // The bounds, the release's conversions (float truncated, null as the
    // default) and scalar text are still a 202.
    for body in [
        json!({"n_predict": 1, "repetitions": 1}),
        json!({"n_predict": 131_072, "repetitions": 1}),
        json!({"n_predict": 2.9, "repetitions": 1.5}),
        json!({"n_predict": null, "repetitions": 1, "prompt": 5}),
    ] {
        let row = fleet.run(bench(body.clone()), &["complete"]).await;
        assert_eq!(row["error"], Value::Null, "{body}");
    }
    let r = fleet.start(bench(json!({"repetitions": 1000}))).await;
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(bench_rows(&fleet), 5);
}

/// C71 (#66): a 2xx spawn reply without a usable id ends the row `error`;
/// the service the agent lists on the bench's port is stopped by its id.
#[tokio::test]
async fn bench_unusable_spawn_replies_are_errors_and_cleaned_up_c71() {
    let fleet = bench_fleet("sek", 2).await;
    let port = fleet.workload.port;
    for (reply, why) in [
        ("notjson", "reply is not JSON"),
        ("{}", "reply has no id"),
        ("[]", "reply is a JSON array"),
    ] {
        fleet.agent.set("POST /services", 200, reply);
        fleet.agent.set("GET /services", 200, "[]");
        let listed = json!([{"id": "other", "port": port + 1, "alive": true},
                            {"id": "svc-leak", "profile": "b1", "port": port, "alive": true}]);
        fleet
            .agent
            .on_hit("POST /services", "GET /services", 200, listed.to_string());
        let stops = fleet.agent.seen("/services/stop").len();
        let row = fleet.run(bench(json!({})), &["error"]).await;
        // The error is written first, then completed by the cleanup.
        let expected = format!(
            "spawn reply has no service id ({why}); stopped service svc-leak on port {port}"
        );
        let row = if row["error"] == expected {
            row
        } else {
            wait_for("the cleanup text", || {
                fleet
                    .cp
                    .app
                    .db()
                    .query_row(
                        "select error from bench_runs order by rowid desc limit 1",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .unwrap()
                    == expected
            })
            .await;
            get(
                fleet.cp.port,
                &format!("/api/bench/{}", row["id"].as_str().unwrap()),
            )
            .await
            .json()
        };
        assert_terminal_error(&row, &expected);
        let stop = fleet.agent.seen("/services/stop");
        assert_eq!(stop.len(), stops + 1, "{reply}");
        assert_eq!(
            serde_json::from_str::<Value>(&stop[stops].1).unwrap(),
            json!({"id": "svc-leak", "_auth_token": "sek"})
        );
        assert_eq!(stop[stops].0.as_deref(), Some("Bearer sek"));
    }
    assert!(fleet.workload.requests().is_empty());

    // Nothing on that port: no stop, and the error text says so.
    fleet.agent.set("POST /services", 200, "{}");
    fleet.agent.set("GET /services", 200, "[]");
    let stops = fleet.agent.seen("/services/stop").len();
    let r = fleet.start(bench(json!({}))).await;
    let id = r.json()["bench_id"].as_str().unwrap().to_owned();
    let expected = format!(
        "spawn reply has no service id (reply has no id); no service on port {port} found to stop"
    );
    wait_for("the not-found text", || {
        fleet
            .cp
            .app
            .db()
            .query_row("select error from bench_runs where id = ?", [&id], |r| {
                r.get::<_, Option<String>>(0)
            })
            .unwrap()
            .as_deref()
            == Some(expected.as_str())
    })
    .await;
    let row = get(fleet.cp.port, &format!("/api/bench/{id}")).await.json();
    assert_terminal_error(&row, &expected);
    assert_eq!(fleet.agent.seen("/services/stop").len(), stops);
}

/// C88 (#67): a node with no GPUs is benched on CPU (spawned with no GPUs
/// and no split; v0.9.7 ends the run "no GPU subset ... fits"), a numeric
/// `build_hash` is stored and served as its text, and stored text with a
/// NUL is served whole from both read paths (v0.9.7 cuts it at the NUL).
#[tokio::test]
async fn bench_cpu_nodes_numeric_build_hash_and_nul_text_c88() {
    let fleet = bench_fleet("sek", 120).await;
    let row = fleet
        .run(
            bench(json!({"target_node": "cpu", "repetitions": 1})),
            &["complete", "error"],
        )
        .await;
    assert_eq!(row["status"], "complete", "{row}");
    assert_eq!(row["build_hash"], Value::Null);
    let spawns = fleet.agent.seen("/services");
    let spawn = spawns.iter().rfind(|(_, body)| !body.is_empty()).unwrap();
    let sent: Value = serde_json::from_str(&spawn.1).unwrap();
    assert_eq!(sent["gpus"], json!([]), "{sent}");
    assert!(sent["tensor_split"].is_null(), "{sent}");

    // A ghost node is still an error.
    let row = fleet
        .run(bench(json!({"target_node": "ghost"})), &["error"])
        .await;
    assert_terminal_error(&row, "no agent for node: ghost");

    // A numeric build hash: stored as TEXT (what v0.9.7 reads back), served
    // as a JSON string.
    let auth = [("Authorization", "Bearer sek")];
    for (reported, served) in [(json!(12345), "12345"), (json!("e15efe007"), "e15efe007")] {
        let body = json!({"node_id": "n1", "hostname": "h", "agent_url": fleet.agent.url(),
               "hardware": {"gpus": [{"index": 0, "free_mb": 20000, "total_mb": 24000}]},
               "runtime": {"llama_server": {"build_hash": reported}}});
        let r = call(fleet.cp.port, "POST", "/register", &auth, &body.to_string()).await;
        assert_eq!(r.status, 200, "{}", r.body);
        let row = fleet
            .run(bench(json!({"repetitions": 1})), &["complete", "error"])
            .await;
        assert_eq!(row["build_hash"], json!(served), "{row}");
        let (stored, kind): (String, String) = fleet
            .cp
            .app
            .db()
            .query_row(
                "select build_hash, typeof(build_hash) from bench_runs where id = ?",
                [row["id"].as_str().unwrap()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((stored.as_str(), kind.as_str()), (served, "text"));
    }

    // Stored text with a NUL is served whole on both read paths.
    fleet
        .cp
        .app
        .db()
        .execute(
            "insert into bench_runs (id, node_id, profile_name, build_hash, prompt, n_predict, \
             repetitions, output_excerpt, status, started_at, completed_at) values \
             ('00000000000000C8', 'n1', 'b1', ?, ?, 1, 1, ?, 'complete', \
             '2099-01-01T00:00:00Z', '2099-01-01T00:00:01Z')",
            ("ab\u{0}cd", "p\u{0}q", "x\u{0}y"),
        )
        .unwrap();
    let one = get(fleet.cp.port, "/api/bench/00000000000000C8").await;
    assert!(
        one.body.contains(r#""build_hash":"ab\u0000cd""#),
        "{}",
        one.body
    );
    let one = one.json();
    let listed = get(fleet.cp.port, "/api/bench").await;
    assert!(
        listed.body.contains(r#""prompt":"p\u0000q""#),
        "{}",
        listed.body
    );
    let listed = listed.json();
    for row in [&one, &listed[0]] {
        assert_eq!(row["build_hash"], "ab\u{0}cd");
        assert_eq!(row["prompt"], "p\u{0}q");
        assert_eq!(row["output_excerpt"], "x\u{0}y");
    }
}

/// C72 (#68): every bench row a restart left `queued`, `spawning` or
/// `running` is an `error` after the next startup, whatever its age;
/// finished rows are untouched.
#[tokio::test]
async fn bench_rows_left_in_flight_are_finished_at_startup_c72() {
    let cp = start_cp(AuthConfig::default()).await;
    exec(
        &cp,
        "insert into bench_runs (id, node_id, profile_name, prompt, n_predict, repetitions, status, started_at) values
           ('old', 'n', 'p', 'x', 1, 1, 'running', datetime('now', '-11 minutes')),
           ('new', 'n', 'p', 'x', 1, 1, 'running', datetime('now', '-9 minutes')),
           ('queued', 'n', 'p', 'x', 1, 1, 'queued', datetime('now', '-60 minutes')),
           ('spawning', 'n', 'p', 'x', 1, 1, 'spawning', datetime('now'));
         insert into bench_runs (id, node_id, profile_name, prompt, n_predict, repetitions, status, error,
                                 started_at, completed_at) values
           ('done', 'n', 'p', 'x', 1, 1, 'complete', null, '2026-01-01 00:00:00', '2026-01-01 00:01:00'),
           ('failed', 'n', 'p', 'x', 1, 1, 'error', 'spawn HTTP 500: boom', '2026-01-01 00:00:00',
            '2026-01-01 00:00:09');",
    );
    db::init(&cp.app.db()).unwrap();
    let rows: Vec<(String, String, Option<String>, Option<String>)> = cp
        .app
        .db()
        .prepare("select id, status, error, completed_at from bench_runs order by rowid")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let interrupted = Some("interrupted by a CP restart".to_owned());
    for (id, status, error, completed) in &rows[..4] {
        assert_eq!(
            (status.as_str(), error, completed.is_some()),
            ("error", &interrupted, true),
            "{id}"
        );
    }
    assert_eq!(
        rows[4..].to_vec(),
        [
            (
                "done".into(),
                "complete".into(),
                None,
                Some("2026-01-01 00:01:00".into())
            ),
            (
                "failed".into(),
                "error".into(),
                Some("spawn HTTP 500: boom".into()),
                Some("2026-01-01 00:00:09".into())
            ),
        ]
    );
    // The API shows the swept row as a finished error.
    let r = get(cp.port, "/api/bench/spawning").await.json();
    assert_eq!(r["status"], "error");
    assert_eq!(r["error"], "interrupted by a CP restart");
    assert!(r["completed_at"].is_string(), "{r}");
}

// ── Shutdown ──────────────────────────────────────────────────────────

/// C51: open `/events` streams (dashboard tabs) end on the shutdown
/// signal, so `serve` returns promptly and the WAL checkpoint runs.
#[tokio::test]
async fn shutdown_ends_open_event_streams_and_checkpoints_the_wal() {
    let scratch = Scratch::new();
    let config = Config {
        host: "127.0.0.1".into(),
        port: 0,
        data_dir: Some(scratch.0.clone()),
        stale_node_seconds: 90,
        measure_min_uptime_s: 45,
        auth: AuthConfig::default(),
        curl_search_path: None,
    };
    let connection = db::open(&config.db_path()).unwrap();
    let app = App::with_tuning(
        config,
        connection,
        Tuning {
            sse_poll: Duration::from_millis(50),
            ..Tuning::default()
        },
    );
    let wal = scratch.0.join("witchgrid.db-wal");
    app.db()
        .execute_batch("update cp_settings set value = 'x' where key = 'db_backup_last_path'")
        .unwrap();
    assert!(std::fs::metadata(&wal).unwrap().len() > 0);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(witchgrid_cp::serve(
        Arc::clone(&app),
        listener,
        async move {
            let _ = stop_rx.await;
        },
    ));
    // Two open dashboard tabs, each past its first state frame.
    let mut tabs = Vec::new();
    for _ in 0..2 {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream
            .write_all(b"GET /events HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .unwrap();
        let mut seen = Vec::new();
        let mut buf = [0u8; 4096];
        while !String::from_utf8_lossy(&seen).contains("event: state") {
            let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf))
                .await
                .unwrap()
                .unwrap();
            assert!(n > 0, "stream closed early");
            seen.extend_from_slice(&buf[..n]);
        }
        tabs.push(stream);
    }
    assert_eq!(app.sse_streams.load(Ordering::SeqCst), 2);

    let began = Instant::now();
    stop_tx.send(()).unwrap();
    // Each tab reads its stream to the end, then closes (as a browser does
    // before its EventSource reconnects); a reset would fail `read_to_end`.
    let readers: Vec<_> = tabs
        .into_iter()
        .map(|mut tab| {
            tokio::spawn(async move {
                let mut rest = Vec::new();
                tokio::time::timeout(Duration::from_secs(5), tab.read_to_end(&mut rest))
                    .await
                    .map(|read| read.map(|_| ()))
            })
        })
        .collect();
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("serve hung on open /events streams")
        .unwrap()
        .unwrap();
    let took = began.elapsed();
    assert!(took < witchgrid_cp::server::DRAIN_TIMEOUT / 4, "{took:?}");
    // The checkpoint ran: `wal_checkpoint(TRUNCATE)` empties the WAL.
    assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0);
    for reader in readers {
        reader
            .await
            .unwrap()
            .expect("an /events stream stayed open")
            .unwrap();
    }
    wait_for("producers to stop", || {
        app.sse_streams.load(Ordering::SeqCst) == 0
    })
    .await;
}

// ── DB backup loop ────────────────────────────────────────────────────

fn setting(cp: &Cp, key: &str) -> String {
    cp.app
        .db()
        .query_row("select value from cp_settings where key = ?", [key], |r| {
            r.get(0)
        })
        .unwrap()
}

fn backups(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|d| {
            d.filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn stamped(dir: &std::path::Path) -> Vec<String> {
    backups(dir)
        .into_iter()
        .filter(|n| backup::stamp_of(n).is_some())
        .collect()
}

/// Waits for the backup loop to go quiet after a settings change and returns
/// the stamped backups in `dir`. A pass that read the old settings before
/// the change can still be in flight (on a slow runner one takes hundreds of
/// milliseconds), so a fixed sleep can sample mid-pass: after its write and
/// before its prune or stamp. Quiet here means neither the stamped listing
/// nor `db_backup_last_path` has changed for `QUIET`, many tick periods,
/// and the newest stamped file is the one `db_backup_last_path` names: the
/// file appears when `VACUUM INTO` starts, and on a loaded runner the
/// vacuum alone can outlast `QUIET`, so an unchanged listing alone could
/// still be mid-pass.
async fn settle(cp: &Cp, dir: &std::path::Path) -> Vec<String> {
    const QUIET: Duration = Duration::from_millis(500);
    let deadline = Instant::now() + Duration::from_secs(10);
    let snapshot = || (stamped(dir), setting(cp, "db_backup_last_path"));
    let stamped_newest = |(real, last_path): &(Vec<String>, String)| {
        real.iter()
            .max_by_key(|n| backup::stamp_of(n))
            .is_none_or(|newest| *last_path == format!("{}/{newest}", dir.display()))
    };
    let mut last = snapshot();
    let mut since = Instant::now();
    loop {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let now = snapshot();
        if now != last {
            last = now;
            since = Instant::now();
        } else if since.elapsed() >= QUIET && stamped_newest(&last) {
            return last.0;
        }
        assert!(
            Instant::now() < deadline,
            "backup loop did not go quiet for {QUIET:?} within 10s; last state {last:?}"
        );
    }
}

/// The loop writes stamped backups and prunes them to `db_backup_keep`;
/// C87 (#69): foreign `witchgrid.db.bak.*` names are neither pruned nor
/// counted, and unparsable settings no longer end the loop.
#[tokio::test]
async fn backup_loop_writes_stamps_prunes_and_survives_bad_settings_c87() {
    let cp = start_cp_tuned(
        AuthConfig::default(),
        None,
        Tuning {
            backup_minute: Duration::from_millis(40),
            backup_first_delay: Duration::from_millis(10),
            ..Tuning::default()
        },
    )
    .await;
    let dir = cp._scratch.0.join("bk");
    let dir_text = dir.to_str().unwrap().to_owned();
    std::fs::create_dir(&dir).unwrap();
    let foreign = [
        "other",
        "witchgrid.db.bak.0000000000001",
        "witchgrid.db.bak.zzz",
        "witchgrid.db.bak.old",
    ];
    for name in foreign {
        std::fs::write(dir.join(name), "x").unwrap();
    }
    // An old real backup (a stamp the CP writes), the first to be pruned.
    std::fs::write(dir.join("witchgrid.db.bak.1000000000000"), "old").unwrap();
    exec(
        &cp,
        &format!(
            "update cp_settings set value = '0' where key = 'db_backup_interval_min';
             update cp_settings set value = '2' where key = 'db_backup_keep';
             update cp_settings set value = '{dir_text}' where key = 'db_backup_dir';"
        ),
    );
    let task = tokio::spawn(backup::run(Arc::clone(&cp.app)));
    // Disabled: nothing is written.
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(backups(&dir).len(), 5);
    assert_eq!(setting(&cp, "db_backup_last_at"), "");
    exec(
        &cp,
        "update cp_settings set value = '1' where key = 'db_backup_interval_min'",
    );
    // Keep 2: the old real backup goes once two new ones exist; the foreign
    // names stay and do not count (v0.9.7 keeps `zzz` and `old` as the
    // newest and deletes the fresh backups).
    wait_for("two fresh backups, the old one pruned", || {
        let real = stamped(&dir);
        real.len() == 2 && !real.contains(&"witchgrid.db.bak.1000000000000".to_owned())
    })
    .await;
    // Pause (interval 0) so the directory holds still while it is checked;
    // a pass already under way finishes (write, stamp, prune) first.
    exec(
        &cp,
        "update cp_settings set value = '0' where key = 'db_backup_interval_min'",
    );
    let real = settle(&cp, &dir).await;
    assert_eq!(real.len(), 2, "{real:?}");
    for name in foreign {
        assert!(dir.join(name).exists(), "{name}");
    }
    let newest = real.iter().max_by_key(|n| backup::stamp_of(n)).unwrap();
    assert_eq!(newest.len(), "witchgrid.db.bak.".len() + 13);
    assert_eq!(
        setting(&cp, "db_backup_last_path"),
        format!("{dir_text}/{newest}")
    );
    assert!(setting(&cp, "db_backup_last_at").len() == 19);
    // Each backup is a complete database.
    let copy = rusqlite::Connection::open(dir.join(newest)).unwrap();
    let tables: i64 = copy
        .query_row(
            "select count(*) from sqlite_master where type = 'table' and name in ('nodes', 'bench_runs', 'cp_settings')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(tables, 3);
    drop(copy);
    exec(
        &cp,
        "update cp_settings set value = '1' where key = 'db_backup_interval_min'",
    );

    // An unsafe directory is refused without writing or stamping. A pass
    // that read the old (safe) directory before the change may still be
    // writing there and would stamp `db_backup_last_path` when it finishes,
    // so let it finish before clearing the stamp.
    let unsafe_dir = cp._scratch.0.join("x y");
    exec(
        &cp,
        &format!(
            "update cp_settings set value = '{}' where key = 'db_backup_dir'",
            unsafe_dir.display()
        ),
    );
    settle(&cp, &dir).await;
    exec(
        &cp,
        "update cp_settings set value = '' where key = 'db_backup_last_path'",
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!unsafe_dir.exists());
    assert_eq!(setting(&cp, "db_backup_last_path"), "");
    assert!(!task.is_finished());

    // C87: an unparsable keep uses the default 24: backups are written and
    // nothing is pruned; the loop lives on.
    exec(
        &cp,
        &format!(
            "update cp_settings set value = '{dir_text}' where key = 'db_backup_dir';
             update cp_settings set value = 'x' where key = 'db_backup_keep';"
        ),
    );
    wait_for("backups past keep 2", || stamped(&dir).len() >= 4).await;
    assert!(!task.is_finished());
    // C87: an unparsable interval means off (the default 0), not a dead
    // loop: nothing more is written, and a valid interval resumes backups.
    exec(
        &cp,
        "update cp_settings set value = 'soon' where key = 'db_backup_interval_min';
         update cp_settings set value = '3' where key = 'db_backup_keep';",
    );
    // A pass that read interval 1 before the change finishes (and prunes to
    // the new keep 3); after that nothing more is written.
    let paused = settle(&cp, &dir).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(stamped(&dir), paused);
    assert!(!task.is_finished());
    exec(
        &cp,
        "update cp_settings set value = '1' where key = 'db_backup_interval_min'",
    );
    wait_for("backups to resume, pruned to keep 3", || {
        let now = stamped(&dir);
        now.len() == 3 && now.iter().any(|n| !paused.contains(n))
    })
    .await;
    for name in foreign {
        assert!(dir.join(name).exists(), "{name}");
    }
    assert!(!task.is_finished());
    task.abort();
}

/// C87 (#69): the first backup comes `backup_first_delay` after the loop
/// starts, not a whole interval later (v0.9.7); the next one an interval
/// after it. A backup younger than an interval already in the directory
/// postpones the first pass until it is an interval old. Intervals here are
/// an hour long, so any pass before the test ends is a first pass.
#[tokio::test]
async fn the_first_backup_comes_shortly_after_startup_c87() {
    let tuning = Tuning {
        backup_minute: Duration::from_secs(60),
        backup_first_delay: Duration::from_millis(50),
        ..Tuning::default()
    };
    let cp = start_cp_tuned(AuthConfig::default(), None, tuning).await;
    let dir = cp._scratch.0.join("bk");
    exec(
        &cp,
        &format!(
            "update cp_settings set value = '60' where key = 'db_backup_interval_min';
             update cp_settings set value = '{}' where key = 'db_backup_dir';",
            dir.display()
        ),
    );
    let began = Instant::now();
    let task = tokio::spawn(backup::run(Arc::clone(&cp.app)));
    wait_for("the first backup", || stamped(&dir).len() == 1).await;
    assert!(began.elapsed() < Duration::from_secs(10));
    wait_for("its stamps", || {
        !setting(&cp, "db_backup_last_path").is_empty()
    })
    .await;
    // The next pass is an interval (an hour) away.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(stamped(&dir).len(), 1);
    assert!(!task.is_finished());
    task.abort();

    // A second CP start on the same directory: its newest backup is
    // seconds old, so no backup is taken for most of an hour (v0.9.7: a
    // whole interval as well; a restart loop no longer prunes good backups
    // away, nor goes without one).
    let task = tokio::spawn(backup::run(Arc::clone(&cp.app)));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(stamped(&dir).len(), 1);
    task.abort();
    // An hour-old backup (only) is due at once.
    let only = stamped(&dir).remove(0);
    std::fs::remove_file(dir.join(&only)).unwrap();
    let hour_ago = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis()
        - 3_600_000;
    let old = format!("witchgrid.db.bak.{hour_ago}");
    std::fs::write(dir.join(&old), "old").unwrap();
    std::fs::write(dir.join("witchgrid.db.bak.zzz"), "foreign").unwrap();
    let task = tokio::spawn(backup::run(Arc::clone(&cp.app)));
    wait_for("a backup next to the hour-old one", || {
        stamped(&dir).len() == 2
    })
    .await;
    assert!(stamped(&dir).contains(&old));
    task.abort();
}

/// C53: `VACUUM INTO` runs on its own connection, so the shared
/// connection keeps answering while a backup is copying. Probes run on the
/// test's single-threaded runtime, as handlers do in the CP.
#[tokio::test]
async fn the_shared_connection_stays_usable_while_a_backup_runs() {
    let cp = start_cp(AuthConfig::default()).await;
    let dir = cp._scratch.0.join("bk");
    // Ballast so the copy takes long enough to probe during it.
    exec(
        &cp,
        &format!(
            "create table ballast (b blob);
             with recursive n(i) as (select 1 union all select i + 1 from n where i < 192)
             insert into ballast select randomblob(256 * 1024) from n;
             update cp_settings set value = '{}' where key = 'db_backup_dir';",
            dir.display()
        ),
    );
    let app = Arc::clone(&cp.app);
    let began = Instant::now();
    let backup = tokio::spawn(async move { backup::backup_once(&app).await });
    let mut probes = 0u32;
    let mut slowest = Duration::ZERO;
    while !backup.is_finished() {
        let asked = Instant::now();
        let n: i64 = cp
            .app
            .db()
            .query_row("select count(*) from cp_settings", [], |r| r.get(0))
            .unwrap();
        assert!(n > 0);
        slowest = slowest.max(asked.elapsed());
        probes += 1;
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let took = began.elapsed();
    let pass = backup.await.unwrap();
    let backup::Pass::Wrote { path, pruned } = pass else {
        panic!("backup did not write: {pass:?}");
    };
    assert_eq!(pruned, 0);
    // While the copy ran, every probe got the connection at once (holding
    // the mutex across the copy made the first probe wait for all of it).
    assert!(
        probes >= 3 && slowest < took / 3,
        "{probes} probes, slowest {slowest:?}, backup took {took:?}"
    );
    // The result and bookkeeping are those of the release.
    assert_eq!(setting(&cp, "db_backup_last_path"), path);
    assert_eq!(setting(&cp, "db_backup_last_at").len(), 19);
    let copy = rusqlite::Connection::open(&path).unwrap();
    let rows: i64 = copy
        .query_row("select count(*) from ballast", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 192);
}

// ── MCP ───────────────────────────────────────────────────────────────

async fn mcp(port: u16, headers: &[(&str, &str)], body: &str) -> Reply {
    call(port, "POST", "/mcp", headers, body).await
}

async fn tool(port: u16, headers: &[(&str, &str)], name: &str, args: Value) -> (Value, String) {
    let body = json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call",
                      "params": {"name": name, "arguments": args}});
    let r = mcp(port, headers, &body.to_string()).await;
    assert_eq!(r.status, 200, "{name}: {}", r.body);
    assert!(
        r.body
            .starts_with(r#"{"jsonrpc":"2.0","id":9,"result":{"content":[{"type":"text","text":"#),
        "{}",
        r.body
    );
    let result = r.json()["result"].clone();
    let text = result["content"][0]["text"].as_str().unwrap().to_owned();
    (result["isError"].clone(), text)
}

/// A tools/call refused before the tool runs: (JSON-RPC code, message).
async fn tool_refused(
    port: u16,
    headers: &[(&str, &str)],
    name: &str,
    args: Value,
) -> (i64, String) {
    let body = json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call",
                      "params": {"name": name, "arguments": args}});
    let r = mcp(port, headers, &body.to_string()).await;
    assert_eq!(r.status, 200, "{name}: {}", r.body);
    let reply = r.json();
    assert_eq!(reply["id"], 9, "{}", r.body);
    assert!(reply.get("result").is_none(), "{}", r.body);
    (
        reply["error"]["code"].as_i64().unwrap(),
        reply["error"]["message"].as_str().unwrap().to_owned(),
    )
}

#[tokio::test]
async fn mcp_framing_auth_and_read_tools_match_their_routes() {
    let cp = start_cp(AuthConfig {
        shared_secret: "s3cret".into(),
        protect_read: false,
        protect_inference: false,
    })
    .await;
    let bearer = [("Authorization", "Bearer s3cret")];
    // Control tier for both methods; GET answers 405 only after auth.
    let r = get(cp.port, "/mcp").await;
    assert_eq!(
        (r.status, r.body.as_str()),
        (401, r#"{"error":"unauthorized"}"#)
    );
    let r = call(cp.port, "GET", "/mcp", &bearer, "").await;
    assert_eq!(
        (r.status, r.body.as_str()),
        (
            405,
            r#"{"error":"GET not supported; POST JSON-RPC to /mcp"}"#
        )
    );
    assert_eq!(r.headers["allow"], "POST");
    assert_eq!(r.headers["content-type"], "application/json");
    let ping = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
    assert_eq!(mcp(cp.port, &[], ping).await.status, 401);
    let r = mcp(
        cp.port,
        &[],
        r#"{"jsonrpc":"2.0","id":1,"method":"ping","_auth_token":"s3cret"}"#,
    )
    .await;
    assert_eq!(
        (r.status, r.body.as_str()),
        (200, r#"{"jsonrpc":"2.0","id":1,"result":{}}"#)
    );

    // Framing and error envelopes.
    for (body, status, expected) in [
        (
            "",
            400,
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"empty request body"}}"#,
        ),
        (
            " ",
            400,
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"parse error: invalid JSON"}}"#,
        ),
        (
            "null",
            200,
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"invalid request: not an object"}}"#,
        ),
        // Rules 1-3 of #57 (C76): non-objects and batches are -32600 with
        // a 200, never a 500.
        (
            "[]",
            200,
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"invalid request: batches are not supported"}}"#,
        ),
        (
            r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#,
            200,
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"invalid request: batches are not supported"}}"#,
        ),
        (
            "5",
            200,
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"invalid request: not an object"}}"#,
        ),
        (
            r#""abc""#,
            200,
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"invalid request: not an object"}}"#,
        ),
        (
            r#"{"id":1e400,"method":"ping"}"#,
            200,
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"invalid request: id must be a string, number or null"}}"#,
        ),
        (
            "{",
            400,
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"parse error: invalid JSON"}}"#,
        ),
        (
            "{}",
            400,
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"invalid request: no method and no id"}}"#,
        ),
        (
            r#"{"jsonrpc":"2.0","id":null}"#,
            400,
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"invalid request: no method and no id"}}"#,
        ),
        (
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#,
            202,
            "",
        ),
        (
            r#"{"jsonrpc":"2.0","method":"notifications/no_such_thing"}"#,
            202,
            "",
        ),
        (
            r#"{"jsonrpc":"2.0","id":3,"method":"initialize","params":{"protocolVersion":5}}"#,
            200,
            r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32602,"message":"invalid params: protocolVersion must be a string (got integer)"}}"#,
        ),
        (
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"resolve_profile","arguments":{"profile":5}}}"#,
            200,
            r#"{"jsonrpc":"2.0","id":4,"error":{"code":-32602,"message":"invalid params: resolve_profile: arguments.profile must be a string (got integer)"}}"#,
        ),
        (
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"zzz"}}"#,
            200,
            r#"{"jsonrpc":"2.0","id":5,"error":{"code":-32602,"message":"unknown tool: zzz"}}"#,
        ),
        (
            r#"{"id":1,"method":"nope"}"#,
            200,
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"method not found: nope"}}"#,
        ),
        (
            r#"{"id":1}"#,
            200,
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32600,"message":"invalid request: missing method"}}"#,
        ),
        (
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            202,
            "",
        ),
    ] {
        let r = mcp(cp.port, &bearer, body).await;
        assert_eq!((r.status, r.body.as_str()), (status, expected), "{body}");
        assert_eq!(r.headers["content-type"], "application/json", "{body}");
    }

    // A realistic client exchange.
    let r = mcp(
        cp.port,
        &bearer,
        r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#,
    )
    .await;
    assert_eq!(r.status, 200);
    let init = r.json();
    assert_eq!(init["jsonrpc"], "2.0");
    assert_eq!(init["id"], 0);
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(init["result"]["serverInfo"]["name"], "witchgrid-cp");
    assert_eq!(
        init["result"]["serverInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(
        init["result"]["instructions"],
        witchgrid_cp::mcp::SERVER_INSTRUCTIONS
    );
    assert_eq!(
        init["result"]["capabilities"]["tools"]["listChanged"],
        false
    );
    assert_eq!(
        init["result"]["capabilities"]["resources"]["listChanged"],
        false
    );
    assert_eq!(
        init["result"]["capabilities"]["prompts"]["listChanged"],
        false
    );
    let r = mcp(
        cp.port,
        &bearer,
        r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2099-01-01"}}"#,
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["result"]["protocolVersion"], "2025-06-18");
    let r = mcp(
        cp.port,
        &bearer,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
    )
    .await;
    assert_eq!(
        r.body,
        format!(
            r#"{{"jsonrpc":"2.0","id":1,"result":{{"tools":{}}}}}"#,
            witchgrid_cp::mcp::TOOLS_JSON
        )
    );

    // Read tools answer what their routes answer.
    let agent = Fake::start().await;
    agent.set(
        "GET /services",
        200,
        json!([{"id": "s1", "profile": "chat", "alive": true, "port": 18080}]).to_string(),
    );
    let reg = json!({"node_id": "box", "hostname": "box", "agent_url": agent.url()});
    let r = call(cp.port, "POST", "/register", &bearer, &reg.to_string()).await;
    assert_eq!(r.status, 200);
    for (name, path) in [
        ("list_nodes", "/nodes"),
        ("list_profiles", "/api/profiles"),
        ("list_catalog", "/api/catalog"),
        ("fleet_status", "/api/state"),
        ("get_layout", "/api/layout"),
    ] {
        let (is_error, text) = tool(cp.port, &bearer, name, json!({})).await;
        let route = call(cp.port, "GET", path, &bearer, "").await;
        assert_eq!(is_error, json!(false), "{name}");
        let text: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(text, route.json(), "{name}");
    }
    let (is_error, text) = tool(cp.port, &bearer, "list_services", json!({})).await;
    assert_eq!(is_error, json!(false));
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap()[0]["node_id"],
        "box"
    );
    let (is_error, text) = tool(
        cp.port,
        &bearer,
        "resolve_profile",
        json!({"profile": "chat"}),
    )
    .await;
    assert_eq!(is_error, json!(false));
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap()["base_url"],
        "http://127.0.0.1:18080"
    );
    let (is_error, text) = tool(
        cp.port,
        &bearer,
        "resolve_profile",
        json!({"profile": "nope"}),
    )
    .await;
    assert_eq!(is_error, json!(true));
    assert_eq!(
        text,
        call(cp.port, "GET", "/resolve/nope", &bearer, "")
            .await
            .body
    );
    // Arguments that do not match the inputSchema never reach the tool.
    for (name, args, message) in [
        (
            "resolve_profile",
            json!([1]),
            "invalid params: resolve_profile: arguments must be an object (got array)",
        ),
        (
            "apply_layout",
            json!({}),
            "invalid params: apply_layout: arguments.desired is required",
        ),
        (
            "apply_layout",
            json!("s"),
            "invalid params: apply_layout: arguments must be an object (got string)",
        ),
    ] {
        let (code, text) = tool_refused(cp.port, &bearer, name, args).await;
        assert_eq!((code, text.as_str()), (-32602, message), "{name}");
    }
    let (is_error, text) = tool(cp.port, &bearer, "get_layout_run", json!({"run_id": "abc"})).await;
    assert_eq!(
        (is_error, text.as_str()),
        (json!(true), r#"{"error":"no such run: abc"}"#)
    );
    let (is_error, text) = tool(cp.port, &bearer, "get_layout_run", json!({})).await;
    assert_eq!((is_error, text.as_str()), (json!(false), "[]"));
    // Schema-valid arguments still get the route handler's own errors.
    let (is_error, text) = tool(
        cp.port,
        &bearer,
        "apply_layout",
        json!({"desired": [], "confirm": false}),
    )
    .await;
    assert_eq!(is_error, json!(true));
    assert!(text.contains("send confirm: true"), "{text}");
    // The bearer the CP sends agents is its own, not the client's.
    assert!(
        agent
            .seen("/services")
            .iter()
            .all(|(auth, _)| auth.as_deref() == Some("Bearer s3cret"))
    );
}

#[tokio::test]
async fn mcp_tools_spawn_stop_plan_and_apply_through_the_route_handlers() {
    let cp = start_cp(AuthConfig::default()).await;
    let (fleet, healthy, _sick) = layout_fleet(&cp).await;
    let desired = json!([{"profile": "chat", "node_id": "a", "gpus": [1]}]);
    let (is_error, text) = tool(cp.port, &[], "plan_layout", json!({"desired": desired})).await;
    assert_eq!(is_error, json!(false), "{text}");
    let plan: Value = serde_json::from_str(&text).unwrap();
    let route = post(cp.port, "/api/layout/plan", &json!({"desired": desired})).await;
    assert_eq!(plan, route.json());
    assert!(fleet.state.lock().unwrap().spawns.is_empty());

    // No wait_s: the tool waits up to 120 s, and this run is quick.
    let (is_error, text) = tool(
        cp.port,
        &[],
        "apply_layout",
        json!({"desired": desired, "confirm": true, "health_timeout_s": 10}),
    )
    .await;
    assert_eq!(is_error, json!(false), "{text}");
    let run: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(run["status"], "done", "{text}");
    let stored: String = cp
        .app
        .db()
        .query_row("select request_json from layout_runs", [], |r| r.get(0))
        .unwrap();
    assert!(
        stored.ends_with(r#""health_timeout_s":10,"wait_s":120}"#),
        "{stored}"
    );
    let id = run["run_id"].as_str().unwrap().to_owned();
    let (is_error, text) = tool(cp.port, &[], "get_layout_run", json!({"run_id": id})).await;
    assert_eq!(is_error, json!(false));
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap()["status"],
        "done"
    );
    {
        let s = fleet.state.lock().unwrap();
        assert_eq!(s.spawns.len(), 1);
        assert_eq!(s.spawns[0]["port"], json!(healthy.port));
    }

    // spawn_service / stop_service go through POST /services and
    // POST /services/stop.
    let (is_error, text) = tool(
        cp.port,
        &[],
        "spawn_service",
        json!({"profile": "sick", "node_id": "a", "gpus": [0], "model": "/m.gguf", "port": 19999}),
    )
    .await;
    assert_eq!(is_error, json!(false), "{text}");
    let spawned: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(spawned["node_id"], "a");
    let svc = spawned["id"].as_str().unwrap().to_owned();
    let (code, text) = tool_refused(cp.port, &[], "spawn_service", json!({})).await;
    assert_eq!(
        (code, text.as_str()),
        (
            -32602,
            "invalid params: spawn_service: arguments.profile is required"
        )
    );
    // A schema-valid profile still gets the route's own refusal.
    let (is_error, text) = tool(cp.port, &[], "spawn_service", json!({"profile": "nope"})).await;
    assert_eq!(
        (is_error, text.as_str()),
        (
            json!(true),
            r#"{"error":"unknown profile: nope (PUT /api/profiles/nope to create)"}"#
        )
    );
    let (is_error, text) = tool(
        cp.port,
        &[],
        "stop_service",
        json!({"id": svc, "node_id": "a"}),
    )
    .await;
    assert_eq!(is_error, json!(false), "{text}");
    let (code, text) = tool_refused(cp.port, &[], "stop_service", json!({"id": "x"})).await;
    assert_eq!(
        (code, text.as_str()),
        (
            -32602,
            "invalid params: stop_service: arguments.node_id is required"
        )
    );
    // Schema-valid: the route's own answer.
    let (is_error, text) = tool(
        cp.port,
        &[],
        "stop_service",
        json!({"id": "x", "node_id": "ghost"}),
    )
    .await;
    assert_eq!(
        (is_error, text.as_str()),
        (json!(true), r#"{"error":"no agent for node_id: ghost"}"#)
    );
    let s = fleet.state.lock().unwrap();
    assert_eq!(s.spawns.len(), 2);
    assert_eq!(s.spawns[1]["port"], json!(19999));
    assert_eq!(s.stops, vec![svc]);
}

#[tokio::test]
async fn mcp_control_tools_resources_and_prompts_work_end_to_end() {
    let cp = start_cp(AuthConfig::default()).await;
    let agent = Fake::start().await;
    agent.set(
        "GET /services",
        200,
        json!([{"id": "s1", "profile": "chat-demo", "alive": true, "port": 18080}]).to_string(),
    );
    agent.set("GET /services/log/s1", 200, "line1\nline2\nline3\nline4\n");
    agent.set(
        "PUT /settings",
        200,
        json!({"auto_restart": false}).to_string(),
    );
    agent.set(
        "POST /unmanaged/kill",
        200,
        json!({"killed": 9999}).to_string(),
    );
    agent.set(
        "GET /scan-dirs",
        200,
        json!({"extra": ["/models"]}).to_string(),
    );
    agent.set("GET /models/transfers", 200, "[]");
    agent.set(
        "GET /capabilities",
        200,
        json!({"engines": ["llama-server"]}).to_string(),
    );

    let reg = json!({
        "node_id": "worker1",
        "hostname": "worker1",
        "agent_url": agent.url(),
        "hardware": {"ram_total_mb": 32768, "ram_free_mb": 24000, "cpu_cores": 8, "gpus": []}
    });
    assert_eq!(post(cp.port, "/register", &reg).await.status, 200);

    // Node state + auto-restart + logs (with tail_lines) + scan dirs + unmanaged kill.
    let (err, text) = tool(
        cp.port,
        &[],
        "set_node_state",
        json!({"node_id": "worker1", "state": "draining"}),
    )
    .await;
    assert_eq!(err, json!(false), "{text}");
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap()["state"],
        "draining"
    );

    let (err, text) = tool(
        cp.port,
        &[],
        "set_node_auto_restart",
        json!({"node_id": "worker1", "auto_restart": false}),
    )
    .await;
    assert_eq!(err, json!(false), "{text}");
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap()["auto_restart"],
        false
    );

    let (err, text) = tool(
        cp.port,
        &[],
        "get_service_logs",
        json!({"node_id": "worker1", "id": "s1", "tail_lines": 2}),
    )
    .await;
    assert_eq!(err, json!(false), "{text}");
    assert_eq!(text, "line3\nline4\n");

    let (err, text) = tool(
        cp.port,
        &[],
        "manage_scan_dirs",
        json!({"node_id": "worker1"}),
    )
    .await;
    assert_eq!(err, json!(false), "{text}");
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap()["extra"],
        json!(["/models"])
    );

    let (err, text) = tool(
        cp.port,
        &[],
        "kill_unmanaged",
        json!({"node_id": "worker1", "pid": 9999}),
    )
    .await;
    assert_eq!(err, json!(false), "{text}");
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap()["killed"],
        9999
    );

    // Profile + alias lifecycle + preview + check_ready.
    let (err, text) = tool(
        cp.port,
        &[],
        "create_profile",
        json!({
            "name": "mcp-test-prof",
            "profile": {
                "intent": {"role": "chat", "context": 4096},
                "model_alias": "mcp-test-model",
                "device": "cpu"
            }
        }),
    )
    .await;
    assert_eq!(err, json!(false), "{text}");

    let (err, text) = tool(
        cp.port,
        &[],
        "get_profile",
        json!({"name": "mcp-test-prof"}),
    )
    .await;
    assert_eq!(err, json!(false), "{text}");
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap()["device"],
        "cpu"
    );

    let (err, text) = tool(
        cp.port,
        &[],
        "update_profile",
        json!({
            "name": "mcp-test-prof",
            "profile": {
                "intent": {"role": "chat", "context": 8192},
                "model_alias": "mcp-test-model",
                "device": "cpu"
            }
        }),
    )
    .await;
    assert_eq!(err, json!(false), "{text}");

    let (err, text) = tool(
        cp.port,
        &[],
        "upsert_alias",
        json!({"alias_name": "mcp-live", "target_profile": "mcp-test-prof"}),
    )
    .await;
    assert_eq!(err, json!(false), "{text}");

    let (err, text) = tool(cp.port, &[], "list_aliases", json!({})).await;
    assert_eq!(err, json!(false), "{text}");
    assert!(text.contains("mcp-live"), "{text}");

    let (err, text) = tool(cp.port, &[], "check_ready", json!({"profile": "mcp-live"})).await;
    assert_eq!(err, json!(false), "{text}");
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap()["phase"],
        "no-service"
    );

    let (err, text) = tool(
        cp.port,
        &[],
        "preview_placement",
        json!({"profile_name": "mcp-live"}),
    )
    .await;
    assert_eq!(err, json!(false), "{text}");
    assert!(
        serde_json::from_str::<Value>(&text)
            .unwrap()
            .get("ok")
            .is_some()
    );

    let (err, text) = tool(cp.port, &[], "delete_alias", json!({"alias": "mcp-live"})).await;
    assert_eq!(err, json!(false), "{text}");

    let (err, text) = tool(
        cp.port,
        &[],
        "delete_profile",
        json!({"name": "mcp-test-prof"}),
    )
    .await;
    assert_eq!(err, json!(false), "{text}");

    // Config + settings + capabilities + transfers + bench listing.
    let (err, text) = tool(cp.port, &[], "get_config", json!({})).await;
    assert_eq!(err, json!(false), "{text}");
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap()["version"],
        env!("CARGO_PKG_VERSION")
    );

    let (err, text) = tool(
        cp.port,
        &[],
        "update_settings",
        json!({"settings": {"db_backup_keep": "12"}}),
    )
    .await;
    assert_eq!(err, json!(false), "{text}");
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap()["updated"],
        json!(["db_backup_keep"])
    );

    for ro_tool in ["list_capabilities", "list_transfers", "get_bench"] {
        let (err, text) = tool(cp.port, &[], ro_tool, json!({})).await;
        assert_eq!(err, json!(false), "{ro_tool}: {text}");
    }

    // MCP resources/list + resources/read.
    let r = mcp(
        cp.port,
        &[],
        r#"{"jsonrpc":"2.0","id":10,"method":"resources/list"}"#,
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(
        r.json()["result"]["resources"].as_array().unwrap().len(),
        witchgrid_cp::mcp::RESOURCES.len()
    );
    for uri in [
        "witchgrid://status",
        "witchgrid://nodes",
        "witchgrid://config",
    ] {
        let body =
            json!({"jsonrpc": "2.0", "id": 11, "method": "resources/read", "params": {"uri": uri}})
                .to_string();
        let r = mcp(cp.port, &[], &body).await;
        assert_eq!(r.status, 200, "{uri}");
        let contents = &r.json()["result"]["contents"][0];
        assert_eq!(contents["uri"], uri);
        assert_eq!(contents["mimeType"], "application/json");
        assert!(serde_json::from_str::<Value>(contents["text"].as_str().unwrap()).is_ok());
    }

    // MCP prompts/list + prompts/get.
    let r = mcp(
        cp.port,
        &[],
        r#"{"jsonrpc":"2.0","id":12,"method":"prompts/list"}"#,
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(
        r.json()["result"]["prompts"].as_array().unwrap().len(),
        witchgrid_cp::mcp::PROMPTS.len()
    );
    let r = mcp(
        cp.port,
        &[],
        r#"{"jsonrpc":"2.0","id":13,"method":"prompts/get","params":{"name":"rebalance-layout","arguments":{"goal":"move chat to worker1"}}}"#,
    )
    .await;
    assert_eq!(r.status, 200);
    assert!(
        r.json()["result"]["messages"][0]["content"]["text"]
            .as_str()
            .unwrap()
            .contains("move chat to worker1")
    );
}

// ── Dashboard (stage 2) ──────────────────────────────────────────────

#[tokio::test]
async fn dashboard_pages_and_assets_are_public_and_byte_identical() {
    let cp = start_cp(AuthConfig {
        shared_secret: "s3cret".into(),
        protect_read: true,
        protect_inference: false,
    })
    .await;
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
    for (path, file, content_type) in [
        ("/", "dashboard/index.html", "text/html; charset=utf-8"),
        (
            "/catalog",
            "dashboard/catalog.html",
            "text/html; charset=utf-8",
        ),
        (
            "/transfers",
            "dashboard/transfers.html",
            "text/html; charset=utf-8",
        ),
        (
            "/profiles",
            "dashboard/profiles.html",
            "text/html; charset=utf-8",
        ),
        ("/bench", "dashboard/bench.html", "text/html; charset=utf-8"),
        (
            "/utilities",
            "dashboard/bench.html",
            "text/html; charset=utf-8",
        ),
        (
            "/deploy",
            "dashboard/deploy.html",
            "text/html; charset=utf-8",
        ),
        (
            "/settings",
            "dashboard/settings.html",
            "text/html; charset=utf-8",
        ),
        (
            "/assets/styles.css",
            "dashboard/styles.css",
            "text/css; charset=utf-8",
        ),
        (
            "/assets/dashboard.js",
            "dashboard/dashboard.js",
            "application/javascript; charset=utf-8",
        ),
        ("/assets/logo.svg", "assets/logo.svg", "image/svg+xml"),
    ] {
        // Public even with protected reads, and no bearer injected.
        let r = get(cp.port, path).await;
        assert_eq!(r.status, 200, "{path}");
        assert_eq!(r.headers["content-type"], content_type, "{path}");
        assert_eq!(r.headers["cache-control"], "public, max-age=60", "{path}");
        let expected = std::fs::read_to_string(repo.join(file)).unwrap();
        assert!(r.body == expected, "{path} differs from {file}");
        assert!(!r.body.contains("s3cret"), "{path}");
    }
    for (method, path, status) in [
        ("POST", "/", 404),
        ("GET", "/index.html", 404),
        ("GET", "/assets/nope.css", 404),
        ("GET", "/catalog/", 404),
    ] {
        assert_eq!(
            call(cp.port, method, path, &[], "").await.status,
            status,
            "{method} {path}"
        );
    }
    // Fragments are on the read tier.
    let bearer = [("Authorization", "Bearer s3cret")];
    for path in [
        "/ui/nodes",
        "/ui/services",
        "/ui/layout",
        "/ui/profiles",
        "/ui/capabilities",
        "/ui/catalog",
        "/ui/bench",
        "/ui/transfers",
        "/ui/missing",
        "/ui/stats",
    ] {
        let r = get(cp.port, path).await;
        assert_eq!(
            (r.status, r.body.as_str()),
            (401, r#"{"error":"unauthorized"}"#),
            "{path}"
        );
        let r = call(cp.port, "GET", path, &bearer, "").await;
        assert_eq!(r.status, 200, "{path}: {}", r.body);
        assert_eq!(r.headers["content-type"], "text/html; charset=utf-8");
    }
    // C91's /ui/targets (JSON, for the pickers) is on the read tier too.
    let r = get(cp.port, "/ui/targets").await;
    assert_eq!(
        (r.status, r.body.as_str()),
        (401, r#"{"error":"unauthorized"}"#)
    );
    let r = call(cp.port, "GET", "/ui/targets", &bearer, "").await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json(), json!({"spawn": [], "pull": []}));
    let r = call(cp.port, "GET", "/ui/nodes", &bearer, "").await;
    assert_eq!(r.body, "<p class=\"empty\">No nodes registered.</p>");
}

#[tokio::test]
async fn ui_fragments_render_a_fleet_with_stale_and_unreachable_nodes() {
    let cp = start_cp(AuthConfig::default()).await;
    let agent = Fake::start().await;
    let hardware = json!({
        "gpus": [{"index": 0, "name": "RTX <A>", "total_mb": 24576, "free_mb": 4096, "temp_c": 70}],
        "cpu_cores": "<b>8</b>",
        "disks": [{"path": "/models", "role": "canonical", "total_mb": 1000, "free_mb": 10}],
    });
    for free in [4096, 3000] {
        let mut body = json!({
            "node_id": "gpu", "hostname": "gpu-host", "agent_url": agent.url(),
            "agent_version": "0.9.7", "auto_restart": true, "hardware": hardware,
            "models": [{"alias": "mahou", "path": "/m/mahou.gguf", "size_mb": 7340,
                        "source_url": "javascript:alert(1)"}],
        });
        body["hardware"]["gpus"][0]["free_mb"] = json!(free);
        assert_eq!(post(cp.port, "/register", &body).await.status, 200);
    }
    agent.set(
        "/services",
        200,
        json!([{"id": "x');alert(1);//", "profile": "chat-mahou", "alive": true,
                "port": "1);alert(2);//", "pid": 9, "model_path": "/m/mahou.gguf"}])
        .to_string(),
    );
    let dead = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_url = format!("http://127.0.0.1:{}", dead.local_addr().unwrap().port());
    drop(dead);
    assert_eq!(register(&cp, "dead", &dead_url).await.status, 200);
    assert_eq!(register(&cp, "old", &agent.url()).await.status, 200);
    exec(
        &cp,
        "update nodes set last_seen_at = datetime('now', '-200 seconds') where node_id = 'old';
         update nodes set registered_at = '2000-01-01 00:00:59' where node_id = 'gpu';
         update nodes set registered_at = '2000-01-01 00:00:58' where node_id = 'dead';
         update nodes set registered_at = '2000-01-01 00:00:57' where node_id = 'old';",
    );

    let nodes = get(cp.port, "/ui/nodes").await;
    assert_eq!(nodes.status, 200, "{}", nodes.body);
    let body = &nodes.body;
    assert!(body.starts_with("<div class=\"node-cards\">"), "{body}");
    assert!(body.contains("RTX &lt;A&gt;"));
    // Safety deviations: text in a numeric slot and in onclick JavaScript.
    assert!(body.contains("&lt;b&gt;8&lt;/b&gt; cores"));
    assert!(!body.contains("<b>8</b>"));
    assert!(body.contains("'x\\&#39;);alert(1);//'"));
    assert!(body.contains("'1);alert(2);//'"));
    assert!(body.contains("⟳ auto"));
    // The stale node is still drawn, marked stale.
    assert!(body.contains("data-detail-key=\"node-old\""));
    assert!(body.contains("<span class=\"node-card-age stale\">"));
    // Two heartbeats give the GPU a sparkline.
    assert!(body.contains("<svg"), "{body}");

    let services = get(cp.port, "/ui/services").await;
    assert_eq!(services.status, 200);
    assert!(services.body.starts_with(
        "<p class=\"warn\">No answer from dead; their services aren't listed. Retrying on the next refresh.</p>"
    ));
    assert!(services.body.contains("chat-mahou"));

    let catalog = get(cp.port, "/ui/catalog").await;
    assert_eq!(catalog.status, 200);
    assert!(catalog.body.contains("<code>mahou</code>"));
    assert!(!catalog.body.contains("javascript:"));

    let stats = get(cp.port, "/ui/stats").await;
    assert_eq!(stats.status, 200);
    assert!(
        stats
            .body
            .contains("<p class=\"stat-value\">2<span class=\"unit\">/ 3</span></p>"),
        "{}",
        stats.body
    );
    // Only fresh agents are asked for their listings.
    assert!(agent.seen("/services").len() >= 2);

    exec(
        &cp,
        "insert into bench_runs (id, node_id, profile_name, prompt, n_predict, repetitions, status, \
         error, started_at) values ('b', 'gpu', 'p<x>', 'x', 8, 2, 'error', 'boom <y>', '2026-12-20 00:00:00')",
    );
    let bench = get(cp.port, "/ui/bench").await;
    assert_eq!(bench.status, 200);
    assert!(bench.body.contains("p&lt;x&gt;") && bench.body.contains("boom &lt;y&gt;"));

    // A GPU without a name was a release 500 for the whole fleet; here it
    // is drawn without a name and the other cards are unchanged (C56).
    let r = post(
        cp.port,
        "/register",
        &json!({"node_id": "noname", "hostname": "h",
                "hardware": {"gpus": [{"index": 0, "total_mb": 1, "free_mb": 1}]}}),
    )
    .await;
    assert_eq!(r.status, 200);
    let r = get(cp.port, "/ui/nodes").await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.body.contains("data-detail-key=\"node-noname\""));
    assert!(r.body.contains("GPU 0 <span class=\"meta\"></span>"));
    assert!(r.body.contains("RTX &lt;A&gt;"));
    assert!(r.body.contains("'1);alert(2);//'"));
}

const DASH: &str = "<span class=\"empty\">—</span>";

#[tokio::test]
async fn ui_profiles_render_intent_only_profiles() {
    // C55: v0.9.7 answers 500 as soon as one profile lacks the legacy
    // top-level `context`.
    let cp = start_cp(AuthConfig::default()).await;
    for (name, profile) in [
        ("no-ctx", json!({"binary": "llama-server", "intent": {}})),
        ("sd", json!({"binary": "sd-server", "default_port": 7861})),
        (
            "pinned",
            json!({"binary": "llama-server", "intent": {"context": 1024, "kv_cache_k": "q8_0"},
                   "pin": {"node_id": "edge", "gpus": [0], "port": 18300}}),
        ),
    ] {
        let r = post(
            cp.port,
            "/api/profiles",
            &json!({"name": name, "profile": profile}),
        )
        .await;
        assert_eq!(r.status, 201, "{name}: {}", r.body);
    }
    let r = get(cp.port, "/ui/profiles").await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.headers["content-type"], "text/html; charset=utf-8");
    let row = |name: &str| {
        let start = r.body.find(&format!("<strong>{name}</strong>")).unwrap();
        let end = start + r.body[start..].find("</tr>").unwrap();
        r.body[start..end].to_owned()
    };
    assert!(row("no-ctx").contains(&format!("<td>{DASH}</td><td>{DASH}</td><td>{DASH}</td>")));
    assert!(row("sd").contains(&format!(
        "<td>{DASH}</td><td>{DASH}</td><td><code>7861</code></td>"
    )));
    assert!(row("pinned").contains(&format!(
        "<td><code>1024</code></td><td><code>q8_0</code></td><td>{DASH}</td>"
    )));
    // The seeded profiles keep their legacy cells.
    assert!(
        row("chat-mahou").contains(
            "<td><code>131072</code></td><td><code>q4_0</code></td><td><code>18080</code></td>"
        ),
        "{}",
        row("chat-mahou")
    );
}

#[tokio::test]
async fn ui_nodes_survive_malformed_hardware_and_listings() {
    // C56 + C58: v0.9.7 answers 500 for the whole fleet on a GPU without
    // `name`, a disk without `role` or a listed service without `port`,
    // and drops a node's services when one entry has a null `profile`.
    let cp = start_cp(AuthConfig::default()).await;
    let agent = Fake::start().await;
    let r = post(
        cp.port,
        "/register",
        &json!({"node_id": "good", "hostname": "good-host", "agent_url": agent.url(),
                "hardware": {"gpus": [{"index": 0, "name": "RTX", "total_mb": 100, "free_mb": 50}],
                             "disks": [{"path": "/m", "total_mb": 10, "free_mb": 9}]}}),
    )
    .await;
    assert_eq!(r.status, 200);
    let r = post(
        cp.port,
        "/register",
        &json!({"node_id": "odd", "hostname": "odd-host",
                "hardware": {"gpus": [{"index": 0, "total_mb": 10, "free_mb": 5}],
                             "disks": [{"path": "/d", "total_mb": 10, "free_mb": 1}]}}),
    )
    .await;
    assert_eq!(r.status, 200);
    agent.set(
        "/services",
        200,
        json!([{"id": "noport", "profile": "chat-mahou", "alive": true, "model_path": "/m/a.gguf"},
               {"id": "nullprof", "profile": null, "alive": true, "port": 5},
               {"id": "fine", "profile": "chat-mahou", "alive": true, "port": 6,
                "model_path": "/m/b.gguf"}])
        .to_string(),
    );
    let r = get(cp.port, "/ui/nodes").await;
    assert_eq!(r.status, 200, "{}", r.body);
    let body = &r.body;
    assert!(body.contains("GPU 0 <span class=\"meta\">RTX</span>"));
    assert!(body.contains("GPU 0 <span class=\"meta\"></span>"));
    assert!(body.contains(
        "disk  <span class=\"badge badge-scan\">scan</span> <code class=\"meta\">/d</code>"
    ));
    assert!(
        body.contains("<code class=\"proc-port\">—</code><code class=\"proc-model\">a.gguf</code>")
    );
    assert!(body.contains(&format!("<strong class=\"proc-name\">{DASH}</strong>")));
    assert!(body.contains("<code class=\"proc-port\">:5</code>"));
    assert!(
        body.contains(
            "<code class=\"proc-port\">:6</code><code class=\"proc-model\">b.gguf</code>"
        )
    );
    assert_eq!(body.matches("class=\"proc-item\"").count(), 3, "{body}");
    // A report that still cannot be drawn gets a minimal card; the rest
    // of the fleet is drawn as before.
    exec(
        &cp,
        r#"update nodes set hardware_json = '{"gpus":[{"index":0,"name":"X","total_mb":10}]}'
             where node_id = 'odd'"#,
    );
    let r = get(cp.port, "/ui/nodes").await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.body.contains("data-detail-key=\"node-odd\""));
    assert!(r.body.contains("unreadable report"));
    assert!(r.body.contains("GPU 0 <span class=\"meta\">RTX</span>"));
}

#[tokio::test]
async fn ui_services_survive_entries_without_port_or_model_and_non_list_listings() {
    // C57: v0.9.7 answers 500 for an entry without `port` or `model_path`
    // and, through the stale cache, for a listing that is not a list.
    let cp = start_cp(AuthConfig::default()).await;
    let agent = Fake::start().await;
    assert_eq!(register(&cp, "edge", &agent.url()).await.status, 200);
    agent.set(
        "/services",
        200,
        json!([{"id": "s", "profile": "never-defined", "alive": true, "port": 3},
               {"id": "s2", "profile": "chat-mahou", "alive": true}])
        .to_string(),
    );
    let r = get(cp.port, "/ui/services").await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.body.contains(&format!(
        "<td><code>3</code></td><td class=\"alive-yes\">● live</td><td>{DASH}</td><td class=\"id\">s…</td>"
    )));
    assert!(r.body.contains(&format!(
        "<td><strong>chat-mahou</strong></td><td>edge</td><td><span class=\"meta\">—</span></td><td>{DASH}</td>"
    )));
    agent.set(
        "/services",
        200,
        json!([{"id": "n", "alive": true}]).to_string(),
    );
    let r = get(cp.port, "/ui/services").await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(
        r.body
            .contains(&format!("<td><strong>{DASH}</strong></td><td>edge</td>"))
    );
    for listing in [
        json!({"k": {"id": "o", "profile": "chat-mahou"}}),
        json!("x"),
        json!(5),
    ] {
        agent.set("/services", 200, listing.to_string());
        let r = get(cp.port, "/ui/services").await;
        assert_eq!(r.status, 200, "{listing}: {}", r.body);
        // Shown like an unreachable agent, with its last good listing.
        assert!(
            r.body.starts_with(
                "<p class=\"warn\">No answer from edge; their services aren't listed."
            ),
            "{listing}: {}",
            r.body
        );
        assert!(
            r.body
                .contains(&format!("<td><strong>{DASH}</strong></td><td>edge</td>"))
        );
    }
}

#[tokio::test]
async fn ui_transfers_survive_entries_without_status_or_sizes() {
    // C59: v0.9.7 answers 500 for a transfer without `status` and sizes.
    let cp = start_cp(AuthConfig::default()).await;
    let agent = Fake::start().await;
    assert_eq!(register(&cp, "edge", &agent.url()).await.status, 200);
    agent.set(
        "/models/transfers",
        200,
        json!([{"id": "t"}, {},
               {"id": "ok", "alias": "m", "status": "downloading", "bytes_downloaded": 1048576,
                "bytes_total": 2097152, "source_kind": "peer", "source_url": "http://x",
                "started_at": "2026-12-20 10:00:00"}])
        .to_string(),
    );
    let r = get(cp.port, "/ui/transfers").await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.body.matches("<tr><td>").count(), 3, "{}", r.body);
    assert!(r.body.contains(&format!(
        "<tr><td><code></code></td><td><strong>edge</strong></td><td>?</td><td>{DASH}</td><td>{DASH}</td>"
    )));
    assert!(
        r.body
            .contains("1 MB / 2 MB <span class=\"meta\">(50%)</span>"),
        "{}",
        r.body
    );
}

#[tokio::test]
async fn ui_fragments_escape_numeric_slots_and_render_layout_missing_transfers_capabilities() {
    let cp = start_cp(AuthConfig::default()).await;
    let agent = Fake::start().await;
    let body = json!({
        "node_id": "h", "hostname": "h-host", "agent_url": agent.url(), "agent_version": "0.9.7",
        "hardware": {"gpus": [{"index": "<i>g0</i>", "name": "G", "total_mb": 24000, "free_mb": 12000}]},
        "unmanaged_processes": [{"pid": "1);alert(3);//", "process_name": "python", "vram_mb": 100,
                                 "gpu_index": 0, "ports": [], "cmdline": "python x.py",
                                 "owner_uid": 7, "owner_name": "nb"}],
        "service_vram": [{"id": "v", "profile": "chat-mahou", "port": 18080,
                          "vram_mb": {"<i>g0</i>": 5000}, "state": "running"}],
        "gpu_usage": [{"index": "<i>g0</i>", "used_mb": 12000}],
        "models": [{"alias": "q'x.v1", "path": "/m/q.gguf", "size_mb": 100}],
    });
    assert_eq!(post(cp.port, "/register", &body).await.status, 200);
    // A second live node without the model, so the catalog row offers a
    // pull (C91: only live nodes are offered as targets).
    let h2 = Fake::start().await;
    h2.set("/services", 200, "[]");
    assert_eq!(
        post(
            cp.port,
            "/register",
            &json!({"node_id": "h2", "hostname": "h2", "agent_url": h2.url()})
        )
        .await
        .status,
        200
    );
    agent.set(
        "/services",
        200,
        json!([{"id": "s", "profile": "chat-mahou", "alive": true, "port": 18080,
                "pid": "<b>77</b>", "device": "gpu", "gpus": ["<i>1</i>"], "model_path": "/m/x.gguf"}])
        .to_string(),
    );
    agent.set(
        "/capabilities",
        200,
        json!({"llama-server": {"--ctx-size": {"short": "-c", "longs": ["--ctx-size"],
                                "value": "N", "description": "ctx <size>"}}})
        .to_string(),
    );
    agent.set(
        "/models/transfers",
        200,
        json!([{"id": "t1", "alias": "a<b>", "status": "error", "error": "disk <full>",
                "bytes_downloaded": 0, "bytes_total": 0, "source_kind": "peer",
                "source_url": "http://x/<y>", "started_at": "2026-12-20 10:00:00"}])
        .to_string(),
    );
    let profile = json!({"name": "odd", "profile": {
        "binary": "llama-server", "model_alias": "m'x.v2", "context": "<img src=x>",
        "kv_type": "f16", "default_port": "<b>1</b>",
        "hf_source": {"repo": "org/<r>", "file": "f.gguf"}}});
    assert_eq!(post(cp.port, "/api/profiles", &profile).await.status, 201);

    let nodes = get(cp.port, "/ui/nodes").await;
    assert_eq!(nodes.status, 200, "{}", nodes.body);
    assert!(nodes.body.contains("GPU &lt;i&gt;g0&lt;/i&gt; "));
    assert!(nodes.body.contains("GPU &lt;i&gt;1&lt;/i&gt;"));
    assert!(nodes.body.contains("<code>&lt;b&gt;77&lt;/b&gt;</code>"));
    assert!(nodes.body.contains("killUnmanaged('h','1);alert(3);//')"));

    let layout = get(cp.port, "/ui/layout").await;
    assert_eq!(layout.status, 200, "{}", layout.body);
    assert!(
        layout
            .body
            .contains("aria-label=\"GPU &lt;i&gt;g0&lt;/i&gt; 12000 of 24000 MB used\"")
    );
    assert!(
        layout
            .body
            .contains("title=\"chat-mahou :18080 — 5000 MB\"")
    );
    assert!(
        !layout.body.contains("h2"),
        "a node without GPUs is skipped"
    );

    let profiles = get(cp.port, "/ui/profiles").await;
    assert!(profiles.body.contains("<code>&lt;img src=x&gt;</code>"));
    assert!(profiles.body.contains("<code>&lt;b&gt;1&lt;/b&gt;</code>"));

    let catalog = get(cp.port, "/ui/catalog").await;
    assert!(catalog.body.contains("<select id=\"tgt-q&#39;x-v1\">"));
    assert!(catalog.body.contains("{alias:'q\\&#39;x.v1',"));

    let missing = get(cp.port, "/ui/missing").await;
    assert_eq!(missing.status, 200, "{}", missing.body);
    assert!(missing.body.contains("<code>org/&lt;r&gt;</code>"));
    assert!(missing.body.contains("{alias:'m\\&#39;x.v2',"));

    let transfers = get(cp.port, "/ui/transfers").await;
    assert_eq!(transfers.status, 200, "{}", transfers.body);
    assert!(transfers.body.contains("a&lt;b&gt;") && transfers.body.contains("disk &lt;full&gt;"));

    let caps = get(cp.port, "/ui/capabilities").await;
    assert_eq!(caps.status, 200, "{}", caps.body);
    assert!(caps.body.contains("ctx &lt;size&gt;"));

    for r in [
        &nodes, &layout, &profiles, &catalog, &missing, &transfers, &caps,
    ] {
        for bad in ["<i>", "<b>", "<img", ",1);alert"] {
            assert!(!r.body.contains(bad), "{bad} in {}", r.body);
        }
    }
}

/// The `/ui/stats` tile values `(GPUs, VRAM free + percent)`.
fn stats_gpus_and_vram(body: &str) -> (String, String) {
    let gpus = body
        .split("<p class=\"stat-label\">GPUs</p><p class=\"stat-value\">")
        .nth(1)
        .and_then(|rest| rest.split("</p>").next())
        .unwrap_or_default()
        .to_owned();
    let vram = body
        .split("<p class=\"stat-label\">VRAM free</p><p class=\"stat-value\">")
        .nth(1)
        .and_then(|rest| rest.split("</p>").next())
        .unwrap_or_default()
        .to_owned();
    (gpus, vram)
}

#[tokio::test]
async fn ui_stats_survive_gpus_without_usable_vram_numbers() {
    // C62: v0.9.7 answers 500 when one stored GPU entry lacks `free_mb` or
    // `total_mb` (or has them null or non-numeric), or `gpus` cannot be
    // iterated. Rust counts the GPU and leaves it out of the VRAM sums.
    let cp = start_cp(AuthConfig::default()).await;
    for (node, hardware) in [
        (
            "good",
            json!({"gpus": [{"index": 0, "name": "RTX", "total_mb": 3000, "free_mb": 1000}]}),
        ),
        ("odd", json!({})),
    ] {
        let r = post(
            cp.port,
            "/register",
            &json!({"node_id": node, "hostname": node, "hardware": hardware}),
        )
        .await;
        assert_eq!(r.status, 200);
    }
    let r = get(cp.port, "/ui/stats").await;
    assert_eq!(r.status, 200, "{}", r.body);
    let well_formed = stats_gpus_and_vram(&r.body);
    assert_eq!(
        well_formed,
        ("1".into(), "1000 MB<span class=\"unit\">33%</span>".into())
    );
    for (hardware, gpus) in [
        (r#"{"gpus":[{"index":0,"total_mb":10}]}"#, "2"),
        (r#"{"gpus":[{"index":0,"free_mb":10}]}"#, "2"),
        (r#"{"gpus":[{"index":0}]}"#, "2"),
        (
            r#"{"gpus":[{"index":0,"free_mb":null,"total_mb":null}]}"#,
            "2",
        ),
        (
            r#"{"gpus":[{"index":0,"free_mb":"5","total_mb":"10"}]}"#,
            "2",
        ),
        (
            r#"{"gpus":[{"index":0,"free_mb":true,"total_mb":[10]}]}"#,
            "2",
        ),
        (
            r#"{"gpus":[{"index":0,"total_mb":10},{"index":1,"free_mb":{},"total_mb":5},null,7,"x"]}"#,
            "3",
        ),
        (r#"{"gpus":7}"#, "1"),
        (r#"{"gpus":null}"#, "1"),
        (r#"[1,2]"#, "1"),
    ] {
        exec(
            &cp,
            &format!(
                "update nodes set hardware_json = '{}' where node_id = 'odd'",
                hardware.replace('\'', "''")
            ),
        );
        let r = get(cp.port, "/ui/stats").await;
        assert_eq!(r.status, 200, "{hardware}: {}", r.body);
        assert_eq!(
            r.headers.get("content-type").map(String::as_str),
            Some("text/html; charset=utf-8")
        );
        let (shown_gpus, vram) = stats_gpus_and_vram(&r.body);
        assert_eq!(shown_gpus, gpus, "{hardware}: {}", r.body);
        // The other node's VRAM is still summed; the unusable GPU adds none.
        assert_eq!(vram, well_formed.1, "{hardware}: {}", r.body);
        assert!(
            r.body
                .contains("<p class=\"stat-value\">0<span class=\"unit\">/ 2</span></p>"),
            "{hardware}: {}",
            r.body
        );
    }
    // A usable GPU next to an unusable one on the same node is summed.
    exec(
        &cp,
        r#"update nodes set hardware_json =
             '{"gpus":[{"index":0,"free_mb":1000,"total_mb":1000},{"index":1,"total_mb":5000}]}'
             where node_id = 'odd'"#,
    );
    let r = get(cp.port, "/ui/stats").await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        stats_gpus_and_vram(&r.body),
        ("3".into(), "1.9 GB<span class=\"unit\">50%</span>".into())
    );
}

#[tokio::test]
async fn metrics_omit_non_numeric_samples() {
    // C63: v0.9.7 prints whatever the agent reported (`"8"`, `true`,
    // `null`-adjacent garbage, arrays) as the sample value, which is not
    // valid Prometheus text. Rust omits each such sample on its own.
    let cp = start_cp(AuthConfig::default()).await;
    for node in ["good", "junk"] {
        let r = post(
            cp.port,
            "/register",
            &json!({"node_id": node, "hostname": node}),
        )
        .await;
        assert_eq!(r.status, 200);
    }
    exec(
        &cp,
        r#"update nodes set registered_at = '2000-01-01 00:00:02',
             hardware_json = '{"ram_free_mb":5,"ram_total_mb":8,"cpu_cores":4,"cpu_temp_c":41.5,
               "gpus":[{"index":0,"free_mb":1,"total_mb":3,"power_draw_w":20,"temp_c":40}]}'
             where node_id = 'good';
           update nodes set registered_at = '2000-01-01 00:00:01',
             hardware_json = '{"ram_free_mb":"5","ram_total_mb":true,"cpu_cores":"8","cpu_temp_c":[1],
               "gpus":[{"index":0,"free_mb":1,"total_mb":3,"power_draw_w":"20W","temp_c":"hot"},
                       {"index":1,"free_mb":2,"total_mb":4,"power_draw_w":{"w":1},"temp_c":50}]}'
             where node_id = 'junk';"#,
    );
    let r = get(cp.port, "/metrics").await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        r.headers.get("content-type").map(String::as_str),
        Some("text/plain; version=0.0.4; charset=utf-8")
    );
    let series: Vec<&str> = r.body.lines().filter(|l| !l.starts_with('#')).collect();
    assert_eq!(
        series,
        [
            BUILD_INFO,
            "witchgrid_up 1",
            "witchgrid_nodes_total 2",
            "witchgrid_node_up{node=\"good\"} 1",
            "witchgrid_node_up{node=\"junk\"} 1",
            "witchgrid_node_last_seen_seconds{node=\"good\"} 0",
            "witchgrid_node_last_seen_seconds{node=\"junk\"} 0",
            "witchgrid_node_cpu_cores{node=\"good\"} 4",
            "witchgrid_node_ram_free_mb{node=\"good\"} 5",
            "witchgrid_node_ram_total_mb{node=\"good\"} 8",
            "witchgrid_gpu_free_mb{node=\"good\",gpu=\"0\"} 1",
            "witchgrid_gpu_free_mb{node=\"junk\",gpu=\"0\"} 1",
            "witchgrid_gpu_free_mb{node=\"junk\",gpu=\"1\"} 2",
            "witchgrid_gpu_total_mb{node=\"good\",gpu=\"0\"} 3",
            "witchgrid_gpu_total_mb{node=\"junk\",gpu=\"0\"} 3",
            "witchgrid_gpu_total_mb{node=\"junk\",gpu=\"1\"} 4",
            "witchgrid_gpu_used_mb{node=\"good\",gpu=\"0\"} 2",
            "witchgrid_gpu_used_mb{node=\"junk\",gpu=\"0\"} 2",
            "witchgrid_gpu_used_mb{node=\"junk\",gpu=\"1\"} 2",
            "witchgrid_gpu_power_watts{node=\"good\",gpu=\"0\"} 20",
            "witchgrid_gpu_temp_celsius{node=\"good\",gpu=\"0\"} 40",
            "witchgrid_gpu_temp_celsius{node=\"junk\",gpu=\"1\"} 50",
            "witchgrid_node_cpu_temp_celsius{node=\"good\"} 41.5",
        ]
    );
    // Every sample value is a finite number; 15 HELP/TYPE pairs remain.
    for line in &series {
        let value = line.rsplit_once(' ').unwrap().1;
        assert!(value.parse::<f64>().is_ok_and(f64::is_finite), "{line}");
    }
    assert_eq!(r.body.matches("# TYPE ").count(), 15);
    assert_eq!(r.body.matches("# HELP ").count(), 15);
}

#[tokio::test]
async fn metrics_ui_nodes_and_stats_survive_unparsable_stored_hardware() {
    // C64: v0.9.7 answers 500 for /metrics, /ui/nodes and /ui/stats when
    // one node's stored hardware is not JSON. Rust shows and exports that
    // node without hardware data.
    let cp = start_cp(AuthConfig::default()).await;
    for (node, hardware) in [
        (
            "good",
            json!({"ram_free_mb": 7,
                   "gpus": [{"index": 0, "name": "RTX", "total_mb": 3000, "free_mb": 1000}]}),
        ),
        ("bad", json!({"ram_free_mb": 9})),
    ] {
        let r = post(
            cp.port,
            "/register",
            &json!({"node_id": node, "hostname": format!("{node}-host"), "hardware": hardware}),
        )
        .await;
        assert_eq!(r.status, 200);
    }
    for stored in ["not json", "{\"gpus\":[", ""] {
        exec(
            &cp,
            &format!("update nodes set hardware_json = '{stored}' where node_id = 'bad'"),
        );
        let r = get(cp.port, "/metrics").await;
        assert_eq!(r.status, 200, "{stored}: {}", r.body);
        assert!(r.body.contains("witchgrid_nodes_total 2\n"), "{}", r.body);
        assert!(r.body.contains("witchgrid_node_up{node=\"bad\"} 1\n"));
        assert!(!r.body.contains("witchgrid_node_ram_free_mb{node=\"bad\"}"));
        assert!(!r.body.contains("{node=\"bad\",gpu="));
        assert!(
            r.body
                .contains("witchgrid_node_ram_free_mb{node=\"good\"} 7\n")
        );
        assert!(
            r.body
                .contains("witchgrid_gpu_free_mb{node=\"good\",gpu=\"0\"} 1000\n")
        );

        let r = get(cp.port, "/ui/nodes").await;
        assert_eq!(r.status, 200, "{stored}: {}", r.body);
        assert!(
            r.body.contains("data-detail-key=\"node-bad\""),
            "{}",
            r.body
        );
        assert!(r.body.contains("bad-host"));
        assert!(r.body.contains("data-detail-key=\"node-good\""));
        assert!(r.body.contains("GPU 0 <span class=\"meta\">RTX</span>"));
        // Drawn as a node without a report, not as an unreadable one.
        assert!(!r.body.contains("unreadable report"), "{}", r.body);

        let r = get(cp.port, "/ui/stats").await;
        assert_eq!(r.status, 200, "{stored}: {}", r.body);
        assert_eq!(
            stats_gpus_and_vram(&r.body),
            ("1".into(), "1000 MB<span class=\"unit\">33%</span>".into())
        );
    }
}

/// A GPU node `box` (one 20 GB card) whose catalog has `bare` (only
/// alias/path/size_mb, the #24 row), `nosize` (a non-numeric size) and
/// `heavy` (a size, no ingredients, too big for the card).
async fn ingredientless_fleet(cp: &Cp) -> Fake {
    let agent = Fake::start().await;
    agent.set("GET /services", 200, "[]");
    agent.set("/port_check", 200, r#"{"available":true}"#);
    agent.set("POST /services", 201, r#"{"id":"svc-new","port":18080}"#);
    let r = post(
        cp.port,
        "/register",
        &json!({"node_id": "box", "hostname": "box", "agent_url": agent.url(),
                "hardware": {"gpus": [{"index": 0, "total_mb": 24000, "free_mb": 20000}],
                             "ram_free_mb": 64000},
                "models": [{"alias": "bare", "path": "/models/bare.gguf", "size_mb": 10},
                           {"alias": "nosize", "path": "/models/nosize.gguf", "size_mb": "unknown"},
                           {"alias": "heavy", "path": "/models/heavy.gguf", "size_mb": 90000}]}),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    for alias in ["bare", "nosize", "heavy"] {
        for (suffix, layers) in [("gpu", 99), ("cpu", 0)] {
            create_profile(
                cp,
                &format!("{alias}-{suffix}"),
                json!({"binary": "llama-server", "intent": {"context": 8192, "gpu_layers": layers},
                       "context": 8192, "kv_type": "q8_0", "default_port": 18080,
                       "model_alias": alias}),
            )
            .await;
        }
    }
    agent
}

#[tokio::test]
async fn spawn_and_preview_place_catalog_rows_without_ingredients_c78() {
    let cp = start_cp(AuthConfig::default()).await;
    let agent = ingredientless_fleet(&cp).await;
    let preview = |name: &str| {
        let body = json!({"profile_name": name});
        async move { post(cp.port, "/api/placement_preview", &body).await }
    };
    // Weights + the 1024 MB overhead; the KV cache is unknown.
    for (name, cpu_only, gpus) in [
        ("bare-gpu", false, json!([0])),
        ("bare-cpu", true, json!([])),
    ] {
        let r = preview(name).await;
        assert_eq!(r.status, 200, "{name}: {}", r.body);
        let v = r.json();
        assert_eq!(
            (
                v["ok"].clone(),
                v["cpu_only"].clone(),
                v["gpu_indices"].clone()
            ),
            (json!(true), json!(cpu_only), gpus),
            "{name}"
        );
        assert_eq!(v["est_mb"].as_f64(), Some(1034.0), "{name}");
        assert_eq!(v["model_path"], "/models/bare.gguf");
    }
    // No size: a CPU profile is still placed (estimate unknown), a GPU one
    // is refused with the reason.
    let v = preview("nosize-cpu").await.json();
    assert_eq!(
        (v["ok"].clone(), v["est_mb"].clone()),
        (json!(true), Value::Null)
    );
    let v = preview("nosize-gpu").await.json();
    assert_eq!(
        (v["ok"].clone(), v["est_mb"].clone()),
        (json!(false), Value::Null)
    );
    assert!(
        v["reason"]
            .as_str()
            .unwrap()
            .contains("has no usable size_mb"),
        "{v}"
    );
    let v = preview("heavy-gpu").await.json();
    assert_eq!(v["ok"], false);
    assert_eq!(v["est_mb"].as_f64(), Some(91024.0));
    assert!(
        v["reason"]
            .as_str()
            .unwrap()
            .contains("the KV cache is not counted"),
        "{v}"
    );

    // Spawn: placed and forwarded like any catalog row.
    for (name, gpus) in [
        ("bare-gpu", json!([0])),
        ("bare-cpu", json!([])),
        ("nosize-cpu", json!([])),
    ] {
        let r = post(cp.port, "/services", &json!({"profile": name})).await;
        assert_eq!(r.status, 201, "{name}: {}", r.body);
        let v = r.json();
        assert_eq!(
            (v["node_id"].clone(), v["gpus"].clone()),
            (json!("box"), gpus.clone())
        );
        let sent: Value = serde_json::from_str(&agent.seen("/services").last().unwrap().1).unwrap();
        assert_eq!(sent["profile_name"], name);
        assert_eq!(sent["gpus"], gpus);
        assert!(sent["model"].as_str().unwrap().starts_with("/models/"));
    }
    let spawns = agent.count("POST", "/services");
    let r = post(cp.port, "/services", &json!({"profile": "nosize-gpu"})).await;
    assert_eq!(r.status, 503, "{}", r.body);
    assert!(
        r.json()["error"]
            .as_str()
            .unwrap()
            .contains("has no usable size_mb")
    );
    let r = post(cp.port, "/services", &json!({"profile": "heavy-gpu"})).await;
    // No fit: the 503 of any catalog row no GPU can hold (C82 #23), with
    // estimated VRAM needed and available candidate VRAM.
    assert_eq!(r.status, 503, "{}", r.body);
    let v = r.json();
    assert!(
        v["error"]
            .as_str()
            .unwrap()
            .starts_with("no GPU has enough free VRAM for heavy-gpu + this model at context 8192:"),
        "{v}"
    );
    assert!(
        v["error"].as_str().unwrap().contains("box (20000 MB free)"),
        "{v}"
    );
    assert_eq!(v["est_mb"], json!(91024));
    assert_eq!(v["required_mb"], json!(100127));
    assert_eq!(
        v["candidates"],
        json!([{"node_id": "box", "total_free_mb": 20000, "gpu_count": 1}])
    );
    assert_eq!(agent.count("POST", "/services"), spawns);

    // Auto-spawn of an unsizable GPU profile: a 503 that says why.
    let r = call(cp.port, "POST", "/v1/llama/nosize-gpu/x", &[], "{}").await;
    assert_eq!(r.status, 503, "{}", r.body);
    assert!(
        r.json()["error"].as_str().unwrap().starts_with(
            "auto-spawn declined: the catalog entry for alias 'nosize' has no usable size_mb"
        ),
        "{}",
        r.body
    );
    assert_eq!(agent.count("POST", "/services"), spawns);
}

#[tokio::test]
async fn spawn_capacity_errors_and_device_follow_what_is_sent_c82() {
    let cp = start_cp(AuthConfig::default()).await;
    let agent = ingredientless_fleet(&cp).await;
    let cpu_agent = Fake::start().await;
    cpu_agent.set("GET /services", 200, "[]");
    cpu_agent.set("/port_check", 200, r#"{"available":true}"#);
    cpu_agent.set("POST /services", 201, r#"{"id":"svc-cpu","port":18080}"#);
    register(&cp, "cpu", &cpu_agent.url()).await;
    let base = json!({"binary": "llama-server", "context": 8192, "kv_type": "q8_0",
                      "default_port": 18080, "model_alias": "bare"});
    let with = |extra: Value| {
        let mut p = base.clone();
        p.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        p
    };
    for (name, profile) in [
        ("nolayers", with(json!({}))),
        (
            "pinned",
            with(json!({"intent": {"gpu_layers": 99}, "pin": {"node_id": "box", "gpus": [0]}})),
        ),
        (
            "weird",
            with(json!({"intent": {"gpu_layers": 99}, "default_device": "tpu"})),
        ),
        (
            "pinned-weird",
            with(json!({"default_device": "tpu",
                                     "pin": {"node_id": "box", "gpus": [0]}})),
        ),
        ("absent", with(json!({"model_alias": "nowhere"}))),
        (
            "offline",
            with(json!({"model_alias": "gone", "intent": {"gpu_layers": 99}})),
        ),
    ] {
        create_profile(&cp, name, profile).await;
    }
    let spawn = |body: Value| async move { post(cp.port, "/services", &body).await };
    let last_sent = |fake: &Fake| -> Value {
        serde_json::from_str(&fake.seen("/services").last().unwrap().1).unwrap()
    };

    // #23: a resolved alias nothing can hold is a 503; an unresolvable
    // model is still a 400.
    let r = spawn(json!({"profile": "heavy-gpu"})).await;
    assert_eq!(r.status, 503, "{}", r.body);
    let v = r.json();
    assert!(
        v["error"]
            .as_str()
            .unwrap()
            .starts_with("no GPU has enough free VRAM for heavy-gpu + this model at context 8192:"),
        "{v}"
    );
    assert_eq!(v["alias"], json!("heavy"));
    assert_eq!(v["est_mb"], json!(91024));
    assert_eq!(v["required_mb"], json!(100127));
    let r = spawn(json!({"profile": "absent"})).await;
    assert_eq!(r.status, 400, "{}", r.body);
    assert!(
        r.json()["error"]
            .as_str()
            .unwrap()
            .starts_with("no model resolved for absent (request had no model"),
        "{}",
        r.body
    );
    // An alias only in a stale node's catalog is a 503 naming the stale node
    // rather than falsely claiming the alias is missing from every catalog.
    let old = Fake::start().await;
    let r = post(
        cp.port,
        "/register",
        &json!({"node_id": "old", "hostname": "old", "agent_url": old.url(),
                "models": [{"alias": "gone", "path": "/models/gone.gguf", "size_mb": 10}]}),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    exec(
        &cp,
        "update nodes set last_seen_at = datetime('now', '-1 hour') where node_id = 'old'",
    );
    let r = spawn(json!({"profile": "offline"})).await;
    assert_eq!(r.status, 503, "{}", r.body);
    let v = r.json();
    assert!(v["error"].as_str().unwrap().contains("old (stale)"), "{v}");
    assert_eq!(
        v["unavailable_nodes"],
        json!([{"node_id": "old", "reason": "stale"}])
    );

    // #25: the reply's device and gpus are what the agent was sent.
    let spawns = agent.count("POST", "/services");
    let r = spawn(json!({"profile": "nolayers"})).await;
    assert_eq!(r.status, 201, "{}", r.body);
    let v = r.json();
    assert_eq!(
        (v["gpus"].clone(), v["device"].clone()),
        (json!([0]), json!("gpu"))
    );
    assert_eq!(last_sent(&agent)["gpus"], json!([0]));

    // Forced CPU on a pinned profile: the pinned node, no GPUs sent.
    let r = spawn(json!({"profile": "pinned", "device": "cpu"})).await;
    assert_eq!(r.status, 201, "{}", r.body);
    let v = r.json();
    assert_eq!(
        (
            v["node_id"].clone(),
            v["placed_by"].clone(),
            v["gpus"].clone(),
            v["device"].clone()
        ),
        (json!("box"), json!("pin"), json!([]), json!("cpu"))
    );
    let sent = last_sent(&agent);
    assert_eq!(
        (
            sent["gpus"].clone(),
            sent["profile"]["intent"]["gpu_layers"].clone()
        ),
        (json!([]), json!(0))
    );
    // Forced CPU with explicit GPUs and a tensor split: neither is sent.
    let r = spawn(
        json!({"profile": "bare-gpu", "device": "cpu", "node_id": "box",
                         "gpus": [0], "tensor_split": [1]}),
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(
        (r.json()["gpus"].clone(), r.json()["device"].clone()),
        (json!([]), json!("cpu"))
    );
    let sent = last_sent(&agent);
    assert_eq!(
        (sent["gpus"].clone(), sent["tensor_split"].clone()),
        (json!([]), Value::Null)
    );
    assert_eq!(agent.count("POST", "/services"), spawns + 3);

    // A GPU profile on an explicit CPU node: no GPUs sent, so "cpu".
    let r = spawn(json!({"profile": "bare-gpu", "node_id": "cpu", "gpus": [],
                         "model": "/models/bare.gguf"}))
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    let v = r.json();
    assert_eq!(
        (v["node_id"].clone(), v["gpus"].clone(), v["device"].clone()),
        (json!("cpu"), json!([]), json!("cpu"))
    );
    assert_eq!(last_sent(&cpu_agent)["gpus"], json!([]));

    // An unknown stored default_device is refused, naming it; nothing is sent.
    let spawns = agent.count("POST", "/services");
    for name in ["weird", "pinned-weird"] {
        let r = spawn(json!({"profile": name})).await;
        assert_eq!(
            (r.status, r.json()),
            (
                400,
                json!({"error": format!(
                    "profile {name} has an invalid default_device 'tpu' (expected auto|cpu|gpu); \
                     fix it with PUT /api/profiles/{name} or pass device in the request")})
            )
        );
        let r = post(
            cp.port,
            "/api/placement_preview",
            &json!({"profile_name": name}),
        )
        .await;
        assert_eq!(r.status, 400, "{}", r.body);
        assert!(
            r.body.contains("invalid default_device 'tpu'"),
            "{}",
            r.body
        );
        let r = call(cp.port, "POST", &format!("/v1/llama/{name}/x"), &[], "{}").await;
        assert_eq!(r.status, 503, "{}", r.body);
        assert!(
            r.json()["error"].as_str().unwrap().starts_with(&format!(
                "auto-spawn declined: profile {name} has an invalid default_device 'tpu'"
            )),
            "{}",
            r.body
        );
    }
    assert_eq!(agent.count("POST", "/services"), spawns);
    // A request device overrides it.
    let r = spawn(json!({"profile": "weird", "device": "gpu"})).await;
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(
        (r.json()["gpus"].clone(), r.json()["device"].clone()),
        (json!([0]), json!("gpu"))
    );
}

#[tokio::test]
async fn spawn_reports_non_object_agent_replies_as_502_c78() {
    let cp = start_cp(AuthConfig::default()).await;
    let agent = ingredientless_fleet(&cp).await;
    let body = json!({"profile": "bare-cpu", "node_id": "box", "gpus": [], "port": 18090});
    for (status, reply, what) in [
        (204, "", "an empty body"),
        (200, "not json", "invalid JSON"),
        (200, "[1]", "a JSON array"),
        (200, "[]", "a JSON array"),
        (200, "5", "a JSON number"),
        (200, "true", "a JSON boolean"),
        (200, "null", "JSON null"),
        (202, r#""str""#, "a JSON string"),
    ] {
        agent.set("POST /services", status, reply);
        let r = post(cp.port, "/services", &body).await;
        assert_eq!(r.status, 502, "{status} {reply}: {}", r.body);
        assert_eq!(
            r.json(),
            json!({
                "error": format!(
                    "agent on node box accepted the spawn (HTTP {status}) but its reply is not a \
                     JSON object (got {what}); the service may be running: check GET /services"),
                "node_id": "box",
                "port": 18090,
                "agent_status": status,
            }),
            "{status} {reply}"
        );
    }
    // No port sent: the one the agent binds, the profile's default_port.
    let r = post(
        cp.port,
        "/services",
        &json!({"profile": "bare-cpu", "node_id": "box", "gpus": []}),
    )
    .await;
    assert_eq!((r.status, r.json()["port"].clone()), (502, json!(18080)));
    // An object is still tagged and passed with the agent's status.
    agent.set("POST /services", 201, r#"{"id":"x","node_id":"spoof"}"#);
    let r = post(cp.port, "/services", &body).await;
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(
        r.json(),
        json!({"id": "x", "node_id": "box", "placed_by": "cp", "gpus": [], "device": "cpu"})
    );
    // A transport failure is still "agent unreachable".
    let dead = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_port = dead.local_addr().unwrap().port();
    drop(dead);
    register(&cp, "dead", &format!("http://127.0.0.1:{dead_port}")).await;
    let r = post(
        cp.port,
        "/services",
        &json!({"profile": "bare-cpu", "node_id": "dead", "gpus": [], "model": "/m.gguf"}),
    )
    .await;
    assert_eq!(r.status, 502);
    assert!(
        r.json()["error"]
            .as_str()
            .unwrap()
            .starts_with("agent unreachable: ")
    );
}

#[tokio::test]
async fn pinned_auto_spawn_without_a_reply_port_waits_on_the_bound_port_c78() {
    let cp = start_cp(AuthConfig::default()).await;
    let work = Workload::start(Act::Json(
        200,
        "application/json",
        r#"{"answer":42}"#.into(),
    ))
    .await;
    work.ready_in(Duration::ZERO);
    let agent = Fake::start().await;
    agent.set("GET /services", 200, "[]");
    agent.set("/port_check", 200, r#"{"available":true}"#);
    agent.set("POST /services", 201, r#"{"id":"svc"}"#);
    let r = post(
        cp.port,
        "/register",
        &json!({"node_id": "box", "hostname": "box", "agent_url": agent.url(),
                "hardware": {"gpus": [{"index": 0, "total_mb": 24000, "free_mb": 20000}]},
                "models": [{"alias": "m7", "path": "/models/m7.gguf", "size_mb": 5000}]}),
    )
    .await;
    assert_eq!(r.status, 200);
    let base = json!({"binary": "llama-server", "intent": {"context": 8192, "gpu_layers": 99},
                      "context": 8192, "kv_type": "f16", "model_alias": "m7"});
    let mut pin_port = base.clone();
    pin_port["pin"] = json!({"node_id": "box", "gpus": [0], "port": work.port});
    create_profile(&cp, "pin-port", pin_port).await;
    let mut default_port = base.clone();
    default_port["pin"] = json!({"node_id": "box", "gpus": [0]});
    default_port["default_port"] = json!(work.port);
    create_profile(&cp, "pin-default", default_port).await;
    let mut no_port = base;
    no_port["pin"] = json!({"node_id": "box", "gpus": [0]});
    create_profile(&cp, "pin-none", no_port).await;

    // The pin's port (sent to the agent), then the profile's default_port
    // (what the agent binds when sent none): served, not a 500.
    for name in ["pin-port", "pin-default"] {
        let r = call(cp.port, "POST", &format!("/v1/llama/{name}/x"), &[], "{}").await;
        assert_eq!((r.status, r.json()), (200, json!({"answer": 42})), "{name}");
    }
    let sent: Vec<Value> = agent
        .seen("/services")
        .iter()
        .filter(|(_, b)| !b.is_empty())
        .map(|(_, b)| serde_json::from_str(b).unwrap())
        .collect();
    assert_eq!(sent.len(), 2);
    assert_eq!(
        (sent[0]["port"].clone(), sent[1]["port"].clone()),
        (json!(work.port), Value::Null)
    );

    // No port anywhere: a 502 naming the problem.
    let r = call(cp.port, "POST", "/v1/llama/pin-none/x", &[], "{}").await;
    assert_eq!(r.status, 502, "{}", r.body);
    assert_eq!(
        r.json(),
        json!({"error": "auto-spawn: the agent on node box accepted the spawn of pin-none but its \
                         reply names no port, and neither the request nor the profile sets one; \
                         the service may be running: check GET /services"})
    );
    // A non-object reply to a pinned auto-spawn is #28's 502, not a 500.
    agent.set("POST /services", 200, "[]");
    let r = call(cp.port, "POST", "/v1/llama/pin-port/x", &[], "{}").await;
    assert_eq!(r.status, 502, "{}", r.body);
    assert_eq!(r.json()["port"], work.port);
    assert!(
        r.json()["error"]
            .as_str()
            .unwrap()
            .contains("but its reply is not a JSON object (got a JSON array)"),
        "{}",
        r.body
    );
}

/// C79 (#21): a query string is not part of a name or id taken from a path
/// segment. v0.9.7 resolves `lily?x=1`, patches node `n1?x=1`, looks up
/// profile `chat?x=1`, and so on; the query itself still reaches the agent
/// where the CP forwards the path.
#[tokio::test]
async fn query_strings_are_not_part_of_names_or_ids_c79() {
    let cp = start_cp(AuthConfig::default()).await;
    let workload = Fake::start().await;
    workload.set("/health", 200, "{}");
    let agent = Fake::start().await;
    let w = workload.port;
    agent.set(
        "/services",
        200,
        json!([{"profile": "chat", "alive": true, "port": w}]).to_string(),
    );
    agent.set("/services/log/svc-1", 200, "line\n");
    agent.set("/llama_cpp/installed", 200, r#"{"installed":[]}"#);
    register(&cp, "n1", &agent.url()).await;
    exec(
        &cp,
        r#"insert into profiles (name, profile_json, version, created_at, updated_at) values
           ('chat', '{"binary":"llama-server"}', 1, 'x', 'x');
           insert into profile_aliases values ('lily', 'chat', 'x', 'x');"#,
    );

    let r = get(cp.port, "/resolve/lily?x=1").await;
    assert_eq!(
        (r.status, r.json()),
        (
            200,
            json!({"profile": "chat", "alias": "lily", "host": "127.0.0.1", "port": w,
                   "base_url": format!("http://127.0.0.1:{w}")})
        )
    );
    let r = get(cp.port, "/resolve/lily/x?y=/z").await;
    assert_eq!((r.status, r.json()["alias"].clone()), (200, json!("lily")));
    let r = get(cp.port, "/resolve/?x=1").await;
    assert_eq!(r.status, 400, "{}", r.body);

    let r = get(cp.port, "/api/ready/lily?x=1").await;
    assert_eq!((r.status, r.json()["ready"].clone()), (200, json!(true)));

    let r = call(
        cp.port,
        "PATCH",
        "/api/nodes/n1?x=1",
        &[],
        r#"{"state":"draining"}"#,
    )
    .await;
    assert_eq!(
        (r.status, r.json()),
        (200, json!({"node_id": "n1", "state": "draining"}))
    );
    let r = call(
        cp.port,
        "PATCH",
        "/api/nodes/?x=1",
        &[],
        r#"{"state":"active"}"#,
    )
    .await;
    assert_eq!(
        (r.status, r.json()),
        (400, json!({"error": "node_id required"}))
    );

    let plain = get(cp.port, "/api/profiles/chat").await;
    let r = get(cp.port, "/api/profiles/chat?x=1").await;
    assert_eq!((r.status, r.json()), (200, plain.json()));
    let r = get(cp.port, "/api/bench/nope?x=1").await;
    assert_eq!(
        (r.status, r.json()),
        (404, json!({"error": "no such bench: nope"}))
    );
    let r = get(cp.port, "/api/layout/runs/nope?x=1").await;
    assert_eq!(
        (r.status, r.json()),
        (404, json!({"error": "no such run: nope"}))
    );
    let r = call(cp.port, "DELETE", "/api/profile-aliases/lily?x", &[], "").await;
    assert_eq!(r.status, 204);
    let left: i64 = cp
        .app
        .db()
        .query_row("select count(*) from profile_aliases", [], |row| row.get(0))
        .unwrap();
    assert_eq!(left, 0);

    // Node ids before a query; the query goes on to the agent.
    let r = get(cp.port, "/services/log/n1/svc-1?tail=5").await;
    assert_eq!((r.status, r.body.as_str()), (200, "line\n"));
    let r = get(cp.port, "/api/nodes/n1/llama_cpp/installed?all=1").await;
    assert_eq!(r.status, 200, "{}", r.body);
    let targets = agent.targets();
    assert!(
        targets.contains(&"GET /services/log/svc-1?tail=5".to_owned()),
        "{targets:?}"
    );
    assert!(
        targets.contains(&"GET /llama_cpp/installed?all=1".to_owned()),
        "{targets:?}"
    );
}

/// C79 (#29): the llama_cpp proxy forwards the request's own method, never
/// writes `_auth_token` into a body that is not a JSON object, and answers
/// a body that is not JSON with a 400 without calling the agent. v0.9.7
/// sends every non-GET as POST, 502s ("agent unreachable") a bad body and
/// overwrites an array's first element with the secret.
#[tokio::test]
async fn llama_cpp_proxy_keeps_the_method_and_non_object_bodies_c79() {
    let auth = AuthConfig {
        shared_secret: "s3cret".into(),
        ..AuthConfig::default()
    };
    let cp = start_cp(auth).await;
    let agent = Fake::start().await;
    agent.set("/llama_cpp/install", 202, r#"{"install_id":"i1"}"#);
    agent.set("/llama_cpp/activate", 200, r#"{"current_path":"/b2"}"#);
    agent.set("/llama_cpp/installed", 200, r#"{"installed":[]}"#);
    let bearer = [("Authorization", "Bearer s3cret")];
    let reg = json!({"node_id": "n1", "hostname": "h", "agent_url": agent.url()}).to_string();
    assert_eq!(
        call(cp.port, "POST", "/register", &bearer, &reg)
            .await
            .status,
        200
    );

    let send = |method: &'static str, action: &'static str, body: &'static str| {
        let port = cp.port;
        async move {
            call(
                port,
                method,
                &format!("/api/nodes/n1/llama_cpp/{action}"),
                &[("Authorization", "Bearer s3cret")],
                body,
            )
            .await
        }
    };
    // What the dashboard sends is unchanged.
    let r = send("POST", "install", r#"{"tag":"b2","flavor":"cpu"}"#).await;
    assert_eq!((r.status, r.json()), (202, json!({"install_id": "i1"})));
    let r = send("GET", "installed", "").await;
    assert_eq!((r.status, r.json()), (200, json!({"installed": []})));
    // Other methods and bodies.
    assert_eq!(send("PUT", "activate", r#"{"tag":"b2"}"#).await.status, 200);
    assert_eq!(send("DELETE", "install", "null").await.status, 202);
    assert_eq!(send("POST", "install", "[1]").await.status, 202);
    assert_eq!(send("POST", "install", "[]").await.status, 202);
    // (PATCH /api/nodes/... is the node-state route, as in v0.9.7.)
    assert_eq!(send("DELETE", "install", "5").await.status, 202);
    assert_eq!(send("POST", "install", "").await.status, 202);
    let before = agent.requests().len();
    for bad in ["nope", "{", "{} x"] {
        let r = send("POST", "install", bad).await;
        assert_eq!(r.status, 400, "{bad}: {}", r.body);
        assert!(
            r.json()["error"]
                .as_str()
                .unwrap()
                .starts_with("bad json: "),
            "{}",
            r.body
        );
    }
    assert_eq!(
        agent.requests().len(),
        before,
        "a bad body reached the agent"
    );

    let auth = Some("Bearer s3cret".to_owned());
    let want = |method: &str, path: &str, body: &str| {
        (
            method.to_owned(),
            path.to_owned(),
            auth.clone(),
            body.to_owned(),
        )
    };
    assert_eq!(
        agent.requests(),
        vec![
            want(
                "POST",
                "/llama_cpp/install",
                r#"{"tag":"b2","flavor":"cpu","_auth_token":"s3cret"}"#
            ),
            want("GET", "/llama_cpp/installed", ""),
            want(
                "PUT",
                "/llama_cpp/activate",
                r#"{"tag":"b2","_auth_token":"s3cret"}"#
            ),
            want("DELETE", "/llama_cpp/install", "null"),
            want("POST", "/llama_cpp/install", "[1]"),
            want("POST", "/llama_cpp/install", "[]"),
            want("DELETE", "/llama_cpp/install", "5"),
            want("POST", "/llama_cpp/install", ""),
        ]
    );
}

/// C79 (#30): `PUT /api/nodes/{id}/auto-restart` is the only toggle route,
/// and only a JSON boolean sets it. v0.9.7 takes any method and any path
/// containing `/auto-restart` after a node segment, and disables on
/// anything but a literal `true` (`{"auto_restart": 1}` turns it off).
#[tokio::test]
async fn auto_restart_is_an_exact_put_of_a_boolean_c79() {
    let cp = start_cp(AuthConfig::default()).await;
    let agent = Fake::start().await;
    agent.set("PUT /settings", 200, r#"{"auto_restart":"as sent"}"#);
    register(&cp, "n1", &agent.url()).await;
    let state = || -> Option<i64> {
        cp.app
            .db()
            .query_row(
                "select auto_restart from nodes where node_id = 'n1'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    };
    let toggle = |method: &'static str, path: &'static str, body: &'static str| {
        let port = cp.port;
        async move { call(port, method, path, &[], body).await }
    };
    const PATH: &str = "/api/nodes/n1/auto-restart";

    // What the dashboard sends (PUT, a JSON boolean) works as before.
    let r = toggle("PUT", PATH, r#"{"auto_restart":false}"#).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(state(), Some(0));
    let r = toggle("PUT", PATH, r#"{"auto_restart":true}"#).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(state(), Some(1));
    let sent = agent.requests().len();

    // A value that is not a boolean is refused; the node stays enabled.
    for (body, kind) in [
        (r#"{"auto_restart":1}"#, "a number"),
        (r#"{"auto_restart":0}"#, "a number"),
        (r#"{"auto_restart":"false"}"#, "a string"),
    ] {
        let r = toggle("PUT", PATH, body).await;
        assert_eq!(
            (r.status, r.json()),
            (
                400,
                json!({"error": format!("auto_restart must be a JSON boolean, true or false (got {kind})")})
            ),
            "{body}"
        );
    }
    let r = toggle("PUT", PATH, "[1]").await;
    assert_eq!(
        (r.status, r.json()),
        (
            400,
            json!({"error": r#"body must be a JSON object {"auto_restart": true|false} (got an array)"#})
        )
    );
    for body in ["{}", r#"{"auto_restart":null}"#] {
        let r = toggle("PUT", PATH, body).await;
        assert_eq!(
            (r.status, r.json()),
            (400, json!({"error": "auto_restart (bool) required"}))
        );
    }
    // Other methods: 405 with Allow: PUT.
    for method in ["POST", "GET", "DELETE"] {
        let r = toggle(method, PATH, r#"{"auto_restart":false}"#).await;
        assert_eq!(r.status, 405, "{method}: {}", r.body);
        assert_eq!(header(&r, "allow"), Some("PUT"), "{method}");
        assert!(
            r.json()["error"]
                .as_str()
                .unwrap()
                .starts_with(&format!("method not allowed: {method} ")),
            "{}",
            r.body
        );
    }
    // Only the exact path.
    for path in [
        "/api/nodes/n1/x/auto-restart-y",
        "/api/nodes/n1/auto-restart/",
        "/api/nodes/n1/auto-restart-y",
        "/api/nodes/n1/x/auto-restart",
    ] {
        let r = toggle("PUT", path, r#"{"auto_restart":false}"#).await;
        assert_eq!(
            (r.status, r.json()),
            (404, json!({"error": "not found"})),
            "{path}"
        );
    }
    for path in ["/api/nodes/auto-restart", "/api/nodes//auto-restart"] {
        let r = toggle("PUT", path, r#"{"auto_restart":false}"#).await;
        assert_eq!(
            (r.status, r.json()),
            (
                404,
                json!({"error": "expected /api/nodes/{id}/auto-restart"})
            ),
            "{path}"
        );
    }
    assert_eq!(state(), Some(1));
    assert_eq!(
        agent.requests().len(),
        sent,
        "a refused toggle reached the agent"
    );

    // A query does not change the route (C79, #21).
    let r = toggle(
        "PUT",
        "/api/nodes/n1/auto-restart?x=1",
        r#"{"auto_restart":false}"#,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(state(), Some(0));
    let bodies: Vec<String> = agent
        .requests()
        .into_iter()
        .map(|(m, p, _, b)| format!("{m} {p} {b}"))
        .collect();
    assert_eq!(
        bodies,
        [
            r#"PUT /settings {"auto_restart":false}"#,
            r#"PUT /settings {"auto_restart":true}"#,
            r#"PUT /settings {"auto_restart":false}"#,
        ]
    );
}

/// C79 (#35): `POST /api/scan-dirs` with `"extra": null` reads the dirs, as
/// without `extra`. v0.9.7 posts `{"extra": null}` to the agent, which
/// both agents refuse with 400 "extra (array of paths) required".
#[tokio::test]
async fn scan_dirs_null_extra_reads_c79() {
    let cp = start_cp(AuthConfig::default()).await;
    let agent = Fake::start().await;
    agent.set(
        "GET /scan-dirs",
        200,
        r#"{"canonical":"/models","extra":["/a"]}"#,
    );
    agent.set(
        "POST /scan-dirs",
        200,
        r#"{"canonical":"/models","extra":["/b"],"count":1}"#,
    );
    register(&cp, "n1", &agent.url()).await;
    let read = json!({"canonical": "/models", "extra": ["/a"]});
    for body in [
        json!({"node_id": "n1"}),
        json!({"node_id": "n1", "extra": null}),
    ] {
        let r = post(cp.port, "/api/scan-dirs", &body).await;
        assert_eq!((r.status, r.json()), (200, read.clone()), "{body}");
    }
    // A list still saves (what the dashboard's editor sends).
    let r = post(
        cp.port,
        "/api/scan-dirs",
        &json!({"node_id": "n1", "extra": ["/b"]}),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let sent: Vec<String> = agent
        .requests()
        .into_iter()
        .map(|(m, p, _, b)| format!("{m} {p} {b}"))
        .collect();
    assert_eq!(
        sent,
        [
            "GET /scan-dirs ",
            "GET /scan-dirs ",
            r#"POST /scan-dirs {"extra":["/b"]}"#,
        ]
    );
}

/// C80 (#34): the service-log proxy relays the agent's own Content-Type.
/// v0.9.7 labels every answer `text/plain`, a JSON 404 included.
#[tokio::test]
async fn log_proxy_relays_the_agent_content_type_c80() {
    let cp = start_cp(AuthConfig::default()).await;
    let agent = Fake::start().await;
    agent.set_typed(
        "/services/log/svc-1",
        200,
        "text/plain; charset=utf-8",
        "line 1\nline 2\n",
    );
    agent.set_typed("/services/log/bare-text", 200, "", "no type here\n");
    agent.set_typed("/services/log/bare-json", 200, "", r#"{"lines":[]}"#);
    agent.set_typed("/services/log/html", 200, "text/html", "<b>log</b>");
    register(&cp, "n1", &agent.url()).await;
    let fetched = |id: &str| {
        let path = format!("/services/log/n1/{id}");
        async move {
            let r = get(cp.port, &path).await;
            let content_type = header(&r, "content-type").map(str::to_owned);
            (r.status, r.body, content_type)
        }
    };
    let plain = Some("text/plain; charset=utf-8".to_owned());
    let json = Some("application/json".to_owned());
    assert_eq!(
        fetched("svc-1").await,
        (200, "line 1\nline 2\n".into(), plain.clone())
    );
    // The agent's JSON 404 (the fake's unknown route) stays JSON.
    assert_eq!(
        fetched("missing").await,
        (404, r#"{"error":"not found"}"#.into(), json.clone())
    );
    // No Content-Type from the agent: sniffed.
    assert_eq!(
        fetched("bare-text").await,
        (200, "no type here\n".into(), plain.clone())
    );
    assert_eq!(
        fetched("bare-json").await,
        (200, r#"{"lines":[]}"#.into(), json)
    );
    // An active type is never served from the CP's origin.
    assert_eq!(fetched("html").await, (200, "<b>log</b>".into(), plain));
}

/// C80 (#22): every proxy that passes an agent reply through relays the
/// agent's own Content-Type (sniffed when it sent none). v0.9.7 labels
/// them all `application/json`, plain text included. Replies the CP builds
/// itself stay `application/json`.
#[tokio::test]
async fn pass_through_replies_relay_the_agent_content_type_c80() {
    let cp = start_cp(AuthConfig::default()).await;
    let agent = ingredientless_fleet(&cp).await;
    let plain = "text/plain; charset=utf-8";
    let routes: [(&str, &str, &str); 6] = [
        ("POST", "/unmanaged/kill", r#"{"pid":7,"node_id":"box"}"#),
        (
            "POST",
            "/models/delete",
            r#"{"node_id":"box","path":"/m.gguf"}"#,
        ),
        ("POST", "/scan-dirs", r#"{"node_id":"box"}"#),
        ("GET", "/llama_cpp/installed", ""),
        ("POST", "/services/stop", r#"{"node_id":"box","id":"svc"}"#),
        (
            "POST",
            "/services",
            r#"{"profile":"bare-cpu","node_id":"box","gpus":[],"port":18090}"#,
        ),
    ];
    let cp_path = |agent_path: &str| match agent_path {
        "/scan-dirs" => "/api/scan-dirs".to_owned(),
        "/llama_cpp/installed" => "/api/nodes/box/llama_cpp/installed".to_owned(),
        other => other.to_owned(),
    };
    for (method, agent_path, body) in routes {
        let path = cp_path(agent_path);
        // The spawn proxy passes only non-2xx replies through.
        for (status, declared, reply, want) in [
            (500, "text/plain", "kaputt", Some("text/plain")),
            (409, plain, "busy", Some(plain)),
            (500, "", "no type", Some(plain)),
            (500, "", r#"{"error":"sniffed"}"#, Some("application/json")),
            (
                503,
                "application/json",
                r#"{"error":"down"}"#,
                Some("application/json"),
            ),
            (500, "text/html", "<script>x</script>", Some(plain)),
            (500, "application/json", "", None),
        ] {
            // The method route wins over the fixture's; the type is per path.
            agent.set_typed(agent_path, status, declared, reply);
            agent.set(&format!("{method} {agent_path}"), status, reply);
            let r = call(cp.port, method, &path, &[], body).await;
            assert_eq!(
                (r.status, r.body.as_str(), header(&r, "content-type")),
                (status, reply, want),
                "{method} {path} {declared:?} {reply:?}"
            );
        }
    }
    // The CP's own replies on those routes keep application/json.
    let r = post(cp.port, "/api/scan-dirs", &json!({"node_id": "nope"})).await;
    assert_eq!(
        (r.status, header(&r, "content-type")),
        (404, Some("application/json"))
    );
}

#[tokio::test]
async fn explicit_and_node_only_placement_and_pinned_shared_join_c83() {
    let cp = start_cp(AuthConfig::default()).await;
    let shared = json!([{"id": "shr", "alive": true, "port": 18500, "model_path": "/models/m7.gguf",
                         "gpus": [1], "shared": {"role": "server", "group": "grp", "key": "k1",
                         "adapters": ["/l/a.gguf"], "slots": 4, "ctx_per_slot": 8192,
                         "slots_in_use": 1, "ctx_per_slot_in_use": 8192, "context": 32768}}]);
    let mut fakes = Vec::new();
    for (node, models, locals) in [
        (
            "box",
            json!([{"alias": "m7", "path": "/models/m7.gguf", "size_mb": 5000},
                   {"alias": "boxonly", "path": "/models/b.gguf", "size_mb": 5000},
                   {"alias": "big", "path": "/models/big.gguf", "size_mb": 90000}]),
            json!([{"name": "voice", "port": 18093, "vram_mb": 2048}]),
        ),
        (
            "other",
            json!([{"alias": "m7", "path": "/srv/m7.gguf", "size_mb": 5000}]),
            json!([]),
        ),
    ] {
        let fake = Fake::start().await;
        fake.set(
            "GET /services",
            200,
            if node == "box" {
                shared.to_string()
            } else {
                "[]".into()
            },
        );
        fake.set("/port_check", 200, r#"{"available":true}"#);
        fake.set("POST /services", 201, r#"{"id":"svc-new"}"#);
        let r = post(
            cp.port,
            "/register",
            &json!({"node_id": node, "hostname": node, "agent_url": fake.url(),
                    "hardware": {"gpus": [{"index": 0, "total_mb": 24000, "free_mb": 20000},
                                          {"index": 1, "total_mb": 24000, "free_mb": 20000}]},
                    "models": models, "local_services": locals}),
        )
        .await;
        assert_eq!(r.status, 200, "{}", r.body);
        fakes.push(fake);
    }
    let (boxa, other) = (&fakes[0], &fakes[1]);
    let llama = |alias: &str| {
        json!({"binary": "llama-server", "intent": {"context": 8192, "gpu_layers": 99},
               "context": 8192, "kv_type": "f16", "default_port": 18080, "model_alias": alias})
    };
    let sharing = |gpus: Value| {
        json!({"binary": "llama-server", "share_group": "grp", "lora": "/l/a.gguf",
               "intent": {"context": 8192, "parallel_slots": 1, "gpu_layers": 99},
               "context": 8192, "kv_type": "f16", "default_port": 18400, "model_alias": "m7",
               "pin": {"node_id": "box", "gpus": gpus}})
    };
    for (name, profile) in [
        ("chat", llama("m7")),
        ("boxonly", llama("boxonly")),
        ("huge", llama("big")),
        (
            "voice",
            json!({"binary": "local", "local_service": "voice", "intent": {"gpu_layers": 99}}),
        ),
        ("shared-pinned", sharing(json!([1]))),
        ("shared-lonely", sharing(json!([0]))),
    ] {
        create_profile(&cp, name, profile).await;
    }
    let spawn = |body: Value| async move { post(cp.port, "/services", &body).await };
    let last_sent = |fake: &Fake| -> Value {
        serde_json::from_str(&fake.seen("/services").last().unwrap().1).unwrap()
    };
    let error = |r: &Reply| r.json()["error"].as_str().unwrap_or_default().to_string();
    let posts = |fakes: &[Fake]| {
        fakes
            .iter()
            .map(|f| f.count("POST", "/services"))
            .sum::<usize>()
    };

    // gpus without node_id: a 400, nothing sent (v0.9.7 ignores gpus).
    let before = posts(&fakes);
    let r = spawn(json!({"profile": "chat", "gpus": [1]})).await;
    assert_eq!(r.status, 400, "{}", r.body);
    assert!(error(&r).starts_with("gpus requires node_id"), "{}", r.body);
    // Unknown node: the release's 404, for node_id alone too.
    for body in [
        json!({"profile": "chat", "node_id": "ghost"}),
        json!({"profile": "chat", "node_id": "ghost", "gpus": [0]}),
    ] {
        let r = spawn(body).await;
        assert_eq!(
            (r.status, r.json()),
            (404, json!({"error": "no agent for node_id: ghost"}))
        );
    }
    assert_eq!(posts(&fakes), before);

    // node_id alone: placed on that node, GPUs by the normal fit.
    for (node, fake, path) in [
        ("box", boxa, "/models/m7.gguf"),
        ("other", other, "/srv/m7.gguf"),
    ] {
        let r = spawn(json!({"profile": "chat", "node_id": node})).await;
        assert_eq!(r.status, 201, "{}", r.body);
        assert_eq!(
            (r.json()["node_id"].clone(), r.json()["placed_by"].clone()),
            (json!(node), json!("cp"))
        );
        let sent = last_sent(fake);
        assert_eq!(
            (sent["model"].clone(), sent["port"].clone()),
            (json!(path), json!(18080))
        );
        assert_eq!(sent["gpus"].as_array().unwrap().len(), 1, "{sent}");
    }
    // ... a 503 when nothing on it fits, a 400 when it lacks the model.
    let before = posts(&fakes);
    let r = spawn(json!({"profile": "huge", "node_id": "box"})).await;
    assert_eq!(r.status, 503, "{}", r.body);
    let v = r.json();
    assert!(
        v["error"].as_str().unwrap().starts_with(
            "no GPU on node box has enough free VRAM for huge + this model at context 8192:"
        ),
        "{v}"
    );
    assert!(
        v["error"]
            .as_str()
            .unwrap()
            .contains("box (40000 MB free across 2 GPUs)"),
        "{v}"
    );
    assert_eq!(
        v["candidates"],
        json!([{"node_id": "box", "total_free_mb": 40000, "gpu_count": 2}])
    );
    let r = spawn(json!({"profile": "boxonly", "node_id": "other"})).await;
    assert_eq!(r.status, 400, "{}", r.body);
    assert!(
        error(&r).starts_with("no model resolved for boxonly"),
        "{}",
        r.body
    );
    // A local service on a node that does not declare it: 503 (node only),
    // 400 (explicit).
    let r = spawn(json!({"profile": "voice", "node_id": "other"})).await;
    assert_eq!(r.status, 503, "{}", r.body);
    let r = spawn(json!({"profile": "voice", "node_id": "other", "gpus": [0]})).await;
    assert_eq!(
        (r.status, r.json()),
        (
            400,
            json!({"error": "node other does not declare local service 'voice' (add voice.json to \
                             its WITCHGRID_LOCAL_SERVICES dir, or omit node_id/gpus to place it)"})
        )
    );
    // Explicit with a catalog alias the node lacks: still the 400.
    let r = spawn(json!({"profile": "boxonly", "node_id": "other", "gpus": [0]})).await;
    assert_eq!(r.status, 400, "{}", r.body);
    assert!(
        error(&r).starts_with("no model resolved for boxonly on node other"),
        "{}",
        r.body
    );
    assert_eq!(posts(&fakes), before);

    // Explicit placement with no port: one is picked, not `null`.
    let r = spawn(json!({"profile": "chat", "node_id": "box", "gpus": [1]})).await;
    assert_eq!(r.status, 201, "{}", r.body);
    let sent = last_sent(boxa);
    assert_eq!(
        (
            sent["gpus"].clone(),
            sent["port"].clone(),
            sent["model"].clone()
        ),
        (json!([1]), json!(18080), json!("/models/m7.gguf"))
    );
    let r = spawn(json!({"profile": "voice", "node_id": "box", "gpus": [0]})).await;
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(last_sent(boxa)["port"], json!(18093));
    // A port given is sent as is.
    let r = spawn(json!({"profile": "chat", "node_id": "box", "gpus": [0], "port": 19999})).await;
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(last_sent(boxa)["port"], json!(19999));

    // Operator state and liveness: draining, disabled or stale is a 503.
    let before = posts(&fakes);
    for (sql, word) in [
        (
            "update nodes set state = 'draining' where node_id = 'other'",
            "is draining",
        ),
        (
            "update nodes set state = 'disabled' where node_id = 'other'",
            "is disabled",
        ),
        (
            "update nodes set state = 'active', last_seen_at = datetime('now', '-1 hour') \
             where node_id = 'other'",
            "is stale",
        ),
    ] {
        exec(&cp, sql);
        for body in [
            json!({"profile": "chat", "node_id": "other", "gpus": [0]}),
            json!({"profile": "chat", "node_id": "other"}),
        ] {
            let r = spawn(body).await;
            assert_eq!(r.status, 503, "{}", r.body);
            assert!(
                error(&r).starts_with(&format!("node other {word}")),
                "{}",
                r.body
            );
        }
    }
    assert_eq!(posts(&fakes), before);

    // #27: a pinned sharing profile joins the shared server on its pinned
    // GPUs (the port picked as for any join) ...
    let probes = boxa.count("GET", "/services");
    let r = spawn(json!({"profile": "shared-pinned"})).await;
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(
        (
            r.json()["node_id"].clone(),
            r.json()["placed_by"].clone(),
            r.json()["gpus"].clone()
        ),
        (json!("box"), json!("pin"), json!([1]))
    );
    assert!(boxa.count("GET", "/services") > probes);
    let sent = last_sent(boxa);
    assert_eq!(
        (
            sent["gpus"].clone(),
            sent["model"].clone(),
            sent["port"].clone()
        ),
        (json!([1]), json!("/models/m7.gguf"), json!(18400))
    );
    // ... and spawns its own (the pin's port, here none) when none is
    // joinable on its pin.
    let r = spawn(json!({"profile": "shared-lonely"})).await;
    assert_eq!(r.status, 201, "{}", r.body);
    let sent = last_sent(boxa);
    assert_eq!(
        (sent["gpus"].clone(), sent["port"].clone()),
        (json!([0]), Value::Null)
    );
}

#[tokio::test]
async fn profile_delete_names_each_busy_node_once_c84() {
    let cp = start_cp(AuthConfig::default()).await;
    let mut fakes = Vec::new();
    // `box` runs two live `chat` services (and a dead one), `other` one.
    for (node, listing) in [
        (
            "box",
            json!([{"id": "a", "profile": "chat", "alive": true, "port": 18080},
                   {"id": "b", "profile": "chat", "alive": true, "port": 18081},
                   {"id": "c", "profile": "chat", "alive": false, "port": 18082}]),
        ),
        (
            "other",
            json!([{"id": "d", "profile": "chat", "alive": true, "port": 18080}]),
        ),
    ] {
        let fake = Fake::start().await;
        fake.set("GET /services", 200, listing.to_string());
        assert_eq!(register(&cp, node, &fake.url()).await.status, 200);
        fakes.push(fake);
    }
    exec(
        &cp,
        "update nodes set registered_at = '2000-01-01' where node_id = 'box'",
    );
    create_profile(
        &cp,
        "chat",
        json!({"binary": "llama-server", "default_port": 18080, "model_alias": "m7"}),
    )
    .await;
    let r = call(cp.port, "DELETE", "/api/profiles/chat", &[], "").await;
    assert_eq!(r.status, 409, "{}", r.body);
    let error = r.json()["error"].as_str().unwrap().to_owned();
    let listed = error
        .strip_prefix("profile 'chat' has live services on: ")
        .and_then(|rest| rest.strip_suffix(". Stop them first."))
        .unwrap_or_else(|| panic!("{error}"));
    let mut nodes: Vec<&str> = listed.split(", ").collect();
    nodes.sort_unstable();
    assert_eq!(nodes, ["box", "other"], "{error}");
    assert_eq!(r.json().as_object().unwrap().len(), 1, "{}", r.body);

    // One node with two live services: listed once.
    fakes[1].set("GET /services", 200, "[]");
    let r = call(cp.port, "DELETE", "/api/profiles/chat", &[], "").await;
    assert_eq!(r.status, 409, "{}", r.body);
    assert_eq!(
        r.json(),
        json!({"error": "profile 'chat' has live services on: box. Stop them first."})
    );
    // Nothing live: deleted.
    fakes[0].set("GET /services", 200, "[]");
    let r = call(cp.port, "DELETE", "/api/profiles/chat", &[], "").await;
    assert_eq!(r.status, 204, "{}", r.body);
}

/// A minimal GGUF v3 header (llama, 32 layers, 32 heads, 8 KV heads, 4096
/// wide), as cp_parity.py's `write_tiny_gguf`.
fn tiny_gguf_c84(path: &std::path::Path) {
    fn s(out: &mut Vec<u8>, text: &str) {
        out.extend((text.len() as u64).to_le_bytes());
        out.extend(text.as_bytes());
    }
    let mut out = b"GGUF".to_vec();
    out.extend(3u32.to_le_bytes());
    out.extend(0u64.to_le_bytes());
    out.extend(5u64.to_le_bytes());
    s(&mut out, "general.architecture");
    out.extend(8u32.to_le_bytes());
    s(&mut out, "llama");
    for (key, value) in [
        ("llama.block_count", 32u32),
        ("llama.attention.head_count", 32),
        ("llama.attention.head_count_kv", 8),
        ("llama.embedding_length", 4096),
    ] {
        s(&mut out, key);
        out.extend(4u32.to_le_bytes());
        out.extend(value.to_le_bytes());
    }
    std::fs::write(path, out).unwrap();
}

#[tokio::test]
async fn preview_resolves_aliases_and_default_model_profiles_c84() {
    let cp = start_cp(AuthConfig::default()).await;
    let agent = Fake::start().await;
    agent.set("GET /services", 200, "[]");
    agent.set("/port_check", 200, r#"{"available":true}"#);
    agent.set("POST /services", 201, r#"{"id":"svc-new","port":18300}"#);
    let r = post(
        cp.port,
        "/register",
        &json!({"node_id": "box", "hostname": "box", "agent_url": agent.url(),
                "hardware": {"gpus": [{"index": 0, "total_mb": 24000, "free_mb": 20000}],
                             "ram_free_mb": 64000},
                "models": [{"alias": "m7", "path": "/models/m7.gguf", "size_mb": 5000,
                            "architecture": "llama", "n_layers": 32, "n_heads": 32,
                            "n_kv_heads": 8, "embedding_length": 4096}]}),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let tiny = cp._scratch.0.join("tiny.gguf");
    tiny_gguf_c84(&tiny);
    let tiny = tiny.to_str().unwrap().to_owned();
    let llama = |extra: Value| {
        let mut p = json!({"binary": "llama-server", "intent": {"gpu_layers": 99},
                           "context": 8192, "kv_type": "q8_0", "default_port": 18300});
        p.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        p
    };
    for (name, profile) in [
        ("chat", llama(json!({"model_alias": "m7"}))),
        ("gguf", llama(json!({"default_model": tiny}))),
        (
            "gguf-huge",
            llama(json!({"default_model": tiny, "context": 100_000_000})),
        ),
        (
            "dflt",
            llama(json!({"default_model": "/fixed/missing.gguf"})),
        ),
        ("noalias", llama(json!({}))),
    ] {
        create_profile(&cp, name, profile).await;
    }
    let r = call(
        cp.port,
        "PUT",
        "/api/profile-aliases",
        &[],
        r#"{"alias_name":"lily","target_profile":"chat"}"#,
    )
    .await;
    assert!(r.status < 300, "{}", r.body);
    let r = call(
        cp.port,
        "PUT",
        "/api/profile-aliases",
        &[],
        r#"{"alias_name":"tinyalias","target_profile":"gguf"}"#,
    )
    .await;
    assert!(r.status < 300, "{}", r.body);
    let preview = |body: Value| async move { post(cp.port, "/api/placement_preview", &body).await };

    // An alias previews exactly as its target does.
    for (alias, target) in [("lily", "chat"), ("tinyalias", "gguf")] {
        let via_alias = preview(json!({"profile_name": alias})).await;
        let direct = preview(json!({"profile_name": target})).await;
        assert_eq!(via_alias.status, 200, "{alias}: {}", via_alias.body);
        assert_eq!(via_alias.json(), direct.json(), "{alias}");
        assert_eq!(via_alias.json()["ok"], true, "{}", via_alias.body);
    }
    // ... including the device override.
    let v = preview(json!({"profile_name": "lily", "device": "cpu"}))
        .await
        .json();
    assert_eq!(
        (v["ok"].clone(), v["cpu_only"].clone()),
        (json!(true), json!(true))
    );
    // Unknown names still 404, naming what was asked for.
    let r = preview(json!({"profile_name": "ghost"})).await;
    assert_eq!(r.status, 404);
    assert_eq!(
        r.json(),
        json!({"ok": false, "reason": "no profile named ghost"})
    );
    // An alias whose target is gone is a 404 too.
    exec(&cp, "delete from profiles where name = 'chat'");
    let r = preview(json!({"profile_name": "lily"})).await;
    assert_eq!(r.status, 404);
    assert_eq!(
        r.json(),
        json!({"ok": false, "reason": "no profile named lily"})
    );

    // A default_model-only profile is placed as spawn places it.
    let v = preview(json!({"profile_name": "gguf"})).await.json();
    assert_eq!(
        (
            v["ok"].clone(),
            v["node_id"].clone(),
            v["gpu_indices"].clone(),
            v["cpu_only"].clone(),
            v["model_path"].clone(),
            v["free_mb_on_picked_gpus"].as_f64(),
        ),
        (
            json!(true),
            json!("box"),
            json!([0]),
            json!(false),
            json!(tiny),
            Some(20000.0)
        ),
        "{v}"
    );
    let est = v["est_mb"].as_f64().unwrap();
    assert!(est > 0.0, "{v}");
    let v = preview(json!({"profile_name": "gguf", "device": "cpu"}))
        .await
        .json();
    assert_eq!(
        (
            v["ok"].clone(),
            v["cpu_only"].clone(),
            v["gpu_indices"].clone(),
            v["model_path"].clone()
        ),
        (json!(true), json!(true), json!([]), json!(tiny)),
        "{v}"
    );
    // ... and the spawn lands where the preview said.
    let r = post(cp.port, "/services", &json!({"profile": "gguf"})).await;
    assert!(r.status < 300, "{}", r.body);
    let sent: Value = serde_json::from_str(&agent.seen("/services").last().unwrap().1).unwrap();
    assert_eq!(
        (sent["gpus"].clone(), sent["model"].clone()),
        (json!([0]), json!(tiny)),
        "{sent}"
    );
    // Too big for the card: ok:false with the estimate.
    let v = preview(json!({"profile_name": "gguf-huge"})).await.json();
    assert_eq!(v["ok"], false, "{v}");
    assert!(v["est_mb"].as_f64().unwrap() > 20000.0, "{v}");
    assert!(
        v["reason"]
            .as_str()
            .unwrap()
            .starts_with("no node has free VRAM"),
        "{v}"
    );
    // An unreadable default_model: spawn's reason, as ok:false.
    let spawn = post(cp.port, "/services", &json!({"profile": "dflt"})).await;
    assert_eq!(spawn.status, 422, "{}", spawn.body);
    let r = preview(json!({"profile_name": "dflt"})).await;
    assert_eq!(r.status, 200);
    assert_eq!(
        r.json(),
        json!({"ok": false, "reason": spawn.json()["error"].clone()})
    );
    // Neither model_alias nor default_model.
    let r = preview(json!({"profile_name": "noalias"})).await;
    assert_eq!(r.status, 200);
    assert_eq!(
        r.json(),
        json!({"ok": false, "reason": "no model resolved for noalias (profile has no model_alias \
                                       and no default_model)"})
    );
}

/// C85 (#32): names are validated when a profile or alias is written; v0.9.7
/// stores any name.
#[tokio::test]
async fn profile_and_alias_names_are_validated_on_write() {
    let cp = start_cp(AuthConfig::default()).await;
    create_profile(&cp, "chat", json!({"binary": "llama-server"})).await;
    let long_ok = "é".repeat(128);
    let too_long = "é".repeat(129);
    let invalid = [
        ("", "must not be empty"),
        (" chat", "must not start or end with whitespace"),
        ("chat ", "must not start or end with whitespace"),
        ("chat\t", "must not start or end with whitespace"),
        (
            "a/b",
            "must not contain '/', '?', '#' or control characters",
        ),
        (
            "a?b",
            "must not contain '/', '?', '#' or control characters",
        ),
        (
            "a#b",
            "must not contain '/', '?', '#' or control characters",
        ),
        (
            "a\u{1}b",
            "must not contain '/', '?', '#' or control characters",
        ),
        (
            "a\u{7f}b",
            "must not contain '/', '?', '#' or control characters",
        ),
        (
            "a\u{85}b",
            "must not contain '/', '?', '#' or control characters",
        ),
        (too_long.as_str(), "must be at most 128 characters"),
    ];
    for (name, why) in invalid {
        let r = post(
            cp.port,
            "/api/profiles",
            &json!({"name": name, "profile": {"binary": "piper"}}),
        )
        .await;
        if name.is_empty() {
            assert_eq!(
                (r.status, r.json()),
                (400, json!({"error": "profile name must not be empty"})),
                "{name:?}"
            );
        } else {
            assert_eq!(
                (r.status, r.json()),
                (400, json!({"error": format!("profile name {why}")})),
                "{name:?}"
            );
        }
        if !name.is_empty() {
            let r = call(
                cp.port,
                "PUT",
                "/api/profile-aliases",
                &[],
                &json!({"alias_name": name, "target_profile": "chat"}).to_string(),
            )
            .await;
            assert_eq!(
                (r.status, r.json()),
                (400, json!({"error": format!("alias name {why}")})),
                "{name:?}"
            );
        }
    }
    // An empty alias name keeps the release's "required" 400.
    let r = call(
        cp.port,
        "PUT",
        "/api/profile-aliases",
        &[],
        r#"{"alias_name":"","target_profile":"chat"}"#,
    )
    .await;
    assert_eq!(
        (r.status, r.json()),
        (
            400,
            json!({"error": "alias_name + target_profile required"})
        )
    );
    // Updating through a path that names an invalid profile (a `#...`
    // fragment never reaches a name: the request target drops it).
    for path in ["/api/profiles/a/b", "/api/profiles/a/b?x=1"] {
        let r = call(cp.port, "PUT", path, &[], r#"{"binary":"piper"}"#).await;
        assert_eq!(
            (r.status, r.json()),
            (
                400,
                json!({"error": "profile name must not contain '/', '?', '#' or control characters"})
            ),
            "{path}"
        );
    }
    // Nothing invalid was stored.
    let count = |sql: &str| -> i64 { cp.app.db().query_row(sql, [], |r| r.get(0)).unwrap() };
    assert_eq!(
        count("select count(*) from profiles where name not glob '[a-z]*' or name like '% '"),
        0
    );
    assert_eq!(count("select count(*) from profile_aliases"), 0);

    // Boundaries: 128 characters (256 bytes) and inner spaces are fine.
    for name in [long_ok.as_str(), "two words", "x"] {
        create_profile(&cp, name, json!({"binary": "piper"})).await;
        let r = call(
            cp.port,
            "PUT",
            "/api/profile-aliases",
            &[],
            &json!({"alias_name": format!("{name}-a"), "target_profile": name}).to_string(),
        )
        .await;
        // `long_ok-a` is 130 characters.
        if name == long_ok {
            assert_eq!(r.status, 400, "{}", r.body);
        } else {
            assert_eq!(r.status, 200, "{}", r.body);
        }
    }
    let r = call(
        cp.port,
        "PUT",
        "/api/profiles/x",
        &[],
        r#"{"binary":"piper"}"#,
    )
    .await;
    assert_eq!(
        (r.status, r.json()),
        (200, json!({"name": "x", "version": 2}))
    );
}

/// C85 (#32): rows a release CP stored under names that are now invalid
/// stay listable, gettable, usable and deletable.
#[tokio::test]
async fn legacy_invalid_names_stay_readable_and_deletable() {
    let cp = start_cp(AuthConfig::default()).await;
    exec(
        &cp,
        r#"insert into profiles (name, profile_json, version, created_at, updated_at) values
           ('a/b', '{"binary":"piper"}', 1, 'x', 'x'),
           ('x#y', '{"binary":"piper"}', 1, 'x', 'x'),
           ('legacy ', '{"binary":"piper"}', 3, 'x', 'x'),
           ('', '{"binary":"piper"}', 1, 'x', 'x');
           insert into profile_aliases values ('old/alias', 'a/b', 'x', 'x');
           insert into profile_aliases values (' spaced', 'legacy ', 'x', 'x');"#,
    );
    let r = get(cp.port, "/api/profiles").await;
    assert_eq!(r.status, 200);
    let listed = r.json();
    for name in ["a/b", "x#y", "legacy ", ""] {
        assert_eq!(listed[name]["__name"], json!(name), "{}", r.body);
    }
    let r = get(cp.port, "/api/profile-aliases").await;
    let aliases: Vec<Value> = r
        .json()
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["alias_name"].clone())
        .collect();
    assert_eq!(aliases, [json!(" spaced"), json!("old/alias")]);
    let r = get(cp.port, "/api/profiles/a/b").await;
    assert_eq!(
        (r.status, r.json()),
        (
            200,
            json!({"binary": "piper", "__name": "a/b", "__version": 1})
        )
    );
    // Use: placement reads the legacy profile, and a valid alias may
    // point at it.
    let r = post(
        cp.port,
        "/api/placement_preview",
        &json!({"profile_name": "legacy "}),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(!r.body.contains("no such profile"), "{}", r.body);
    let r = call(
        cp.port,
        "PUT",
        "/api/profile-aliases",
        &[],
        r#"{"alias_name":"fresh","target_profile":"legacy "}"#,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    // Writing under a legacy name is refused like any other invalid name.
    let r = call(
        cp.port,
        "PUT",
        "/api/profiles/a/b",
        &[],
        r#"{"binary":"piper"}"#,
    )
    .await;
    assert_eq!(r.status, 400, "{}", r.body);
    // Delete: the alias pointing at the legacy profile blocks it (409), then
    // both go.
    let r = call(cp.port, "DELETE", "/api/profiles/a/b", &[], "").await;
    assert_eq!(
        (r.status, r.json()),
        (
            409,
            json!({"error": "profile 'a/b' is the target of aliases: old/alias. \
                             Delete or re-point them first."})
        )
    );
    let r = call(cp.port, "DELETE", "/api/profile-aliases/old/alias", &[], "").await;
    assert_eq!((r.status, r.body.as_str()), (204, ""));
    let r = call(cp.port, "DELETE", "/api/profiles/a/b", &[], "").await;
    assert_eq!((r.status, r.body.as_str()), (204, ""));
    let r = get(cp.port, "/api/profiles/a/b").await;
    assert_eq!(r.status, 404);
    let left: Vec<String> = {
        let db = cp.app.db();
        let mut s = db
            .prepare("select name from profiles where name in ('a/b', 'legacy ', '') order by name")
            .unwrap();
        s.query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(left, ["", "legacy "]);
}

/// C85 (#32): deleting a missing alias is a 404, a profile still targeted
/// by aliases is not deleted (409 naming them), and a profile may not take
/// an alias's name (409). An alias may still not take a profile's name
/// (422, as in v0.9.7).
#[tokio::test]
async fn alias_delete_404_and_profile_alias_collisions_409() {
    let cp = start_cp(AuthConfig::default()).await;
    create_profile(&cp, "chat", json!({"binary": "llama-server"})).await;
    for alias in ["zed", "lily"] {
        let r = call(
            cp.port,
            "PUT",
            "/api/profile-aliases",
            &[],
            &json!({"alias_name": alias, "target_profile": "chat"}).to_string(),
        )
        .await;
        assert_eq!(r.status, 200, "{}", r.body);
    }
    let r = call(cp.port, "DELETE", "/api/profile-aliases/ghost", &[], "").await;
    assert_eq!(
        (r.status, r.json()),
        (404, json!({"error": "no such alias: ghost"}))
    );
    let r = call(cp.port, "DELETE", "/api/profile-aliases/ghost?x=1", &[], "").await;
    assert_eq!(
        (r.status, r.json()),
        (404, json!({"error": "no such alias: ghost"}))
    );

    let r = post(
        cp.port,
        "/api/profiles",
        &json!({"name": "lily", "profile": {"binary": "piper"}}),
    )
    .await;
    assert_eq!(
        (r.status, r.json()),
        (
            409,
            json!({"error": "'lily' is already an alias; delete the alias or pick another profile name"})
        )
    );
    let r = call(
        cp.port,
        "PUT",
        "/api/profile-aliases",
        &[],
        r#"{"alias_name":"chat2","target_profile":"chat"}"#,
    )
    .await;
    assert_eq!(r.status, 200);
    create_profile(&cp, "other", json!({"binary": "piper"})).await;
    let r = call(
        cp.port,
        "PUT",
        "/api/profile-aliases",
        &[],
        r#"{"alias_name":"other","target_profile":"chat"}"#,
    )
    .await;
    assert_eq!(
        (r.status, r.json()),
        (
            422,
            json!({"error": "alias 'other' shadows an existing profile name"})
        )
    );

    let r = call(cp.port, "DELETE", "/api/profiles/chat", &[], "").await;
    assert_eq!(
        (r.status, r.json()),
        (
            409,
            json!({"error": "profile 'chat' is the target of aliases: chat2, lily, zed. \
                             Delete or re-point them first."})
        )
    );
    assert_eq!(get(cp.port, "/api/profiles/chat").await.status, 200);
    // Re-pointing two and deleting one frees it.
    for alias in ["zed", "lily"] {
        let r = call(
            cp.port,
            "PUT",
            "/api/profile-aliases",
            &[],
            &json!({"alias_name": alias, "target_profile": "other"}).to_string(),
        )
        .await;
        assert_eq!(r.status, 200, "{}", r.body);
    }
    let r = call(cp.port, "DELETE", "/api/profile-aliases/chat2", &[], "").await;
    assert_eq!(r.status, 204);
    let r = call(cp.port, "DELETE", "/api/profiles/chat", &[], "").await;
    assert_eq!((r.status, r.body.as_str()), (204, ""));
    // Once the alias is gone its name is free for a profile.
    let r = call(cp.port, "DELETE", "/api/profile-aliases/lily", &[], "").await;
    assert_eq!(r.status, 204);
    create_profile(&cp, "lily", json!({"binary": "piper"})).await;
}

#[tokio::test]
async fn unpinned_catalog_placement_ignores_heartbeat_order_and_matches_the_preview_c89() {
    // Two nodes that both fit an unpinned catalog profile. v0.9.7 takes the
    // first fitting node in node_models rowid order, which every heartbeat
    // rewrites; the Rust CP ranks nodes by registered_at then node_id, the same for spawn and
    // the preview (C89, #70).
    let cp = start_cp(AuthConfig::default()).await;
    let mut fakes = std::collections::BTreeMap::new();
    for node in ["b", "a"] {
        let fake = Fake::start().await;
        fake.set("GET /services", 200, "[]");
        fake.set("/port_check", 200, r#"{"available":true}"#);
        fake.set("POST /services", 201, r#"{"id":"svc-new"}"#);
        fakes.insert(node, fake);
    }
    let (cp, fakes) = (&cp, &fakes);
    let heartbeat = |node: &'static str, free_mb: i64| {
        let url = fakes[node].url();
        async move {
            let r = post(
                cp.port,
                "/register",
                &json!({"node_id": node, "hostname": node, "agent_url": url,
                        "hardware": {"gpus": [{"index": 0, "total_mb": 24000, "free_mb": free_mb}]},
                        "models": [{"alias": "m7", "path": format!("/{node}/m7.gguf"),
                                    "size_mb": 5000}]}),
            )
            .await;
            assert_eq!(r.status, 200, "{}", r.body);
        }
    };
    let rowid_order = || -> Vec<String> {
        cp.app
            .db()
            .prepare("select node_id from node_models where alias = 'm7' order by rowid")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    create_profile(
        cp,
        "chat",
        json!({"binary": "llama-server", "intent": {"context": 8192, "gpu_layers": 99},
               "context": 8192, "kv_type": "f16", "default_port": 18080, "model_alias": "m7"}),
    )
    .await;
    // Spawn and preview pick the same node; the spawn reaches that agent.
    let check = |want: &'static str| async move {
        let posts = |node: &str| fakes[node].count("POST", "/services");
        let preview = post(
            cp.port,
            "/api/placement_preview",
            &json!({"profile_name": "chat"}),
        )
        .await;
        assert_eq!(preview.status, 200, "{}", preview.body);
        assert_eq!(preview.json()["ok"], json!(true), "{}", preview.body);
        assert_eq!(preview.json()["node_id"], json!(want), "{}", preview.body);
        let before = (posts("a"), posts("b"));
        let r = post(cp.port, "/services", &json!({"profile": "chat"})).await;
        assert_eq!(r.status, 201, "{}", r.body);
        assert_eq!(r.json()["node_id"], json!(want), "{}", r.body);
        assert_eq!(r.json()["node_id"], preview.json()["node_id"]);
        let after = (posts("a"), posts("b"));
        let expected = if want == "a" {
            (before.0 + 1, before.1)
        } else {
            (before.0, before.1 + 1)
        };
        assert_eq!(after, expected);
        let sent: Value =
            serde_json::from_str(&fakes[want].seen("/services").last().unwrap().1).unwrap();
        assert_eq!(sent["model"], json!(format!("/{want}/m7.gguf")), "{sent}");
    };
    // b's rows are written first (rowid order b, a), but a registered
    // first (registered_at, 1 s resolution, pinned here). Both fit; a is
    // chosen, where v0.9.7 would take b.
    heartbeat("b", 20000).await;
    heartbeat("a", 20000).await;
    exec(
        cp,
        "update nodes set registered_at = '2026-01-01 00:00:00' where node_id = 'a'; \
         update nodes set registered_at = '2026-01-02 00:00:00' where node_id = 'b';",
    );
    assert_eq!(rowid_order(), ["b", "a"]);
    check("a").await;
    // Heartbeats in the other phase flip the rowid order, not the choice.
    heartbeat("b", 20000).await;
    assert_eq!(rowid_order(), ["a", "b"]);
    check("a").await;
    heartbeat("a", 20000).await;
    assert_eq!(rowid_order(), ["b", "a"]);
    check("a").await;
    // Only b fits: both pick b, in either rowid order.
    heartbeat("a", 1000).await;
    assert_eq!(rowid_order(), ["b", "a"]);
    check("b").await;
    heartbeat("b", 20000).await;
    assert_eq!(rowid_order(), ["a", "b"]);
    check("b").await;
    // Heartbeats never move registered_at.
    heartbeat("a", 20000).await;
    heartbeat("b", 20000).await;
    let registered: Vec<String> = cp
        .app
        .db()
        .prepare("select registered_at from nodes order by node_id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(registered, ["2026-01-01 00:00:00", "2026-01-02 00:00:00"]);
    check("a").await;
    // b registered first: b, in either rowid order.
    exec(
        cp,
        "update nodes set registered_at = '2025-12-31 00:00:00' where node_id = 'b';",
    );
    assert_eq!(rowid_order(), ["a", "b"]);
    check("b").await;
    heartbeat("a", 20000).await;
    assert_eq!(rowid_order(), ["b", "a"]);
    check("b").await;
}

#[tokio::test]
async fn autospawn_and_preview_explain_vram_and_unavailable_nodes() {
    let cp = start_cp(AuthConfig::default()).await;

    // Live node `sabre` with 26739 MB free holding `inkling-2-mini` (full
    // architecture metadata so KV cache is counted at 262144 ctx).
    let sabre = Fake::start().await;
    sabre.set("GET /services", 200, "[]");
    let r = post(
        cp.port,
        "/register",
        &json!({
            "node_id": "sabre",
            "hostname": "sabre",
            "agent_url": sabre.url(),
            "hardware": {"gpus": [{"index": 0, "free_mb": 26739, "total_mb": 49140}]},
            "models": [
                {
                    "alias": "inkling-2-mini",
                    "path": "/models/inkling-2-mini",
                    "size_mb": 4200,
                    "architecture": "sabrewing:inkling2",
                    "n_layers": 24,
                    "n_heads": 16,
                    "n_kv_heads": 8,
                    "embedding_length": 2048
                },
                {
                    "alias": "mixed",
                    "path": "/models/mixed.gguf",
                    "size_mb": 30000
                }
            ]
        }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);

    // Draining node `drain` holding `drain-only` and `mixed`.
    let drain = Fake::start().await;
    drain.set("GET /services", 200, "[]");
    let r = post(
        cp.port,
        "/register",
        &json!({
            "node_id": "drain",
            "hostname": "drain",
            "agent_url": drain.url(),
            "hardware": {"gpus": [{"index": 0, "free_mb": 48000, "total_mb": 48000}]},
            "models": [
                {"alias": "drain-only", "path": "/models/drain.gguf", "size_mb": 1000},
                {"alias": "mixed", "path": "/models/mixed.gguf", "size_mb": 30000}
            ]
        }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    exec(
        &cp,
        "update nodes set state = 'draining' where node_id = 'drain'",
    );

    // Stale node `old` holding `stale-only`.
    let old = Fake::start().await;
    let r = post(
        cp.port,
        "/register",
        &json!({
            "node_id": "old",
            "hostname": "old",
            "agent_url": old.url(),
            "hardware": {"gpus": [{"index": 0, "free_mb": 48000, "total_mb": 48000}]},
            "models": [{"alias": "stale-only", "path": "/models/old.gguf", "size_mb": 1000}]
        }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    exec(
        &cp,
        "update nodes set last_seen_at = datetime('now', '-1 hour') where node_id = 'old'",
    );

    for (name, profile) in [
        (
            "inkling2-mini",
            json!({"binary": "sabrewing", "context": 262144, "kv_type": "f16",
                   "default_port": 18080, "model_alias": "inkling-2-mini"}),
        ),
        (
            "mixed-prof",
            json!({"binary": "llama-server", "context": 8192, "kv_type": "q8_0",
                   "default_port": 18080, "model_alias": "mixed"}),
        ),
        (
            "drain-prof",
            json!({"binary": "llama-server", "context": 8192, "kv_type": "q8_0",
                   "default_port": 18080, "model_alias": "drain-only"}),
        ),
        (
            "stale-prof",
            json!({"binary": "llama-server", "context": 8192, "kv_type": "q8_0",
                   "default_port": 18080, "model_alias": "stale-only"}),
        ),
        (
            "missing-prof",
            json!({"binary": "llama-server", "context": 8192, "kv_type": "q8_0",
                   "default_port": 18080, "model_alias": "truly-missing"}),
        ),
        (
            "nomodel-prof",
            json!({"binary": "llama-server", "context": 8192, "kv_type": "q8_0",
                   "default_port": 18080}),
        ),
    ] {
        create_profile(&cp, name, profile).await;
    }

    // 1. Auto-spawn when alias IS on a live node but free VRAM is short:
    //    503 naming VRAM needed (with 10% headroom) and sabre's free MB,
    //    NOT falsely claiming "not in any node's catalog" or suggesting distribute.
    let r = call(
        cp.port,
        "POST",
        "/v1/llama/inkling2-mini/v1/chat/completions",
        &[],
        "{}",
    )
    .await;
    assert_eq!(r.status, 503, "{}", r.body);
    let v = r.json();
    let msg = v["error"].as_str().unwrap();
    assert!(
        msg.starts_with(
            "auto-spawn declined: no GPU has enough free VRAM for inkling2-mini (alias 'inkling-2-mini') at context 262144:"
        ),
        "{v}"
    );
    assert!(msg.contains("10% headroom"), "{v}");
    assert!(msg.contains("sabre (26739 MB free)"), "{v}");
    assert!(!msg.contains("not in any node's catalog"), "{v}");
    assert!(v.get("hint").is_none(), "{v}");
    assert!(v.get("known_sources").is_none(), "{v}");
    assert_eq!(v["alias"], json!("inkling-2-mini"));
    assert_eq!(v["context"], json!(262144));
    assert!(
        v["required_mb"].as_i64().unwrap() > v["est_mb"].as_i64().unwrap(),
        "{v}"
    );
    assert_eq!(
        v["candidates"],
        json!([{"node_id": "sabre", "total_free_mb": 26739, "gpu_count": 1}])
    );

    // 2. Auto-spawn when alias is on a live node (too little VRAM) AND a draining node:
    //    reports VRAM on sabre and notes skipped unavailable node drain.
    let r = call(cp.port, "POST", "/v1/llama/mixed-prof/x", &[], "{}").await;
    assert_eq!(r.status, 503, "{}", r.body);
    let v = r.json();
    let msg = v["error"].as_str().unwrap();
    assert!(msg.contains("sabre (26739 MB free)"), "{v}");
    assert!(
        msg.contains("skipped unavailable node(s): drain (draining)"),
        "{v}"
    );
    assert_eq!(
        v["unavailable_nodes"],
        json!([{"node_id": "drain", "reason": "draining"}])
    );

    // 3. Auto-spawn when alias is ONLY on a draining or stale node:
    //    503 naming the unavailable node and its reason, not "not in any node's catalog".
    for (profile, node, reason) in [
        ("drain-prof", "drain", "draining"),
        ("stale-prof", "old", "stale"),
    ] {
        let r = call(
            cp.port,
            "POST",
            &format!("/v1/llama/{profile}/x"),
            &[],
            "{}",
        )
        .await;
        assert_eq!(r.status, 503, "{profile}: {}", r.body);
        let v = r.json();
        let msg = v["error"].as_str().unwrap();
        assert!(msg.contains(&format!("{node} ({reason})")), "{v}");
        assert!(!msg.contains("not in any node's catalog"), "{v}");
        assert!(v.get("hint").is_none(), "{v}");
        assert_eq!(
            v["unavailable_nodes"],
            json!([{"node_id": node, "reason": reason}])
        );

        // Placement preview reports the same unavailable-node reason (not "no node has free VRAM").
        let pr = post(
            cp.port,
            "/api/placement_preview",
            &json!({"profile_name": profile}),
        )
        .await;
        assert_eq!(pr.status, 200, "{profile}: {}", pr.body);
        let pv = pr.json();
        assert_eq!(pv["ok"], json!(false), "{pv}");
        assert!(
            pv["reason"]
                .as_str()
                .unwrap()
                .contains(&format!("{node} ({reason})")),
            "{pv}"
        );
        assert!(
            !pv["reason"].as_str().unwrap().contains("free VRAM"),
            "{pv}"
        );
    }

    // 4. Truly missing alias still returns the distribute hint + known_sources.
    let r = call(cp.port, "POST", "/v1/llama/missing-prof/x", &[], "{}").await;
    assert_eq!(r.status, 503, "{}", r.body);
    let v = r.json();
    assert!(
        v["error"]
            .as_str()
            .unwrap()
            .contains("alias 'truly-missing' not in any node's catalog"),
        "{v}"
    );
    assert!(
        v["hint"]
            .as_str()
            .unwrap()
            .starts_with("POST /models/distribute"),
        "{v}"
    );

    // 5. Profile with neither model_alias nor default_model says so directly (no '<none>').
    let r = call(cp.port, "POST", "/v1/llama/nomodel-prof/x", &[], "{}").await;
    assert_eq!(r.status, 503, "{}", r.body);
    let v = r.json();
    assert!(
        v["error"]
            .as_str()
            .unwrap()
            .contains("profile has no model_alias and no default_model"),
        "{v}"
    );
}

#[tokio::test]
async fn cpu_first_class_placement_ram_checks_and_auto_adapt() {
    let cp = start_cp(AuthConfig::default()).await;

    // Register GPU box FIRST with lots of RAM, then two dedicated CPU boxes.
    let gpu_box = Fake::start().await;
    gpu_box.set("GET /services", 200, "[]");
    gpu_box.set("POST /ports/check", 200, r#"{"available": true}"#);
    gpu_box.set(
        "POST /services",
        200,
        r#"{"id":"svc-gpu","port":18080,"status":"starting"}"#,
    );
    let r = post(
        cp.port,
        "/register",
        &json!({
            "node_id": "gpu-box",
            "hostname": "gpu-box",
            "role": "gpu",
            "agent_url": gpu_box.url(),
            "hardware": {
                "cpu_cores": 32,
                "ram_total_mb": 196608,
                "ram_free_mb": 128000,
                "gpus": [{"index": 0, "free_mb": 24000, "total_mb": 24000}]
            },
            "models": [
                {"alias": "chat-7b", "path": "/models/chat-7b.gguf", "size_mb": 5000}
            ]
        }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);

    let cpu_small = Fake::start().await;
    cpu_small.set("GET /services", 200, "[]");
    cpu_small.set("POST /ports/check", 200, r#"{"available": true}"#);
    let r = post(
        cp.port,
        "/register",
        &json!({
            "node_id": "cpu-small",
            "hostname": "cpu-small",
            "role": "cpu",
            "agent_url": cpu_small.url(),
            "hardware": {
                "cpu_cores": 8,
                "ram_total_mb": 32768,
                "ram_free_mb": 16000,
                "gpus": []
            },
            "models": [
                {"alias": "chat-7b", "path": "/models/chat-7b.gguf", "size_mb": 5000},
                {"alias": "huge-70b", "path": "/models/huge-70b.gguf", "size_mb": 90000}
            ]
        }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);

    let cpu_big = Fake::start().await;
    cpu_big.set("GET /services", 200, "[]");
    cpu_big.set("POST /ports/check", 200, r#"{"available": true}"#);
    cpu_big.set(
        "POST /services",
        200,
        r#"{"id":"svc-cpu","port":18080,"status":"starting"}"#,
    );
    let r = post(
        cp.port,
        "/register",
        &json!({
            "node_id": "cpu-big",
            "hostname": "cpu-big",
            "role": "cpu",
            "agent_url": cpu_big.url(),
            "hardware": {
                "cpu_cores": 32,
                "ram_total_mb": 131072,
                "ram_free_mb": 64000,
                "gpus": []
            },
            "models": [
                {"alias": "chat-7b", "path": "/models/chat-7b.gguf", "size_mb": 5000},
                {"alias": "huge-70b", "path": "/models/huge-70b.gguf", "size_mb": 90000}
            ]
        }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);

    create_profile(
        &cp,
        "cpu-chat",
        json!({
            "binary": "llama-server",
            "context": 8192,
            "kv_type": "q8_0",
            "default_port": 18080,
            "default_device": "cpu",
            "model_alias": "chat-7b",
            "intent": {"gpu_layers": 0, "threads": 16}
        }),
    )
    .await;
    create_profile(
        &cp,
        "cpu-huge",
        json!({
            "binary": "llama-server",
            "context": 8192,
            "kv_type": "q8_0",
            "default_port": 18080,
            "default_device": "cpu",
            "model_alias": "huge-70b",
            "intent": {"gpu_layers": 0}
        }),
    )
    .await;
    create_profile(
        &cp,
        "gpu-default",
        json!({
            "binary": "llama-server",
            "context": 8192,
            "kv_type": "q8_0",
            "default_port": 18080,
            "model_alias": "chat-7b",
            "intent": {"gpu_layers": 99, "threads": 16}
        }),
    )
    .await;

    // 1. CPU placement prefers dedicated `role == "cpu"` over `role == "gpu"`
    //    (even though gpu-box registered first and has more free RAM), and picks
    //    the CPU node with more free RAM (`cpu-big` over `cpu-small`).
    let pr = post(
        cp.port,
        "/api/placement_preview",
        &json!({"profile_name": "cpu-chat"}),
    )
    .await;
    assert_eq!(pr.status, 200, "{}", pr.body);
    let pv = pr.json();
    assert_eq!(pv["ok"], json!(true), "{pv}");
    assert_eq!(pv["node_id"], json!("cpu-big"), "{pv}");
    assert_eq!(pv["cpu_only"], json!(true), "{pv}");
    assert_eq!(pv["gpu_indices"], json!([]), "{pv}");
    assert_eq!(pv["free_mb_on_picked_gpus"], json!(64000.0), "{pv}");

    // 2. RAM capacity enforcement: `cpu-huge` (90 GB weights) exceeds both CPU
    //    nodes' free RAM -> structured InsufficientRam across preview, spawn,
    //    and /v1/llama auto-spawn.
    let pr = post(
        cp.port,
        "/api/placement_preview",
        &json!({"profile_name": "cpu-huge"}),
    )
    .await;
    assert_eq!(pr.status, 200, "{}", pr.body);
    let pv = pr.json();
    assert_eq!(pv["ok"], json!(false), "{pv}");
    let reason = pv["reason"].as_str().unwrap();
    assert!(reason.contains("free RAM"), "{pv}");
    assert!(
        reason.contains("cpu-small (16000 MB free RAM, 8 cores)"),
        "{pv}"
    );
    assert!(
        reason.contains("cpu-big (64000 MB free RAM, 32 cores)"),
        "{pv}"
    );
    assert_eq!(pv["candidates"].as_array().unwrap().len(), 2, "{pv}");

    let sr = post(cp.port, "/services", &json!({"profile": "cpu-huge"})).await;
    assert_eq!(sr.status, 503, "{}", sr.body);
    let sv = sr.json();
    assert!(
        sv["error"].as_str().unwrap().contains("enough free RAM"),
        "{sv}"
    );
    assert_eq!(sv["alias"], json!("huge-70b"), "{sv}");
    assert!(sv["required_mb"].as_i64().unwrap() > 90000, "{sv}");

    let ar = call(
        cp.port,
        "POST",
        "/v1/llama/cpu-huge/v1/chat/completions",
        &[],
        "{}",
    )
    .await;
    assert_eq!(ar.status, 503, "{}", ar.body);
    let av = ar.json();
    assert!(
        av["error"]
            .as_str()
            .unwrap()
            .starts_with("auto-spawn declined: no node has enough free RAM for cpu-huge"),
        "{av}"
    );

    // 3. Targeting a CPU-only node with a GPU-default profile (`device: "auto"`)
    //    auto-adapts to CPU in both preview and spawn, while explicit `device: "gpu"`
    //    still fails with a clear VRAM error.
    let pr = post(
        cp.port,
        "/api/placement_preview",
        &json!({"profile_name": "gpu-default", "node_id": "cpu-big", "device": "auto"}),
    )
    .await;
    assert_eq!(pr.status, 200, "{}", pr.body);
    let pv = pr.json();
    assert_eq!(pv["ok"], json!(true), "{pv}");
    assert_eq!(pv["node_id"], json!("cpu-big"), "{pv}");
    assert_eq!(pv["cpu_only"], json!(true), "{pv}");
    assert_eq!(pv["gpu_indices"], json!([]), "{pv}");

    let pr_gpu = post(
        cp.port,
        "/api/placement_preview",
        &json!({"profile_name": "gpu-default", "node_id": "cpu-big", "device": "gpu"}),
    )
    .await;
    assert_eq!(pr_gpu.status, 200, "{}", pr_gpu.body);
    let pv_gpu = pr_gpu.json();
    assert_eq!(pv_gpu["ok"], json!(false), "{pv_gpu}");
    assert!(
        pv_gpu["reason"]
            .as_str()
            .unwrap()
            .contains("cpu-big (no GPUs)"),
        "{pv_gpu}"
    );

    let sr = post(
        cp.port,
        "/services",
        &json!({"profile": "gpu-default", "node_id": "cpu-big"}),
    )
    .await;
    assert_eq!(sr.status, 200, "{}", sr.body);
    let sv = sr.json();
    assert_eq!(sv["node_id"], json!("cpu-big"), "{sv}");
    assert_eq!(sv["device"], json!("cpu"), "{sv}");
    assert_eq!(sv["gpus"], json!([]), "{sv}");
    let sent = cpu_big
        .requests()
        .into_iter()
        .find(|(method, path, _, _)| method == "POST" && path == "/services")
        .expect("cpu-big should receive POST /services");
    let sent_body: Value = serde_json::from_str(&sent.3).unwrap();
    assert_eq!(sent_body["gpus"], json!([]), "{sent_body}");
    assert_eq!(
        sent_body["profile"]["intent"]["gpu_layers"],
        json!(0),
        "{sent_body}"
    );
    assert_eq!(
        sent_body["profile"]["intent"]["threads"],
        json!(16),
        "{sent_body}"
    );

    // Unknown node_id in preview returns ok: false naming the missing node.
    let pr_missing = post(
        cp.port,
        "/api/placement_preview",
        &json!({"profile_name": "gpu-default", "node_id": "nope"}),
    )
    .await;
    assert_eq!(pr_missing.status, 200, "{}", pr_missing.body);
    let pv_missing = pr_missing.json();
    assert_eq!(pv_missing["ok"], json!(false), "{pv_missing}");
    assert!(
        pv_missing["reason"]
            .as_str()
            .unwrap()
            .contains("no agent for node_id: nope"),
        "{pv_missing}"
    );
}

#[tokio::test]
async fn audit_p1_api_routes_node_lifecycle_engines_idle_openai_bench_and_cpu_layout() {
    let cp = start_cp(AuthConfig::default()).await;
    let agent = Fake::start().await;
    let upstream = Fake::start().await;

    upstream.set(
        "POST /v1/chat/completions",
        200,
        json!({"id": "cmpl-1", "choices": [{"message": {"role": "assistant", "content": "OK"}}]})
            .to_string(),
    );

    let upstream_port: u16 = upstream.url().rsplit(':').next().unwrap().parse().unwrap();

    agent.set(
        "POST /rescan",
        200,
        json!({"rescanned": true, "count": 2}).to_string(),
    );
    agent.set(
        "GET /sd_cpp/installed",
        200,
        json!({"installed": ["sd-1"], "current_path": "/opt/sd/current"}).to_string(),
    );
    agent.set(
        "GET /whisper_cpp/flavor",
        200,
        json!({"flavor": "linux-x64"}).to_string(),
    );
    agent.set(
        "GET /services",
        200,
        json!([{"id": "s-chat", "profile": "chat-p1", "alive": true, "port": upstream_port, "gpus": [0]}])
            .to_string(),
    );
    agent.set(
        "GET /vram",
        200,
        json!({"gpus": [{"index": 0, "total_mb": 24576, "used_mb": 2000, "free_mb": 22576, "other_mb": 0}], "services": []})
            .to_string(),
    );
    agent.set(
        "POST /services",
        200,
        json!({"id": "s-bench", "port": upstream_port, "pid": 4242, "gpus": []}).to_string(),
    );
    agent.set(
        "POST /services/stop",
        200,
        json!({"stopped": true}).to_string(),
    );

    let reg = json!({
        "node_id": "rig1",
        "hostname": "rig1",
        "agent_url": agent.url(),
        "hardware": {
            "ram_total_mb": 16384,
            "ram_free_mb": 12000,
            "cpu_cores": 8,
            "gpus": [{"index": 0, "name": "RTX 4090", "total_mb": 24576, "free_mb": 22576}]
        },
        "models": [
            {
                "alias": "tiny-7b",
                "path": "/models/tiny-7b.gguf",
                "size_mb": 4096,
                "n_layers": 32,
                "n_heads": 32,
                "n_kv_heads": 8,
                "embedding_length": 4096
            },
            {"alias": "huge-cpu", "path": "/models/huge-cpu.gguf", "size_mb": 20000}
        ]
    });
    assert_eq!(post(cp.port, "/register", &reg).await.status, 200);

    // Create profiles (one with idle timeout, one huge CPU model for RAM overflow check).
    assert_eq!(
        post(
            cp.port,
            "/api/profiles",
            &json!({
                "name": "chat-p1",
                "profile": {
                    "model_alias": "tiny-7b",
                    "default_port": 18089,
                    "idle_timeout_secs": 180,
                    "intent": {"context": 4096}
                }
            })
        )
        .await
        .status,
        201
    );
    assert_eq!(
        post(
            cp.port,
            "/api/profiles",
            &json!({
                "name": "cpu-overflow",
                "profile": {
                    "model_alias": "huge-cpu",
                    "device": "cpu",
                    "default_port": 18090,
                    "intent": {"context": 4096, "gpu_layers": 0}
                }
            })
        )
        .await
        .status,
        201
    );
    assert_eq!(
        call(
            cp.port,
            "PUT",
            "/api/profile-aliases",
            &[],
            &json!({"alias_name": "default-chat", "target_profile": "chat-p1"}).to_string()
        )
        .await
        .status,
        200
    );

    // 1. POST /api/nodes/{id}/rescan + 405 on GET.
    let rescan_get = get(cp.port, "/api/nodes/rig1/rescan").await;
    assert_eq!(rescan_get.status, 405, "{}", rescan_get.body);
    let rescan_post = post(cp.port, "/api/nodes/rig1/rescan", &json!({})).await;
    assert_eq!(rescan_post.status, 200, "{}", rescan_post.body);
    assert_eq!(rescan_post.json()["rescanned"], json!(true));

    // 2. Multi-engine proxy (sd_cpp, whisper_cpp).
    let sd = get(cp.port, "/api/nodes/rig1/sd_cpp/installed").await;
    assert_eq!(sd.status, 200, "{}", sd.body);
    assert_eq!(sd.json()["installed"], json!(["sd-1"]));
    let wh = get(cp.port, "/api/nodes/rig1/whisper_cpp/flavor").await;
    assert_eq!(wh.status, 200, "{}", wh.body);
    assert_eq!(wh.json()["flavor"], json!("linux-x64"));

    // 3. GET /api/idle after touch.
    let touch = post(cp.port, "/api/idle/touch/chat-p1", &json!({})).await;
    assert_eq!(touch.status, 200, "{}", touch.body);
    let idle = get(cp.port, "/api/idle").await;
    assert_eq!(idle.status, 200, "{}", idle.body);
    let idle_profiles = idle.json()["profiles"].as_array().unwrap().clone();
    let entry = idle_profiles
        .iter()
        .find(|p| p["profile"] == json!("chat-p1"))
        .expect("chat-p1 should appear in /api/idle");
    assert_eq!(entry["idle_timeout_secs"], json!(180));
    assert_eq!(entry["tracked"], json!(true));

    // 4. Root OpenAI endpoints: GET /v1/models and POST /v1/chat/completions.
    let models = get(cp.port, "/v1/models").await;
    assert_eq!(models.status, 200, "{}", models.body);
    let mv = models.json();
    assert_eq!(mv["object"], json!("list"));
    let ids: Vec<&str> = mv["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert!(ids.contains(&"chat-p1"), "{mv}");
    assert!(ids.contains(&"default-chat"), "{mv}");

    let chat = post(
        cp.port,
        "/v1/chat/completions",
        &json!({"model": "default-chat", "messages": [{"role": "user", "content": "hi"}], "stream": false}),
    )
    .await;
    assert_eq!(chat.status, 200, "{}", chat.body);
    assert_eq!(chat.json()["id"], json!("cmpl-1"));

    // Missing `model` field returns 400.
    let bad_chat = post(cp.port, "/v1/chat/completions", &json!({"messages": []})).await;
    assert_eq!(bad_chat.status, 400, "{}", bad_chat.body);

    // 5. Layout CPU RAM budget guard rejects > ram_total_mb with 409.
    let plan = post(
        cp.port,
        "/api/layout/plan",
        &json!({
            "desired": [{"profile": "cpu-overflow", "node_id": "rig1", "gpus": []}],
            "keep_unlisted": false
        }),
    )
    .await;
    assert_eq!(plan.status, 409, "{}", plan.body);
    let pv = plan.json();
    assert_eq!(pv["ok"], json!(false), "{pv}");
    assert!(pv["error"].as_str().unwrap_or("").contains("RAM"), "{pv}");

    // 6. Bench with explicit `device: "cpu"` on a GPU node spawns with gpus: [] and gpu_layers: 0.
    let bench = post(
        cp.port,
        "/api/bench",
        &json!({
            "target_node": "rig1",
            "profile_name": "chat-p1",
            "prompt": "hi",
            "device": "cpu"
        }),
    )
    .await;
    assert!(
        bench.status == 200 || bench.status == 202,
        "unexpected bench status {}: {}",
        bench.status,
        bench.body
    );
    // Give background bench task a moment to issue POST /services to fake agent.
    tokio::time::sleep(Duration::from_millis(150)).await;
    let bench_spawn = agent
        .requests()
        .into_iter()
        .find(|(method, path, _, _)| method == "POST" && path == "/services");
    if let Some((_, _, _, body)) = bench_spawn {
        let sb: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(sb["gpus"], json!([]), "{sb}");
        assert_eq!(sb["profile"]["intent"]["gpu_layers"], json!(0), "{sb}");
    }

    // 7. DELETE /api/nodes/{id}: 404 missing, 409 live, 200 with ?force=true.
    let del_missing = call(cp.port, "DELETE", "/api/nodes/ghost", &[], "").await;
    assert_eq!(del_missing.status, 404, "{}", del_missing.body);

    let del_live = call(cp.port, "DELETE", "/api/nodes/rig1", &[], "").await;
    assert_eq!(del_live.status, 409, "{}", del_live.body);

    let del_force = call(cp.port, "DELETE", "/api/nodes/rig1?force=true", &[], "").await;
    assert_eq!(del_force.status, 200, "{}", del_force.body);
    assert_eq!(del_force.json()["deleted"], json!("rig1"));

    let nodes_after = get(cp.port, "/nodes").await.json();
    assert_eq!(nodes_after.as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn audit_p1_mcp_new_tools_and_resource_templates_end_to_end() {
    let cp = start_cp(AuthConfig::default()).await;
    let agent = Fake::start().await;
    let upstream = Fake::start().await;

    upstream.set(
        "POST /v1/chat/completions",
        200,
        json!({"id": "probe-1", "choices": [{"message": {"role": "assistant", "content": "OK"}}]})
            .to_string(),
    );
    let upstream_port: u16 = upstream.url().rsplit(':').next().unwrap().parse().unwrap();

    agent.set("POST /rescan", 200, json!({"rescanned": true}).to_string());
    agent.set(
        "GET /llama_cpp/installed",
        200,
        json!({"installed": ["b9000"], "current_path": "/opt/llama/current"}).to_string(),
    );
    agent.set(
        "GET /llama_cpp/flavor",
        200,
        json!({"flavor": "cuda-12.4"}).to_string(),
    );
    agent.set(
        "GET /services",
        200,
        json!([{"id": "svc-1", "profile": "chat-mcp", "alive": true, "port": upstream_port, "gpus": []}])
            .to_string(),
    );
    agent.set("GET /services/log/svc-1", 200, "hello log\nsecond line\n");
    agent.set(
        "POST /services/stop",
        200,
        json!({"stopped": true}).to_string(),
    );
    agent.set(
        "POST /services",
        200,
        json!({"id": "svc-2", "profile": "chat-mcp", "port": upstream_port, "gpus": []})
            .to_string(),
    );

    let reg = json!({
        "node_id": "mcp-node",
        "hostname": "mcp-node",
        "agent_url": agent.url(),
        "hardware": {"ram_total_mb": 32768, "ram_free_mb": 24000, "cpu_cores": 8, "gpus": []},
        "models": [{"alias": "m1", "path": "/models/m1.gguf", "size_mb": 1024}]
    });
    assert_eq!(post(cp.port, "/register", &reg).await.status, 200);
    assert_eq!(
        post(
            cp.port,
            "/api/profiles",
            &json!({
                "name": "chat-mcp",
                "profile": {
                    "model_alias": "m1",
                    "device": "cpu",
                    "idle_timeout_secs": 300,
                    "intent": {"context": 4096, "gpu_layers": 0}
                }
            })
        )
        .await
        .status,
        201
    );

    // 1. resources/templates/list + template resources/read + metrics/idle static resources.
    let tmpl = mcp(
        cp.port,
        &[],
        r#"{"jsonrpc":"2.0","id":1,"method":"resources/templates/list"}"#,
    )
    .await;
    assert_eq!(tmpl.status, 200, "{}", tmpl.body);
    assert_eq!(
        tmpl.json()["result"]["resourceTemplates"]
            .as_array()
            .unwrap()
            .len(),
        3
    );

    let prof_res = mcp(
        cp.port,
        &[],
        r#"{"jsonrpc":"2.0","id":2,"method":"resources/read","params":{"uri":"witchgrid://profiles/chat-mcp"}}"#,
    )
    .await;
    assert_eq!(prof_res.status, 200, "{}", prof_res.body);
    let prof_text = prof_res.json()["result"]["contents"][0]["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(prof_text.contains("m1"), "{prof_text}");

    let log_res = mcp(
        cp.port,
        &[],
        r#"{"jsonrpc":"2.0","id":3,"method":"resources/read","params":{"uri":"witchgrid://services/mcp-node/svc-1/logs"}}"#,
    )
    .await;
    assert_eq!(log_res.status, 200, "{}", log_res.body);
    assert_eq!(
        log_res.json()["result"]["contents"][0]["mimeType"],
        json!("text/plain")
    );
    assert_eq!(
        log_res.json()["result"]["contents"][0]["text"],
        json!("hello log\nsecond line\n")
    );

    let met_res = mcp(
        cp.port,
        &[],
        r#"{"jsonrpc":"2.0","id":4,"method":"resources/read","params":{"uri":"witchgrid://metrics"}}"#,
    )
    .await;
    assert_eq!(met_res.status, 200, "{}", met_res.body);
    assert_eq!(
        met_res.json()["result"]["contents"][0]["mimeType"],
        json!("text/plain; version=0.0.4")
    );

    // 2. New MCP tools: rescan_node, engine_status, touch_idle, get_idle_status, get_metrics, probe_inference, restart_service, delete_node.
    let (err, text) = tool(cp.port, &[], "rescan_node", json!({"node_id": "mcp-node"})).await;
    assert_eq!(err, json!(false), "{text}");
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap()["rescanned"],
        json!(true)
    );

    let (err, text) = tool(
        cp.port,
        &[],
        "engine_status",
        json!({"node_id": "mcp-node", "engine": "llama_cpp"}),
    )
    .await;
    assert_eq!(err, json!(false), "{text}");
    let es: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(es["installed"], json!(["b9000"]));
    assert_eq!(es["flavor"]["flavor"], json!("cuda-12.4"));

    let (err, text) = tool(cp.port, &[], "touch_idle", json!({"profile": "chat-mcp"})).await;
    assert_eq!(err, json!(false), "{text}");

    let (err, text) = tool(cp.port, &[], "get_idle_status", json!({})).await;
    assert_eq!(err, json!(false), "{text}");
    assert!(text.contains("chat-mcp"), "{text}");

    let (err, text) = tool(cp.port, &[], "get_metrics", json!({})).await;
    assert_eq!(err, json!(false), "{text}");
    assert!(text.contains("witchgrid_"), "{text}");

    let (err, text) = tool(
        cp.port,
        &[],
        "probe_inference",
        json!({"profile": "chat-mcp", "prompt": "Say OK", "max_tokens": 4}),
    )
    .await;
    assert_eq!(err, json!(false), "{text}");
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap()["id"],
        json!("probe-1")
    );

    let (err, text) = tool(
        cp.port,
        &[],
        "restart_service",
        json!({"id": "svc-1", "node_id": "mcp-node"}),
    )
    .await;
    assert_eq!(err, json!(false), "{text}");
    let rs: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(rs["restarted"], json!(true));
    assert_eq!(rs["stopped_id"], json!("svc-1"));

    let (err, text) = tool(
        cp.port,
        &[],
        "delete_node",
        json!({"node_id": "mcp-node", "force": true}),
    )
    .await;
    assert_eq!(err, json!(false), "{text}");
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap()["deleted"],
        json!("mcp-node")
    );
}
