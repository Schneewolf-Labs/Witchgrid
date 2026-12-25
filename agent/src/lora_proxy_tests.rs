//! The member proxy against an in-test upstream and a private SQLite file.

use super::*;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use tokio::sync::mpsc;

static NEXT: AtomicU32 = AtomicU32::new(0);

struct Lab {
    root: PathBuf,
    db: PathBuf,
}

impl Lab {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "witchgrid-proxy-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&root).unwrap();
        let db = root.join("agent.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "create table services (id text primary key, profile text, model_path text, pid integer,
             port integer, log_path text, args_json text, started_at text, profile_json text,
             state text, share_key text, share_role text);",
        )
        .unwrap();
        Self { root, db }
    }

    fn insert(&self, id: &str, role: &str, port: u16, pid: u32, profile: &str, state: &str) {
        Connection::open(&self.db)
            .unwrap()
            .execute(
                "insert into services (id, profile, model_path, pid, port, log_path, args_json,
                 started_at, profile_json, state, share_key, share_role)
                 values (?, 'p', '/m', ?, ?, '/l', '[]', datetime('now'), ?, ?, 'g#k', ?)",
                rusqlite::params![id, pid, port, profile, state, role],
            )
            .unwrap();
    }

    fn set_state(&self, id: &str, state: &str) {
        Connection::open(&self.db)
            .unwrap()
            .execute("update services set state = ? where id = ?", [state, id])
            .unwrap();
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

const SERVER: &str =
    r#"{"binary":"llama-server","__shared_server":{"adapters":["/a.gguf","/b.gguf"]}}"#;
const MEMBER: &str =
    r#"{"share_group":"g","lora":[{"path":"/b.gguf","scale":0.5}],"extra_flags":["-a","bee"]}"#;
const PLAIN: &str = r#"{"share_group":"g","extra_flags":["--jinja"]}"#;

/// What the upstream saw: the request head and body.
type Seen = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

/// A one-shot-per-connection upstream: records each request, then answers
/// with `reply(head)`. `/sse` writes one frame, waits for `gate`, then ends.
async fn upstream(seen: Seen, mut gate: mpsc::Receiver<()>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0; 4096];
            let (head, body) = loop {
                let n = stream.read(&mut chunk).await.unwrap();
                buf.extend_from_slice(&chunk[..n]);
                if let Some(end) = find(&buf, b"\r\n\r\n") {
                    let head = String::from_utf8(buf[..end].to_vec()).unwrap();
                    let length = head
                        .lines()
                        .find_map(|l| l.strip_prefix("Content-Length: "))
                        .map_or(0, |n| n.parse::<usize>().unwrap());
                    while buf.len() < end + 4 + length {
                        let n = stream.read(&mut chunk).await.unwrap();
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    break (head, buf[end + 4..].to_vec());
                }
            };
            seen.lock().unwrap().push((head.clone(), body));
            if head.starts_with("POST /sse ") {
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: one\n\n",
                    )
                    .await
                    .unwrap();
                gate.recv().await;
                stream.write_all(b"data: two\n\n").await.unwrap();
            } else if head.starts_with("GET /v1/models ") {
                let body = r#"{"object":"list","data":[{"id":"/m","x":1.0}]}"#;
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
            } else {
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .await
                    .unwrap();
            }
        }
    });
    port
}

async fn send(port: u16, request: &[u8]) -> Vec<u8> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    stream.write_all(request).await.unwrap();
    let mut out = Vec::new();
    // A port that closes on a pending request resets the connection.
    let _ = stream.read_to_end(&mut out).await;
    out
}

fn body_of(response: &[u8]) -> String {
    let at = find(response, b"\r\n\r\n").unwrap();
    String::from_utf8(response[at + 4..].to_vec()).unwrap()
}

/// A member listener bound on port 0 and held until handed to [`serve`]:
/// no window where another process can take the port.
fn member_listener() -> (std::net::TcpListener, u16) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

/// A port that is reserved (bound) but never listening, so connecting to
/// it is refused for as long as the returned socket lives.
fn refusing_port() -> (tokio::net::TcpSocket, u16) {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = socket.local_addr().unwrap().port();
    (socket, port)
}

struct Running {
    lab: Lab,
    seen: Seen,
    gate: mpsc::Sender<()>,
    port: u16,
    task: JoinHandle<()>,
}

async fn running(member_profile: &str) -> Running {
    let lab = Lab::new();
    let seen = Seen::default();
    let (gate, rx) = mpsc::channel(1);
    let upstream_port = upstream(seen.clone(), rx).await;
    lab.insert("SERVER0001", "server", upstream_port, 1, SERVER, "running");
    let (listener, port) = member_listener();
    lab.insert(
        "MEMBER0001",
        "member",
        port,
        std::process::id(),
        member_profile,
        "running",
    );
    let task = serve(&Handle::current(), listener, lab.db.clone(), "MEMBER0001").unwrap();
    Running {
        lab,
        seen,
        gate,
        port,
        task,
    }
}

#[tokio::test]
async fn generation_posts_get_the_member_selection_as_the_last_key() {
    let r = running(MEMBER).await;
    let body = br#"{"prompt":"hi","lora":[{"id":1,"scale":9}]}"#;
    let request = format!(
        "POST /completion?q=1 HTTP/1.1\r\nHost: client\r\nX-Test: abc\r\nConnection: keep-alive\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    let response = send(r.port, &[request.as_bytes(), body].concat()).await;
    assert_eq!(body_of(&response), "ok");
    let seen = r.seen.lock().unwrap().clone();
    let (head, forwarded) = &seen[0];
    let expected = br#"{"prompt":"hi","lora":[{"id":1,"scale":9}],"lora":[{"id":0,"scale":0.0},{"id":1,"scale":0.5}]}"#;
    assert_eq!(forwarded, expected);
    assert_eq!(
        head,
        &format!(
            "POST /completion?q=1 HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Test: abc\r\nContent-Length: {}\r\nConnection: close",
            r.lab_upstream_port(),
            expected.len()
        )
    );
    r.task.abort();
}

impl Running {
    fn lab_upstream_port(&self) -> u16 {
        Connection::open(&self.lab.db)
            .unwrap()
            .query_row(
                "select port from services where id = 'SERVER0001'",
                [],
                |r| r.get(0),
            )
            .unwrap()
    }
}

#[tokio::test]
async fn bodyless_generation_and_chunked_expect_bodies_are_pinned() {
    let r = running(PLAIN).await;
    send(r.port, b"POST /v1/chat/completions HTTP/1.0\r\n\r\n").await;
    let chunked =
        b"POST /completion HTTP/1.1\r\nTransfer-Encoding: chunked\r\nExpect: 100-continue\r\n\r\n\
        4;ext=1\r\n{\"a\"\r\n3\r\n:1}\r\n0\r\nTrailer: x\r\n\r\n";
    let response = send(r.port, chunked).await;
    assert!(response.starts_with(b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK"));
    let tokenize = "{\"content\":\"héllo\"}  ";
    let request = format!(
        "POST /tokenize HTTP/1.1\r\nContent-Length: {}\r\n\r\n{tokenize}",
        tokenize.len()
    );
    send(r.port, request.as_bytes()).await;
    let seen = r.seen.lock().unwrap().clone();
    assert!(
        seen[0]
            .0
            .starts_with("POST /v1/chat/completions HTTP/1.0\r\n")
    );
    let none = br#"{"lora":[{"id":0,"scale":0.0},{"id":1,"scale":0.0}]}"#;
    assert_eq!(seen[0].1, none);
    assert_eq!(
        seen[1].1,
        br#"{"a":1,"lora":[{"id":0,"scale":0.0},{"id":1,"scale":0.0}]}"#
    );
    // A non-generation body passes through byte-identical.
    assert_eq!(seen[2].1, tokenize.as_bytes());
    r.task.abort();
}

#[tokio::test]
async fn alias_rewrite_and_raw_passthrough_without_alias() {
    let r = running(MEMBER).await;
    let response = send(r.port, b"GET /v1/models HTTP/1.1\r\n\r\n").await;
    let text = String::from_utf8(response).unwrap();
    let body = r#"{"object":"list","data":[{"id":"bee","x":1}]}"#;
    assert_eq!(
        text,
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    );
    r.task.abort();
    let r = running(PLAIN).await;
    let response = send(r.port, b"GET /v1/models HTTP/1.1\r\n\r\n").await;
    assert!(
        String::from_utf8(response)
            .unwrap()
            .ends_with(r#"{"id":"/m","x":1.0}]}"#)
    );
    r.task.abort();
}

#[tokio::test]
async fn sse_relays_each_chunk_before_upstream_finishes() {
    let r = running(MEMBER).await;
    let mut client = TcpStream::connect(("127.0.0.1", r.port)).await.unwrap();
    client
        .write_all(b"POST /sse HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}")
        .await
        .unwrap();
    let mut got = Vec::new();
    let mut chunk = [0; 1024];
    // The first frame must arrive while the upstream is still blocked.
    while find(&got, b"data: one\n\n").is_none() {
        let n = timeout(Duration::from_secs(5), client.read(&mut chunk))
            .await
            .expect("first frame relayed before upstream finished")
            .unwrap();
        assert_ne!(n, 0);
        got.extend_from_slice(&chunk[..n]);
    }
    assert!(find(&got, b"data: two").is_none());
    r.gate.send(()).await.unwrap();
    client.read_to_end(&mut got).await.unwrap();
    assert!(got.ends_with(b"data: one\n\ndata: two\n\n"));
    r.task.abort();
}

#[tokio::test]
async fn blocked_probe_stopped_and_loading_answers() {
    let r = running(MEMBER).await;
    let response = send(
        r.port,
        b"POST /lora-adapters HTTP/1.1\r\nContent-Length: 2\r\n\r\n[]",
    )
    .await;
    assert!(response.starts_with(b"HTTP/1.1 403 Forbidden\r\n"));
    assert!(body_of(&response).starts_with(r#"{"error":"POST /lora-adapters is disabled"#));
    let response = send(r.port, b"POST /slots/0?action=restore HTTP/1.1\r\n\r\n").await;
    assert!(response.starts_with(b"HTTP/1.1 403 Forbidden\r\n"));
    // Members cannot mutate adapters: nothing reached the upstream.
    assert!(r.seen.lock().unwrap().is_empty());

    let response = send(
        r.port,
        format!("GET {PROBE_PATH} HTTP/1.1\r\n\r\n").as_bytes(),
    )
    .await;
    assert_eq!(
        body_of(&response),
        format!(
            "{{\"member_id\":\"MEMBER0001\",\"agent_pid\":{}}}",
            std::process::id()
        )
    );

    r.lab.set_state("SERVER0001", "stopped");
    let response = send(r.port, b"GET /health HTTP/1.1\r\n\r\n").await;
    let loading = r#"{"error":{"code":503,"message":"Loading model","type":"unavailable_error","witchgrid":"shared llama-server for this member is not running"}}"#;
    assert_eq!(
        String::from_utf8(response).unwrap(),
        format!(
            "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json; charset=utf-8\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{loading}",
            loading.len()
        )
    );
    let response = send(r.port, b"POST /lora-adapters HTTP/1.1\r\n\r\n").await;
    assert!(response.starts_with(b"HTTP/1.1 403 "));

    r.lab.set_state("MEMBER0001", "stopped");
    let response = send(r.port, b"GET /health HTTP/1.1\r\n\r\n").await;
    // The accept loop sees the member is no longer ours and closes the port.
    assert!(response.is_empty() || response.starts_with(b"HTTP/1.1 503"));
    timeout(Duration::from_secs(3), r.task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn malformed_requests() {
    let r = running(MEMBER).await;
    let response = send(
        r.port,
        b"POST /completion HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n",
    )
    .await;
    assert_eq!(body_of(&response), r#"{"error":"bad chunk size 'zz'"}"#);
    let response = send(
        r.port,
        b"POST /completion HTTP/1.1\r\nContent-Length: 99999999\r\n\r\n",
    )
    .await;
    assert_eq!(body_of(&response), r#"{"error":"body too large"}"#);
    let response = send(r.port, b"GARBAGE\r\n\r\n").await;
    assert!(response.is_empty());
    r.task.abort();
}

#[tokio::test]
async fn unreachable_upstream_reports_loading() {
    let lab = Lab::new();
    let (_refusing, upstream_port) = refusing_port();
    lab.insert("SERVER0001", "server", upstream_port, 1, SERVER, "running");
    let (listener, port) = member_listener();
    lab.insert(
        "MEMBER0001",
        "member",
        port,
        std::process::id(),
        MEMBER,
        "running",
    );
    let task = serve(&Handle::current(), listener, lab.db.clone(), "MEMBER0001").unwrap();
    let response = send(port, b"GET /health HTTP/1.1\r\n\r\n").await;
    assert!(
        body_of(&response)
            .ends_with(r#""witchgrid":"shared llama-server not accepting connections yet"}}"#)
    );
    // A second bind of the same member port fails synchronously.
    assert!(
        start(
            &Handle::current(),
            "127.0.0.1".parse().unwrap(),
            lab.db.clone(),
            "MEMBER0001",
            port
        )
        .is_err()
    );
    task.abort();
}

#[tokio::test]
async fn unpinnable_generation_bodies_fail_closed() {
    let r = running(MEMBER).await;
    let expected = format!(
        "{{\"error\":{}}}",
        serde_json::Value::String(UNPINNABLE_BODY.to_owned())
    );
    for body in [
        &b"[1,2]"[..],
        b"\"text\"",
        b"   ",
        b"{\"prompt\":\"\xff\"}",
        b"{\"s\":\"\\ud800\"}",
        b"{\"prompt\":",
    ] {
        for target in ["/completion", "/v1/chat/completions", "/infill"] {
            let request = format!(
                "POST {target} HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            let response = send(r.port, &[request.as_bytes(), body].concat()).await;
            assert!(
                response.starts_with(b"HTTP/1.1 400 Bad Request\r\n"),
                "{target} {body:?}"
            );
            assert_eq!(body_of(&response), expected);
        }
    }
    // Nothing reached the upstream; a pinnable body still does.
    assert!(r.seen.lock().unwrap().is_empty());
    let request = b"POST /completion HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}";
    assert_eq!(body_of(&send(r.port, request).await), "ok");
    // Non-generation targets keep raw passthrough.
    let request = b"POST /tokenize HTTP/1.1\r\nContent-Length: 5\r\n\r\n[1,2]";
    assert_eq!(body_of(&send(r.port, request).await), "ok");
    let seen = r.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1].1, b"[1,2]");
    r.task.abort();
}

/// Review r31 M1: a percent-encoded member path never reaches llama-server,
/// whichever spelling hides `/lora-adapters` or a generation path.
#[tokio::test]
async fn percent_encoded_paths_are_refused_before_the_upstream() {
    let r = running(MEMBER).await;
    let expected = format!(
        "{{\"error\":{}}}",
        serde_json::Value::String(ENCODED_PATH.to_owned())
    );
    for target in [
        "/lora%2Dadapters",
        "/lora%2dadapters",
        "/lora%252Dadapters",
        "/lora%u002Dadapters?x=1",
        "/slots%2F0?action=restore",
        "/v1/chat/completion%73",
        "/v1%2Fchat%2Fcompletions",
        "/completion%3F",
    ] {
        let body = br#"{"lora":[{"id":0,"scale":1}]}"#;
        let request = format!(
            "POST {target} HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        let response = send(r.port, &[request.as_bytes(), body].concat()).await;
        assert!(
            response.starts_with(b"HTTP/1.1 400 Bad Request\r\n"),
            "{target}: {}",
            String::from_utf8_lossy(&response)
        );
        assert_eq!(body_of(&response), expected, "{target}");
    }
    assert!(r.seen.lock().unwrap().is_empty());
    // A `%` httplib keeps as written, and `+`, pass through unchanged.
    let response = send(r.port, b"POST /tokenize%zz+x?q=%2D HTTP/1.1\r\n\r\n").await;
    assert_eq!(body_of(&response), "ok");
    let seen = r.seen.lock().unwrap().clone();
    assert!(seen[0].0.starts_with("POST /tokenize%zz+x?q=%2D HTTP/1.1"));
    r.task.abort();
}

/// Review r31 #7: a head with a CR, LF or NUL inside a line, or a header
/// name that is not an RFC 9110 token, is a 400 and nothing is forwarded.
#[tokio::test]
async fn control_bytes_and_non_token_header_names_are_refused() {
    let r = running(MEMBER).await;
    let expected = format!(
        "{{\"error\":{}}}",
        serde_json::Value::String(INVALID_HEAD.to_owned())
    );
    let heads: [&[u8]; 12] = [
        // Bare LF smuggling a second header into the value.
        b"POST /tokenize HTTP/1.1\r\nX-A: a\nContent-Length: 0\r\n\r\n",
        // Bare LF at the end of a value (trim would hide it).
        b"POST /tokenize HTTP/1.1\r\nX-A: a\n\r\n\r\n",
        // Bare LF in a line with no colon.
        b"POST /tokenize HTTP/1.1\r\njunk\nX-B: b\r\n\r\n",
        // Bare CR in a value.
        b"POST /tokenize HTTP/1.1\r\nX-A: a\rX-B: b\r\n\r\n",
        // NUL in a value and in a name.
        b"POST /tokenize HTTP/1.1\r\nX-A: a\0b\r\n\r\n",
        b"POST /tokenize HTTP/1.1\r\nX-\0A: a\r\n\r\n",
        // Control bytes in the request line.
        b"POST /tokenize\nX-Evil: 1 HTTP/1.1\r\n\r\n",
        b"POST /tok\0enize HTTP/1.1\r\n\r\n",
        // Non-token names.
        b"POST /tokenize HTTP/1.1\r\nX A: a\r\n\r\n",
        b"POST /tokenize HTTP/1.1\r\nX(A): a\r\n\r\n",
        b"POST /tokenize HTTP/1.1\r\nX-\xc3\xa9: a\r\n\r\n",
        b"POST /tokenize HTTP/1.1\r\nX\"A: a\r\n\r\n",
    ];
    for head in heads {
        let response = send(r.port, head).await;
        let shown = String::from_utf8_lossy(head);
        assert!(
            response.starts_with(b"HTTP/1.1 400 Bad Request\r\n"),
            "{shown:?}: {}",
            String::from_utf8_lossy(&response)
        );
        assert_eq!(body_of(&response), expected, "{shown:?}");
    }
    assert!(r.seen.lock().unwrap().is_empty());
    // Every tchar is a valid name; a tab inside a value is fine.
    let response = send(
        r.port,
        b"POST /tokenize HTTP/1.1\r\nX-!#$%&'*+-.^_`|~09az: a\tb\r\n\r\n",
    )
    .await;
    assert_eq!(body_of(&response), "ok");
    let seen = r.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert!(
        seen[0].0.contains("\r\nX-!#$%&'*+-.^_`|~09az: a\tb\r\n"),
        "{}",
        seen[0].0
    );
    r.task.abort();
}

/// An early 400 (sent before the request was fully read) must reach a
/// client that is still uploading. Closing with unread bytes in the
/// receive buffer makes the kernel answer with RST, which can discard the
/// response before the client reads it (reliably so on macOS); the proxy
/// lingers, draining a bounded amount, so the client sees the 400 and EOF.
#[tokio::test]
async fn early_errors_reach_a_client_that_keeps_uploading() {
    let r = running(MEMBER).await;
    let cases: [(&[u8], &str); 3] = [
        (
            b"POST /tokenize HTTP/1.1\r\nContent-Length: 70000000\r\n\r\n",
            "body too large",
        ),
        (
            b"POST /tokenize HTTP/1.1\r\nX-A: a\nB: b\r\nContent-Length: 70000000\r\n\r\n",
            INVALID_HEAD,
        ),
        (
            b"POST /tokenize HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n",
            "bad chunk size 'zz'",
        ),
    ];
    for (head, error) in cases {
        for _ in 0..5 {
            let stream = TcpStream::connect(("127.0.0.1", r.port)).await.unwrap();
            let (mut rd, mut wr) = stream.into_split();
            wr.write_all(head).await.unwrap();
            // Keep uploading after the head, as a client streaming a big
            // body does; stop on the first write error.
            let writer = tokio::spawn(async move {
                let data = vec![b'x'; 256 * 1024];
                let mut sent = 0usize;
                while wr.write_all(&data).await.is_ok() {
                    sent += data.len();
                }
                sent
            });
            let mut got = Vec::new();
            let read = timeout(Duration::from_secs(10), rd.read_to_end(&mut got)).await;
            // A clean EOF, not ECONNRESET: the proxy half-closed and
            // drained instead of closing on unread bytes.
            assert!(matches!(read, Ok(Ok(_))), "{error}: {read:?}");
            assert!(
                got.starts_with(b"HTTP/1.1 400 Bad Request\r\n"),
                "{error}: {:?}",
                String::from_utf8_lossy(&got)
            );
            assert_eq!(
                body_of(&got),
                format!("{{\"error\":{}}}", serde_json::Value::String(error.into()))
            );
            // The drain is bounded: a client that never stops uploading is
            // cut off after the byte or time cap, not served forever.
            let sent = timeout(Duration::from_secs(10), writer)
                .await
                .expect("the proxy kept draining an endless upload")
                .unwrap();
            assert!(sent < 64 << 20, "{sent} bytes drained");
        }
    }
    assert!(r.seen.lock().unwrap().is_empty());
    r.task.abort();
}

/// Review r31 M2: the chunked reader is bounded in body, extension and
/// trailer bytes, and the whole request has a read deadline.
#[tokio::test]
async fn chunked_bodies_extensions_trailers_and_slow_clients_are_bounded() {
    let r = running(MEMBER).await;
    let chunked = b"POST /tokenize HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n";
    // An oversized chunked body: 65 chunks of 1 MiB → the proxy's 400.
    let mut client = TcpStream::connect(("127.0.0.1", r.port)).await.unwrap();
    client.write_all(chunked).await.unwrap();
    let data = vec![b'x'; 1 << 20];
    for _ in 0..65 {
        let frame = [b"100000\r\n".as_slice(), &data, b"\r\n"].concat();
        if client.write_all(&frame).await.is_err() {
            break;
        }
    }
    let mut got = Vec::new();
    let _ = client.read_to_end(&mut got).await;
    assert!(got.starts_with(b"HTTP/1.1 400 Bad Request\r\n"));
    assert_eq!(body_of(&got), r#"{"error":"body too large"}"#);

    // Huge trailer section, made of short lines.
    let trailer = b"a: b\r\n".repeat(MAX_CHUNK_META_BYTES / 6 + 1);
    let request = [chunked.as_slice(), b"1\r\nX\r\n0\r\n", &trailer, b"\r\n"].concat();
    let got = send(r.port, &request).await;
    assert!(got.starts_with(b"HTTP/1.1 400 Bad Request\r\n"));
    assert_eq!(
        body_of(&got),
        r#"{"error":"chunk extensions or trailers too large"}"#
    );
    // Repeated big chunk extensions.
    let ext = vec![b'e'; 60000];
    let mut request = chunked.to_vec();
    for _ in 0..3 {
        request.extend_from_slice(&[b"1;".as_slice(), &ext, b"\r\nX\r\n"].concat());
    }
    let got = send(r.port, &request).await;
    assert_eq!(
        body_of(&got),
        r#"{"error":"chunk extensions or trailers too large"}"#
    );
    // Small extensions and trailers still pass, and none of the above did.
    let request = [chunked.as_slice(), b"2;name=v\r\nok\r\n0\r\nX-T: 1\r\n\r\n"].concat();
    assert_eq!(body_of(&send(r.port, &request).await), "ok");
    {
        let seen = r.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].1, b"ok");
    }

    // Slow drip: one byte well inside the per-read timeout, forever.
    let mut client = TcpStream::connect(("127.0.0.1", r.port)).await.unwrap();
    client.write_all(chunked).await.unwrap();
    let started = tokio::time::Instant::now();
    let mut got = Vec::new();
    let closed = loop {
        if client.write_all(b"1\r\nX\r\n").await.is_err() {
            break true;
        }
        let mut byte = [0; 1];
        match timeout(Duration::from_millis(200), client.read(&mut byte)).await {
            Ok(Ok(0) | Err(_)) => break true,
            Ok(Ok(n)) => got.extend_from_slice(&byte[..n]),
            Err(_) => {}
        }
        if started.elapsed() > REQUEST_DEADLINE * 3 {
            break false;
        }
    };
    assert!(closed, "a dripping client was never cut off");
    assert!(got.is_empty(), "no response for a timed-out request");
    assert!(started.elapsed() >= REQUEST_DEADLINE);
    assert_eq!(r.seen.lock().unwrap().len(), 1);
    r.task.abort();
}

/// `MAX_CONNECTIONS` idle clients fill the member port; the next client
/// waits in the backlog (not reset, not served) until one of them leaves.
#[tokio::test]
async fn connections_past_the_cap_wait_for_a_free_slot() {
    let r = running(MEMBER).await;
    let mut idle = Vec::new();
    for _ in 0..MAX_CONNECTIONS {
        idle.push(TcpStream::connect(("127.0.0.1", r.port)).await.unwrap());
    }
    // Let the accept loop take every idle connection.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut extra = TcpStream::connect(("127.0.0.1", r.port)).await.unwrap();
    extra
        .write_all(format!("GET {PROBE_PATH} HTTP/1.1\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut got = Vec::new();
    // Well under REQUEST_DEADLINE, so no idle worker has given up yet.
    let early = timeout(Duration::from_millis(500), extra.read_to_end(&mut got)).await;
    assert!(early.is_err(), "served past the cap: {got:?}");
    // One idle client leaves: its worker sees EOF and frees the slot.
    idle.pop();
    timeout(Duration::from_secs(5), extra.read_to_end(&mut got))
        .await
        .expect("the waiting client was never served")
        .unwrap();
    assert_eq!(
        body_of(&got),
        format!(
            "{{\"member_id\":\"MEMBER0001\",\"agent_pid\":{}}}",
            std::process::id()
        )
    );
    r.task.abort();
}
