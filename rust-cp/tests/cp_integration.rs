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
                    method.clone(),
                    path.clone(),
                    auth,
                    String::from_utf8_lossy(&body).into_owned(),
                ));
                // A "METHOD /path" route wins over a bare "/path" one.
                let (status, body) = state
                    .routes
                    .get(&format!("{method} {path}"))
                    .or_else(|| state.routes.get(&path))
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
    // Profiles and layout are served now (17 seeded defaults); bench is
    // still a later slice and keeps its 501.
    let r = get(cp.port, "/api/profiles").await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json().as_object().map(|m| m.len()), Some(17));
    let r = get(cp.port, "/api/bench").await;
    assert_eq!(r.status, 501);
    assert_eq!(r.json()["route"], "/api/bench");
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
    // Status and body pass through; the upstream content type does not.
    assert_eq!((r.status, r.body.as_str()), (201, "plain-text"));
    assert_eq!(header(&r, "content-type"), Some("application/json"));
    assert_eq!(header(&r, "x-upstream"), None);
    let seen = work.requests();
    assert_eq!(
        seen[0],
        "POST /v1/chat/completions?a=1&b=2 HTTP/1.1\r\nPragma: no-cache\r\nCache-Control: no-cache\r\n\
         Host: 127.0.0.1\r\nOrigin: http://127.0.0.1\r\nconnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: 7\r\n\r\n{\"x\":1}"
    );
    // No body, no length; a bare profile maps to "/".
    let r = call(cp.port, "GET", "/v1/llama/chat", &[], "").await;
    assert_eq!(r.status, 201);
    assert!(work.requests()[1].starts_with("GET / HTTP/1.1\r\n"));
    assert!(!work.requests()[1].contains("Content-Length"));
    // A query without a slash stays part of the profile name.
    let r = call(cp.port, "GET", "/v1/llama/chat?x=1", &[], "").await;
    assert_eq!(
        (r.status, r.json()),
        (
            503,
            json!({"error": "no agent advertises profile: chat?x=1"})
        )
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
    // Bodies end at the first NUL, as Hemlock strings do.
    work.act
        .lock()
        .unwrap()
        .clone_from(&Act::Json(200, "application/json", "abc\0def".into()));
    let r = call(cp.port, "POST", "/v1/llama/chat/x", &[], "{}").await;
    assert_eq!((r.status, r.body.as_str()), (200, "abc"));
    // One listing per request that named a profile.
    assert_eq!(agent.seen("/services").len(), 4);
}

#[tokio::test]
async fn upstream_without_response_headers_fails_at_the_deadline() {
    // The proxy uses a 20 s deadline (measured v0.9.7 behavior); the client
    // primitive is exercised here with a short one.
    let work = Workload::start(Act::Silent).await;
    let url = format!("http://127.0.0.1:{}/c", work.port);
    let started = Instant::now();
    let result = witchgrid_rust_cp::client::open_upstream(
        &url,
        "POST /c HTTP/1.1\r\nHost: 127.0.0.1\r\n",
        b"",
        "POST",
        Duration::from_millis(300),
    )
    .await;
    assert!(result.is_err());
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(300) && elapsed < Duration::from_secs(3),
        "{elapsed:?}"
    );
    assert_eq!(
        witchgrid_rust_cp::llama::UPSTREAM_HEADERS,
        Duration::from_secs(20)
    );
    assert_eq!(
        witchgrid_rust_cp::llama::STREAM_IDLE,
        Duration::from_secs(60)
    );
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
    let request = &work.requests()[0];
    assert!(request.contains(
        "connection: close\r\nUser-Agent: hemlock/1.0\r\nAccept: text/event-stream, application/json, */*\r\n\
         Content-Type: application/json\r\nContent-Length: 15\r\n\r\n{\"stream\":true}"
    ));

    // An upstream that dies mid-stream ends the body after what it sent.
    work.act.lock().unwrap().clone_from(&Act::Sse {
        events: events.clone(),
        delay: Duration::from_millis(100),
        die_after: Some(2),
    });
    let (_, pieces) = stream_call(cp.port, "/v1/llama/chat/completion", r#"{"stream":true}"#).await;
    let texts: Vec<&str> = pieces.iter().map(|(_, t)| t.as_str()).collect();
    assert_eq!(texts.concat(), events[..2].concat());

    // A non-SSE answer to a stream request keeps its status, labelled SSE.
    work.act.lock().unwrap().clone_from(&Act::Json(
        400,
        "application/json",
        r#"{"error":"bad"}"#.into(),
    ));
    let (head, pieces) =
        stream_call(cp.port, "/v1/llama/chat/completion", r#"{"stream":true}"#).await;
    assert!(head.starts_with("HTTP/1.1 400"));
    assert!(
        head.to_lowercase()
            .contains("content-type: text/event-stream")
    );
    assert_eq!(pieces[0].1, r#"{"error":"bad"}"#);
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

#[tokio::test]
async fn llama_proxy_concurrent_cold_starts_both_spawn() {
    // v0.9.7 does not coalesce cold starts: two requests that find no
    // service each place and spawn (reproduced release defect).
    let cp = start_cp(AuthConfig::default()).await;
    let work = Workload::start(Act::Json(200, "application/json", "{}".into())).await;
    let agent = Fake::start().await;
    agent.set("GET /services", 200, "[]");
    agent.set("/port_check", 200, r#"{"available":true}"#);
    agent.set("POST /services", 200, r#"{"id":"svc"}"#);
    let r = post(
        cp.port,
        "/register",
        &json!({"node_id": "box", "hostname": "box", "agent_url": agent.url(),
                "hardware": {"gpus": [{"index": 0, "total_mb": 24000, "free_mb": 20000}]},
                "models": [{"alias": "m7", "path": "/models/m7.gguf", "size_mb": 5000,
                            "architecture": "llama", "n_layers": 32, "n_heads": 32,
                            "n_kv_heads": 8, "embedding_length": 4096}]}),
    )
    .await;
    assert_eq!(r.status, 200);
    create_profile(
        &cp,
        "chat",
        json!({"binary": "llama-server", "intent": {"context": 8192, "gpu_layers": 99},
               "context": 8192, "kv_type": "f16", "default_port": work.port,
               "model_alias": "m7"}),
    )
    .await;
    work.ready_in(Duration::from_millis(1200));
    let (a, b) = tokio::join!(
        call(cp.port, "POST", "/v1/llama/chat/x", &[], "{}"),
        call(cp.port, "POST", "/v1/llama/chat/x", &[], "{}"),
    );
    assert_eq!((a.status, b.status), (200, 200));
    let spawns = agent
        .state
        .lock()
        .unwrap()
        .seen
        .iter()
        .filter(|(m, p, _, _)| m == "POST" && p == "/services")
        .count();
    assert_eq!(spawns, 2);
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
        // The body token also passes, and is forwarded upstream as sent.
        let r = call(
            cp.port,
            "POST",
            "/v1/llama/chat/x",
            &[],
            r#"{"_auth_token":"sek"}"#,
        )
        .await;
        assert_eq!(r.status, 200);
        assert!(
            work.requests()
                .last()
                .unwrap()
                .ends_with(r#"{"_auth_token":"sek"}"#)
        );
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
