//! In-process integration tests: the Rust CP on loopback against fake agents
//! and fake workloads. All state lives in private temporary directories.

use std::collections::HashMap;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, Response};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use witchgrid_rust_cp::config::{AuthConfig, Config};
use witchgrid_rust_cp::{App, db, registry};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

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
    let scratch = Scratch::new();
    let config = Config {
        host: "127.0.0.1".into(),
        port: 0,
        data_dir: Some(scratch.0.clone()),
        stale_node_seconds: 90,
        measure_min_uptime_s: 45,
        auth,
    };
    let connection = db::open(&config.db_path()).unwrap();
    let app = App::new(config, connection);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(witchgrid_rust_cp::serve(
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
    seen: Vec<(String, String, Option<String>, String)>,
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
                let auth = request
                    .headers()
                    .get("authorization")
                    .map(|v| v.to_str().unwrap().to_owned());
                let body = to_bytes(request.into_body(), 1 << 20).await.unwrap();
                let mut state = state.lock().unwrap();
                state.seen.push((
                    method,
                    path.clone(),
                    auth,
                    String::from_utf8_lossy(&body).into_owned(),
                ));
                let (status, body) = state
                    .routes
                    .get(&path)
                    .cloned()
                    .unwrap_or((404, "{\"error\":\"not found\"}".into()));
                Response::builder()
                    .status(status)
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap()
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
        (200, json!({"status": "ok", "version": "0.9.7"}))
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
    // Profiles are served now (17 seeded defaults); layout is still a
    // later slice and keeps its 501.
    let r = get(cp.port, "/api/profiles").await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json().as_object().map(|m| m.len()), Some(17));
    let r = get(cp.port, "/api/layout").await;
    assert_eq!(r.status, 501);
    assert_eq!(r.json()["route"], "/api/layout");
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
        (
            "/api/nodes/n1?x",
            r#"{"state":"active"}"#,
            404,
            json!({"error": "no such node: n1?x"}),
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

    // Malformed inventory fails after the node upsert, as in the release.
    let r = post(
        cp.port,
        "/register",
        &json!({"node_id": "bad", "hostname": "h", "hardware": {"gpus": [{"free_mb": 1}]}}),
    )
    .await;
    assert_eq!(r.status, 500);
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
    // Reproduced v0.9.7 defect: the stored GPU entry lacks total_mb, so
    // every later GET /nodes fails until the node re-registers cleanly.
    assert_eq!(get(cp.port, "/nodes").await.status, 500);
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
