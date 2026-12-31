//! End-to-end integration tests for leased node/GPU reservations.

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
use witchgrid_cp::config::{AuthConfig, Config};
use witchgrid_cp::{App, Tuning, db};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "wg-rust-cp-res-test-{}-{}",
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

async fn start_cp() -> Cp {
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
    let app = App::with_tuning(config, connection, Tuning::default());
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
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body))
    }
}

async fn call(port: u16, method: &str, path: &str, body: &str) -> Reply {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(body.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8(raw).unwrap();
    let (head, body) = text.split_once("\r\n\r\n").unwrap();
    let status = head
        .split("\r\n")
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    Reply {
        status,
        body: body.to_owned(),
    }
}

async fn get(port: u16, path: &str) -> Reply {
    call(port, "GET", path, "").await
}

async fn post(port: u16, path: &str, body: &Value) -> Reply {
    call(port, "POST", path, &body.to_string()).await
}

async fn delete(port: u16, path: &str) -> Reply {
    call(port, "DELETE", path, "").await
}

fn exec(cp: &Cp, sql: &str) {
    cp.app.db().execute_batch(sql).unwrap();
}

#[derive(Default)]
struct FakeState {
    routes: HashMap<String, (u16, String)>,
    seen: Vec<(String, String, String)>,
}

#[derive(Clone)]
struct FakeAgent {
    port: u16,
    state: Arc<Mutex<FakeState>>,
}

impl FakeAgent {
    async fn start() -> Self {
        let state = Arc::new(Mutex::new(FakeState::default()));
        let shared = Arc::clone(&state);
        let router = Router::new().fallback(move |request: Request<Body>| {
            let state = Arc::clone(&shared);
            async move {
                let method = request.method().to_string();
                let path = request.uri().path().to_owned();
                let body = to_bytes(request.into_body(), 1 << 20).await.unwrap();
                let body_str = String::from_utf8_lossy(&body).into_owned();
                let (status, reply_body) = {
                    let mut st = state.lock().unwrap();
                    st.seen.push((method.clone(), path.clone(), body_str));
                    st.routes
                        .get(&format!("{method} {path}"))
                        .or_else(|| st.routes.get(&path))
                        .cloned()
                        .unwrap_or((404, r#"{"error":"not found"}"#.into()))
                };
                Response::builder()
                    .status(status)
                    .header("content-type", "application/json")
                    .body(Body::from(reply_body))
                    .unwrap()
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        FakeAgent { port, state }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn set(&self, path: &str, status: u16, body: &str) {
        self.state
            .lock()
            .unwrap()
            .routes
            .insert(path.to_owned(), (status, body.to_owned()));
    }

    fn seen_bodies(&self, path: &str) -> Vec<Value> {
        self.state
            .lock()
            .unwrap()
            .seen
            .iter()
            .filter(|(_, p, _)| p == path)
            .map(|(_, _, b)| serde_json::from_str(b).unwrap_or(Value::Null))
            .collect()
    }
}

async fn register_gpu_node(
    cp: &Cp,
    node_id: &str,
    agent: &FakeAgent,
    gpu_count: usize,
    model_alias: Option<&str>,
) {
    let gpus: Vec<Value> = (0..gpu_count)
        .map(|i| {
            json!({
                "index": i,
                "name": "RTX 5090",
                "total_mb": 32768,
                "used_mb": 1000,
                "free_mb": 31768
            })
        })
        .collect();
    let models = match model_alias {
        Some(alias) => json!([{
            "alias": alias,
            "path": format!("/models/{alias}.gguf"),
            "size_mb": 8000,
            "layers": 32,
            "kv_heads": 8,
            "head_dim": 128
        }]),
        None => json!([]),
    };
    let r = post(
        cp.port,
        "/register",
        &json!({
            "node_id": node_id,
            "hostname": node_id,
            "role": "gpu",
            "agent_url": agent.url(),
            "hardware": {
                "gpus": gpus,
                "ram_total_mb": 131072,
                "ram_free_mb": 100000
            },
            "models": models,
            "local_services": [
                {"name": "merlina-worker", "program": "/usr/bin/true", "port": 18090, "health_path": "/health"}
            ]
        }),
    )
    .await;
    assert_eq!(r.status, 200, "register failed: {}", r.body);
}

#[tokio::test]
async fn reservations_crud_validation_conflicts_idempotency_and_expiry() {
    let cp = start_cp().await;
    let agent = FakeAgent::start().await;
    agent.set("/services", 200, "[]");
    register_gpu_node(&cp, "spark", &agent, 2, None).await;

    // Unknown node -> 404.
    let r = post(
        cp.port,
        "/api/nodes/ghost/reservations",
        &json!({"owner": "merlina"}),
    )
    .await;
    assert_eq!(r.status, 404);

    // Validation errors -> 400.
    assert_eq!(
        post(cp.port, "/api/nodes/spark/reservations", &json!({}))
            .await
            .status,
        400
    );
    assert_eq!(
        post(
            cp.port,
            "/api/nodes/spark/reservations",
            &json!({"owner": "merlina", "gpus": []})
        )
        .await
        .status,
        400
    );
    assert_eq!(
        post(
            cp.port,
            "/api/nodes/spark/reservations",
            &json!({"owner": "merlina", "ttl_s": 5})
        )
        .await
        .status,
        400
    );

    // Reserve GPU 0 -> 201.
    let r = post(
        cp.port,
        "/api/nodes/spark/reservations",
        &json!({
            "owner": "merlina",
            "reason": "lora-run",
            "job_id": "job-1",
            "gpus": [0],
            "ttl_s": 300
        }),
    )
    .await;
    assert_eq!(r.status, 201, "body={}", r.body);
    let body = r.json();
    assert_eq!(body["renewed"], false);
    let id0 = body["reservation"]["id"].as_str().unwrap().to_owned();
    assert_eq!(body["reservation"]["gpus"], json!([0]));

    // Non-overlapping GPU 1 coexists -> 201.
    let r = post(
        cp.port,
        "/api/nodes/spark/reservations",
        &json!({"owner": "merlina", "job_id": "job-2", "gpus": [1], "ttl_s": 300}),
    )
    .await;
    assert_eq!(r.status, 201, "body={}", r.body);
    let id1 = r.json()["reservation"]["id"].as_str().unwrap().to_owned();
    assert_ne!(id0, id1);

    // Whole-node reservation conflicts with GPU 0 and GPU 1 -> 409.
    let r = post(
        cp.port,
        "/api/nodes/spark/reservations",
        &json!({"owner": "other", "job_id": "job-3"}),
    )
    .await;
    assert_eq!(r.status, 409, "body={}", r.body);
    assert_eq!(r.json()["conflicts"].as_array().unwrap().len(), 2);

    // Same (owner, job_id, gpus) renews idempotently -> 200 with renewed: true.
    let r = post(
        cp.port,
        "/api/nodes/spark/reservations",
        &json!({
            "owner": "merlina",
            "job_id": "job-1",
            "gpus": [0],
            "ttl_s": 600
        }),
    )
    .await;
    assert_eq!(r.status, 200, "body={}", r.body);
    assert_eq!(r.json()["renewed"], true);
    assert_eq!(r.json()["reservation"]["id"], id0);

    // Listing endpoints.
    let list_all = get(cp.port, "/api/reservations").await;
    assert_eq!(list_all.status, 200);
    assert_eq!(list_all.json().as_array().unwrap().len(), 2);
    let list_node = get(cp.port, "/api/nodes/spark/reservations").await;
    assert_eq!(list_node.status, 200);
    assert_eq!(list_node.json().as_array().unwrap().len(), 2);
    let list_filtered = get(cp.port, "/api/reservations?node_id=other").await;
    assert_eq!(list_filtered.status, 200);
    assert_eq!(list_filtered.json().as_array().unwrap().len(), 0);

    // Renew by id.
    let r = post(
        cp.port,
        &format!("/api/reservations/{id0}/renew"),
        &json!({"ttl_s": 900}),
    )
    .await;
    assert_eq!(r.status, 200, "body={}", r.body);
    assert!(
        r.json()["reservation"]["remaining_seconds"]
            .as_i64()
            .unwrap()
            > 800
    );

    // Expire id1 directly in SQLite and verify it is pruned and no longer blocks.
    exec(
        &cp,
        &format!(
            "update node_reservations set expires_at = datetime('now', '-5 seconds') where id = '{id1}'"
        ),
    );
    let list_after_expiry = get(cp.port, "/api/nodes/spark/reservations").await;
    assert_eq!(list_after_expiry.json().as_array().unwrap().len(), 1);

    // Delete id0 -> 200, second delete -> 404.
    let r = delete(cp.port, &format!("/api/reservations/{id0}")).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["released"], true);
    let r = delete(cp.port, &format!("/api/reservations/{id0}")).await;
    assert_eq!(r.status, 404);
}

#[tokio::test]
async fn reservation_eviction_respects_gpu_scope_and_whole_node() {
    let cp = start_cp().await;
    let agent = FakeAgent::start().await;
    agent.set(
        "/services",
        200,
        &json!([
            {"id": "svc-gpu0", "profile": "p0", "port": 18080, "alive": true, "gpus": [0]},
            {"id": "svc-gpu1", "profile": "p1", "port": 18081, "alive": true, "gpus": [1]},
            {"id": "svc-cpu",  "profile": "pc", "port": 18082, "alive": true, "gpus": []},
            {"id": "svc-dead", "profile": "pd", "port": 18083, "alive": false, "gpus": [0]}
        ])
        .to_string(),
    );
    agent.set("/services/stop", 200, r#"{"stopped":true}"#);
    register_gpu_node(&cp, "rig", &agent, 2, None).await;

    // GPU-scoped [0] with evict: true stops ONLY svc-gpu0 (not gpu1, not cpu, not dead).
    let r = post(
        cp.port,
        "/api/nodes/rig/reservations",
        &json!({"owner": "merlina", "gpus": [0], "evict": true, "grace_s": 7}),
    )
    .await;
    assert_eq!(r.status, 201, "body={}", r.body);
    let body = r.json();
    assert_eq!(body["evicted"].as_array().unwrap().len(), 1);
    assert_eq!(body["evicted"][0]["id"], "svc-gpu0");
    assert_eq!(body["evict_errors"], json!([]));
    let stopped = agent.seen_bodies("/services/stop");
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0]["id"], "svc-gpu0");
    assert_eq!(stopped[0]["grace_s"], 7);

    // Release and reserve whole-node with evict: true -> stops all 3 live services.
    let res_id = body["reservation"]["id"].as_str().unwrap();
    assert_eq!(
        delete(cp.port, &format!("/api/reservations/{res_id}"))
            .await
            .status,
        200
    );
    let r = post(
        cp.port,
        "/api/nodes/rig/reservations",
        &json!({"owner": "merlina", "evict": true}),
    )
    .await;
    assert_eq!(r.status, 201, "body={}", r.body);
    let evicted = r.json()["evicted"].as_array().unwrap().clone();
    assert_eq!(evicted.len(), 3);
}

#[tokio::test]
async fn reservations_enforce_placement_spawn_preview_and_layout_plan() {
    let cp = start_cp().await;
    let spark_agent = FakeAgent::start().await;
    let rig_agent = FakeAgent::start().await;
    for ag in [&spark_agent, &rig_agent] {
        ag.set("GET /services", 200, "[]");
        ag.set(
            "POST /services",
            200,
            r#"{"id":"svc-1","port":18090,"alive":true}"#,
        );
    }
    register_gpu_node(&cp, "spark", &spark_agent, 1, Some("qwen")).await;
    register_gpu_node(&cp, "rig", &rig_agent, 2, Some("qwen")).await;

    // Create a profile for "qwen" and a local_service profile for "merlina-worker".
    let r = post(
        cp.port,
        "/api/profiles",
        &json!({
            "name": "qwen-prof",
            "profile": {
                "model_alias": "qwen",
                "binary": "llama-server",
                "default_port": 18080,
                "intent": {"context": 4096, "gpu_layers": 99}
            }
        }),
    )
    .await;
    assert_eq!(r.status, 201, "create profile: {}", r.body);
    let r = post(
        cp.port,
        "/api/profiles",
        &json!({
            "name": "merlina-worker",
            "profile": {
                "binary": "local",
                "local_service": "merlina-worker",
                "default_port": 18090
            }
        }),
    )
    .await;
    assert_eq!(r.status, 201, "create local profile: {}", r.body);

    // Reserve spark whole-node and rig GPU 0.
    let spark_res = post(
        cp.port,
        "/api/nodes/spark/reservations",
        &json!({"owner": "merlina", "reason": "training-spark", "job_id": "j-spark"}),
    )
    .await;
    assert_eq!(spark_res.status, 201);
    let spark_res_id = spark_res.json()["reservation"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let rig_res = post(
        cp.port,
        "/api/nodes/rig/reservations",
        &json!({"owner": "merlina", "reason": "training-rig-gpu0", "gpus": [0]}),
    )
    .await;
    assert_eq!(rig_res.status, 201);

    // Placement preview pinned to spark -> ok: false naming owner/reason.
    let prev = post(
        cp.port,
        "/api/placement_preview",
        &json!({"profile_name": "qwen-prof", "node_id": "spark"}),
    )
    .await;
    assert_eq!(prev.status, 200, "body={}", prev.body);
    assert_eq!(prev.json()["ok"], false);
    assert!(
        prev.json()["reason"]
            .as_str()
            .unwrap()
            .contains("training-spark"),
        "reason={}",
        prev.body
    );

    // Unpinned placement preview picks rig GPU [1] (skipping spark and rig GPU 0).
    let prev_auto = post(
        cp.port,
        "/api/placement_preview",
        &json!({"profile_name": "qwen-prof"}),
    )
    .await;
    assert_eq!(prev_auto.status, 200, "body={}", prev_auto.body);
    assert_eq!(prev_auto.json()["ok"], true, "body={}", prev_auto.body);
    assert_eq!(prev_auto.json()["node_id"], "rig");
    assert_eq!(prev_auto.json()["gpu_indices"], json!([1]));

    // Explicit spawn onto spark WITHOUT reservation_id -> 503.
    let blocked = post(
        cp.port,
        "/services",
        &json!({"profile": "merlina-worker", "node_id": "spark"}),
    )
    .await;
    assert_eq!(blocked.status, 503, "body={}", blocked.body);

    // Explicit spawn onto spark WITH wrong reservation_id -> 409.
    let wrong = post(
        cp.port,
        "/services",
        &json!({
            "profile": "merlina-worker",
            "node_id": "spark",
            "reservation_id": "res-nope"
        }),
    )
    .await;
    assert_eq!(wrong.status, 409, "body={}", wrong.body);

    // Explicit spawn onto spark WITH matching reservation_id -> 200.
    let allowed = post(
        cp.port,
        "/services",
        &json!({
            "profile": "merlina-worker",
            "node_id": "spark",
            "reservation_id": spark_res_id
        }),
    )
    .await;
    assert_eq!(allowed.status, 200, "body={}", allowed.body);
    assert!(
        spark_agent
            .state
            .lock()
            .unwrap()
            .seen
            .iter()
            .any(|(m, p, _)| m == "POST" && p == "/services")
    );

    // Layout plan trying to start qwen-prof on spark -> 409.
    let plan = post(
        cp.port,
        "/api/layout/plan",
        &json!({
            "desired": [{"profile": "qwen-prof", "node_id": "spark", "gpus": [0]}]
        }),
    )
    .await;
    assert_eq!(plan.status, 409, "body={}", plan.body);
    assert_eq!(plan.json()["ok"], false);
}

#[tokio::test]
async fn reservations_visibility_ui_mcp_and_node_delete_cascade() {
    let cp = start_cp().await;
    let agent = FakeAgent::start().await;
    agent.set("/services", 200, "[]");
    register_gpu_node(&cp, "spark", &agent, 1, None).await;

    // MCP reserve_node -> creates reservation.
    let mcp_create = post(
        cp.port,
        "/mcp",
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "reserve_node",
                "arguments": {
                    "node_id": "spark",
                    "owner": "merlina",
                    "reason": "dpo-run",
                    "ttl_s": 300
                }
            }
        }),
    )
    .await;
    assert_eq!(mcp_create.status, 200, "body={}", mcp_create.body);
    let create_text = mcp_create.json()["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_owned();
    let create_parsed: Value = serde_json::from_str(&create_text).unwrap();
    let res_id = create_parsed["reservation"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // GET /nodes exposes reservations array.
    let nodes = get(cp.port, "/nodes").await.json();
    assert_eq!(nodes[0]["reservations"].as_array().unwrap().len(), 1);

    // GET /api/state exposes stable reservations (no ticking remaining_seconds).
    let state = get(cp.port, "/api/state").await.json();
    let state_res = &state["nodes"][0]["reservations"][0];
    assert_eq!(state_res["owner"], "merlina");
    assert!(state_res.get("remaining_seconds").is_none());

    // GET /ui/nodes renders reserved badge and release button.
    let ui = get(cp.port, "/ui/nodes").await;
    assert_eq!(ui.status, 200);
    assert!(ui.body.contains("reserved"), "ui={}", ui.body);
    assert!(ui.body.contains("releaseReservation"), "ui={}", ui.body);

    // MCP resource witchgrid://reservations.
    let res_read = post(
        cp.port,
        "/mcp",
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "resources/read",
            "params": {"uri": "witchgrid://reservations"}
        }),
    )
    .await;
    assert_eq!(res_read.status, 200);
    let res_text = res_read.json()["result"]["contents"][0]["text"]
        .as_str()
        .unwrap()
        .to_owned();
    let res_arr: Value = serde_json::from_str(&res_text).unwrap();
    assert_eq!(res_arr.as_array().unwrap().len(), 1);

    // MCP renew_reservation & release_reservation.
    let mcp_renew = post(
        cp.port,
        "/mcp",
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "renew_reservation",
                "arguments": {"id": res_id, "ttl_s": 600}
            }
        }),
    )
    .await;
    assert_eq!(mcp_renew.json()["result"]["isError"], json!(false));

    let mcp_release = post(
        cp.port,
        "/mcp",
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "release_reservation",
                "arguments": {"id": res_id}
            }
        }),
    )
    .await;
    assert_eq!(mcp_release.json()["result"]["isError"], json!(false));
    assert_eq!(
        get(cp.port, "/api/reservations")
            .await
            .json()
            .as_array()
            .unwrap()
            .len(),
        0
    );

    // Deleting a node cascades its reservations.
    assert_eq!(
        post(
            cp.port,
            "/api/nodes/spark/reservations",
            &json!({"owner": "merlina"})
        )
        .await
        .status,
        201
    );
    assert_eq!(
        delete(cp.port, "/api/nodes/spark?force=true").await.status,
        200
    );
    assert_eq!(
        get(cp.port, "/api/reservations")
            .await
            .json()
            .as_array()
            .unwrap()
            .len(),
        0
    );
}
