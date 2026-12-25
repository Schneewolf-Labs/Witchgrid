//! v0.9.7 `agent/lora_proxy.hml`: the member-port proxy for shared-base
//! LoRA serving. A sharing profile keeps its own port; the agent listens
//! there and forwards every request to the shared llama-server on
//! loopback, byte for byte, except:
//!   - generation POSTs with a JSON-object body get the member's `lora`
//!     selection appended (override policy, `lora_share::inject_lora`)
//!   - GET /v1/models, /models, /props are rewritten to the member's alias
//!   - POST /lora-adapters and POST /slots/* are refused (403)
//!   - GET /__witchgrid/lora-proxy is answered here (liveness probe)
//!
//! HTTP/1.1 at the byte level: the request head is rebuilt (hop-by-hop
//! headers dropped, `Connection: close`, a fresh Content-Length) and the
//! response is relayed as it arrives, so chunked framing and SSE pass
//! through unbuffered. One request per connection. State is read from
//! SQLite on every request (member row → server row), so a shared server
//! restart is picked up by the very next request.

use crate::lora_share::{
    ENCODED_PATH, blocked_reason, concat, inject_lora, is_alias_rewrite, is_injectable,
    path_is_encoded, profile_adapters, profile_alias, rewrite_alias_json, selection_for,
    selection_json, strip_query, to_i32,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{Value, json};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;
use tokio::time::timeout;

pub const PROBE_PATH: &str = "/__witchgrid/lora-proxy";

const READ_CHUNK: usize = 65536;
const CLIENT_TIMEOUT: Duration = Duration::from_secs(60);
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(1800);
const MAX_HEADER_BYTES: usize = 65536;
const MAX_BODY_BYTES: usize = 67_108_864;
/// Chunk extensions plus trailer lines (with their CRLFs) per request.
/// Nothing on a member port uses either; 64 KiB matches the head cap.
const MAX_CHUNK_META_BYTES: usize = 65536;
/// Every byte read for one request: head, body and chunk framing. The body
/// keeps the proxy's 64 MiB cap (the same one Content-Length gets, sized
/// for base64 media in generation bodies); framing gets 1/8 of that on top,
/// which 4 KiB chunks need only 0.2% of. With `Reader` dropping consumed
/// bytes this bounds a connection's memory at about 2× the body cap.
const MAX_REQUEST_BYTES: usize = MAX_HEADER_BYTES + MAX_BODY_BYTES + MAX_BODY_BYTES / 8;
/// Reading one request, head to last chunk, must finish within this. The
/// per-read `CLIENT_TIMEOUT` alone lets a client drip a byte a minute
/// forever. 300 s still carries the 64 MiB body cap at ~250 KiB/s.
#[cfg(not(test))]
const REQUEST_DEADLINE: Duration = Duration::from_secs(300);
#[cfg(test)]
const REQUEST_DEADLINE: Duration = Duration::from_secs(2);
/// Connections one member port serves at once. Each one can hold up to
/// ~2× `MAX_BODY_BYTES` for `REQUEST_DEADLINE` (plus an upstream relay), and
/// each accept costs a SQLite lookup, so the port takes no more than this;
/// further clients wait in the kernel's listen backlog until a slot frees.
#[cfg(not(test))]
const MAX_CONNECTIONS: usize = 256;
#[cfg(test)]
const MAX_CONNECTIONS: usize = 4;
const HOP_BY_HOP: [&[u8]; 10] = [
    b"connection",
    b"keep-alive",
    b"proxy-connection",
    b"transfer-encoding",
    b"te",
    b"trailer",
    b"upgrade",
    b"content-length",
    b"host",
    b"expect",
];

/// Per-member constants shared by the accept loop and its workers.
struct Member {
    db: PathBuf,
    id: String,
    agent_pid: u32,
}

/// Bind the member port and serve it on a task owned by the agent. The
/// bind happens here, synchronously, so a port that can't be bound is the
/// caller's error (a spawn error at join time).
pub fn start(
    handle: &Handle,
    bind: IpAddr,
    db: PathBuf,
    id: &str,
    port: u16,
) -> io::Result<JoinHandle<()>> {
    let listener = std::net::TcpListener::bind(SocketAddr::new(bind, port))?;
    serve(handle, listener, db, id)
}

/// Serve an already-bound member listener. Split out of [`start`] so a
/// caller that reserved the port by holding the listener (tests binding
/// port 0) hands it over without a drop-and-rebind race.
pub fn serve(
    handle: &Handle,
    listener: std::net::TcpListener,
    db: PathBuf,
    id: &str,
) -> io::Result<JoinHandle<()>> {
    let port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;
    let listener = {
        let _runtime = handle.enter();
        TcpListener::from_std(listener)?
    };
    let member = Arc::new(Member {
        db,
        id: id.to_owned(),
        agent_pid: std::process::id(),
    });
    eprintln!("[lora-proxy] member {} listening on :{port}", short(id));
    Ok(handle.spawn(accept_loop(listener, member, port)))
}

fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

async fn accept_loop(listener: TcpListener, member: Arc<Member>, port: u16) {
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    loop {
        // Backpressure: at the cap, stop accepting until a worker finishes.
        // The semaphore is never closed, so acquiring cannot fail.
        let Ok(permit) = slots.clone().acquire_owned().await else {
            break;
        };
        match listener.accept().await {
            Ok((stream, _)) => {
                if !still_ours(&member).await {
                    break;
                }
                let member = member.clone();
                tokio::spawn(async move {
                    // Held for the worker's lifetime, released on return.
                    let _permit = permit;
                    if let Err(error) = handle_one(stream, &member).await {
                        eprintln!("[lora-proxy] {}: {error}", short(&member.id));
                    }
                });
            }
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if !still_ours(&member).await {
                    break;
                }
            }
        }
    }
    eprintln!(
        "[lora-proxy] member {} port {port} closed",
        short(&member.id)
    );
}

fn open_db(path: &PathBuf) -> rusqlite::Result<Connection> {
    // Read-write without create: the agent's database must already exist,
    // and only selects run here.
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.busy_timeout(Duration::from_secs(5))?;
    Ok(db)
}

async fn blocking<T: Send + 'static>(
    member: &Arc<Member>,
    work: impl FnOnce(&Member, &Connection) -> rusqlite::Result<T> + Send + 'static,
) -> io::Result<T> {
    let member = member.clone();
    tokio::task::spawn_blocking(move || {
        let db = open_db(&member.db)?;
        work(&member, &db)
    })
    .await
    .map_err(io::Error::other)?
    .map_err(io::Error::other)
}

/// `member_still_ours`: the member row is running and its pid is ours. A
/// database error keeps serving (the next request reports it).
async fn still_ours(member: &Arc<Member>) -> bool {
    blocking(member, |m, db| {
        let pid: Option<i64> = db
            .query_row(
                "select pid from services where id = ? and state = 'running' and share_role = 'member'",
                [&m.id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(pid == Some(i64::from(m.agent_pid)))
    })
    .await
    .unwrap_or(true)
}

enum Context {
    Stopped,
    NoServer,
    Ready {
        port: u16,
        selection: String,
        alias: Option<String>,
    },
}

fn parse_or_null(text: Option<String>) -> Value {
    text.and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Value::Null)
}

/// `member_context`: where the shared server is and what to inject.
fn member_context(member: &Member, db: &Connection) -> rusqlite::Result<Result<Context, String>> {
    let row: Option<(Option<String>, Option<String>)> = db
        .query_row(
            "select id, profile, port, profile_json, share_key, pid from services \
             where id = ? and state = 'running' and share_role = 'member'",
            [&member.id],
            |row| Ok((row.get(3)?, row.get(4)?)),
        )
        .optional()?;
    let Some((profile_json, key)) = row else {
        return Ok(Ok(Context::Stopped));
    };
    let profile = parse_or_null(profile_json);
    let server: Option<(i64, Option<String>)> = db
        .query_row(
            "select id, port, pid, profile_json from services \
             where share_key = ? and share_role = 'server' and state = 'running' \
             order by started_at desc limit 1",
            [&key],
            |row| Ok((row.get(1)?, row.get(3)?)),
        )
        .optional()?;
    let Some((port, server_json)) = server else {
        return Ok(Ok(Context::NoServer));
    };
    let server_profile = parse_or_null(server_json);
    let adapters: Vec<String> = server_profile["__shared_server"]["adapters"]
        .as_array()
        .map(|items| items.iter().map(concat).collect())
        .unwrap_or_default();
    let mine = profile_adapters(&profile).unwrap_or_default();
    let alias = match profile_alias(&profile) {
        Ok(alias) => alias,
        Err(error) => return Ok(Err(error)),
    };
    Ok(Ok(Context::Ready {
        port: u16::try_from(port).unwrap_or(0),
        selection: selection_json(&selection_for(&adapters, &mine)),
        alias,
    }))
}

// ── request parsing ─────────────────────────────────────────────────

struct Header {
    name: Vec<u8>,
    key: Vec<u8>,
    value: Vec<u8>,
}

struct Request {
    method: String,
    target: String,
    raw_target: Vec<u8>,
    version: Vec<u8>,
    headers: Vec<Header>,
    body: Vec<u8>,
    has_body: bool,
}

struct Reader<'a> {
    stream: &'a mut TcpStream,
    buf: Vec<u8>,
    pos: usize,
    eof: bool,
    /// Bytes read from the client for this request so far.
    total: usize,
}

impl Reader<'_> {
    /// Read more. Ok(false): the client closed or went quiet. Consumed
    /// bytes are dropped first, so `buf` holds only what is still unread.
    async fn fill(&mut self) -> Result<bool, String> {
        if self.eof {
            return Ok(false);
        }
        if self.pos > 0 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        let mut chunk = vec![0; READ_CHUNK];
        match timeout(CLIENT_TIMEOUT, self.stream.read(&mut chunk)).await {
            Ok(Ok(n)) if n > 0 => {
                self.total += n;
                if self.total > MAX_REQUEST_BYTES {
                    return Err("request too large".to_owned());
                }
                self.buf.extend_from_slice(&chunk[..n]);
                Ok(true)
            }
            _ => {
                self.eof = true;
                Ok(false)
            }
        }
    }

    async fn line(&mut self) -> Result<Option<Vec<u8>>, String> {
        loop {
            if let Some(at) = find(&self.buf[self.pos..], b"\r\n") {
                let line = self.buf[self.pos..self.pos + at].to_vec();
                self.pos += at + 2;
                return Ok(Some(line));
            }
            if self.buf.len() - self.pos > MAX_HEADER_BYTES {
                return Err("line too long".to_owned());
            }
            if !self.fill().await? {
                return Ok(None);
            }
        }
    }

    async fn need(&mut self, n: usize) -> Result<bool, String> {
        while self.buf.len() - self.pos < n {
            if !self.fill().await? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn trim(bytes: &[u8]) -> &[u8] {
    let space = |b: &u8| b.is_ascii_whitespace() || *b == 0x0b;
    let start = bytes.iter().position(|b| !space(b)).unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !space(b))
        .map_or(start, |i| i + 1);
    &bytes[start..end.max(start)]
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn header<'a>(headers: &'a [Header], key: &[u8]) -> Option<&'a [u8]> {
    headers
        .iter()
        .find(|h| h.key == key)
        .map(|h| h.value.as_slice())
}

fn int(value: &[u8]) -> Result<i64, String> {
    to_i32(&Value::String(text(value)))
}

fn parse_hex(digits: &[u8]) -> Result<usize, String> {
    let mut value: usize = 0;
    for digit in digits.to_ascii_lowercase() {
        let d = match digit {
            b'0'..=b'9' => digit - b'0',
            b'a'..=b'f' => digit - b'a' + 10,
            _ => return Err(format!("bad chunk size '{}'", text(digits))),
        };
        value = value.saturating_mul(16).saturating_add(usize::from(d));
    }
    Ok(value)
}

/// The 400 text for a request head this proxy will not forward: a CR, LF
/// or NUL inside a line, or a header name that is not a token.
pub(crate) const INVALID_HEAD: &str = "invalid request head";

/// RFC 9110 `token`: one or more `tchar`.
fn is_token(name: &[u8]) -> bool {
    !name.is_empty()
        && name
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// `read_request`: one request, or None when the client closed or sent a
/// malformed head. Err carries the text of the release's 400 response.
async fn read_request(stream: &mut TcpStream) -> Result<Option<Request>, String> {
    let mut rd = Reader {
        stream,
        buf: Vec::with_capacity(16384),
        pos: 0,
        eof: false,
        total: 0,
    };
    let head_end = loop {
        if let Some(at) = find(&rd.buf, b"\r\n\r\n") {
            break at;
        }
        if rd.buf.len() > MAX_HEADER_BYTES || !rd.fill().await? {
            return Ok(None);
        }
    };
    let head = rd.buf[..head_end].to_vec();
    rd.pos = head_end + 4;
    // Review r31 #7: the head is split on CRLF only and forwarded nearly
    // verbatim, so a bare CR or LF (or a NUL) left inside a line could
    // read as a line break to an upstream that accepts LF endings. Refuse
    // the request before anything is forwarded.
    let lines = split_crlf(&head);
    if lines
        .iter()
        .any(|line| line.iter().any(|&b| matches!(b, b'\r' | b'\n' | 0)))
    {
        return Err(INVALID_HEAD.to_owned());
    }
    let mut lines = lines.into_iter();
    let request_line: Vec<&[u8]> = lines
        .next()
        .unwrap_or_default()
        .split(|&b| b == b' ')
        .collect();
    if request_line.len() < 3 {
        return Ok(None);
    }
    let headers: Vec<Header> = lines
        .filter_map(|line| {
            let colon = line.iter().position(|&b| b == b':').filter(|&c| c > 0)?;
            let name = trim(&line[..colon]).to_vec();
            Some(Header {
                key: name.to_ascii_lowercase(),
                name,
                value: trim(&line[colon + 1..]).to_vec(),
            })
        })
        .collect();
    // Every forwarded name must be an RFC 9110 token.
    if headers.iter().any(|h| !is_token(&h.name)) {
        return Err(INVALID_HEAD.to_owned());
    }
    let mut request = Request {
        method: text(request_line[0]),
        target: text(request_line[1]),
        raw_target: request_line[1].to_vec(),
        version: request_line[request_line.len() - 1].to_vec(),
        body: Vec::new(),
        has_body: false,
        headers,
    };
    let lower = |key: &[u8]| header(&request.headers, key).map(<[u8]>::to_ascii_lowercase);
    let chunked = lower(b"transfer-encoding").is_some_and(|te| find(&te, b"chunked").is_some());
    let length = header(&request.headers, b"content-length").map(<[u8]>::to_vec);
    let wants_body = chunked
        || length
            .as_deref()
            .map(int)
            .transpose()?
            .is_some_and(|n| n > 0);
    if wants_body && lower(b"expect").as_deref() == Some(b"100-continue") {
        write_all(rd.stream, b"HTTP/1.1 100 Continue\r\n\r\n")
            .await
            .map_err(|e| e.to_string())?;
    }
    if chunked {
        request.has_body = true;
        // Chunk extensions and trailers are read and dropped; they count
        // against MAX_CHUNK_META_BYTES so neither can grow without bound.
        let mut meta = 0usize;
        let mut add_meta = |n: usize| {
            meta = meta.saturating_add(n);
            if meta > MAX_CHUNK_META_BYTES {
                Err("chunk extensions or trailers too large".to_owned())
            } else {
                Ok(())
            }
        };
        loop {
            let Some(size_line) = rd.line().await? else {
                return Ok(None);
            };
            let mut parts = size_line.splitn(2, |&b| b == b';');
            let digits = parts.next().unwrap_or_default();
            add_meta(parts.next().map_or(0, <[u8]>::len))?;
            let size = parse_hex(trim(digits))?;
            if size == 0 {
                // Trailers until the blank line.
                loop {
                    let Some(trailer) = rd.line().await? else {
                        return Ok(None);
                    };
                    if trailer.is_empty() {
                        break;
                    }
                    add_meta(trailer.len() + 2)?;
                }
                break;
            }
            if request.body.len().saturating_add(size) > MAX_BODY_BYTES {
                return Err("body too large".to_owned());
            }
            if !rd.need(size + 2).await? {
                return Ok(None);
            }
            request
                .body
                .extend_from_slice(&rd.buf[rd.pos..rd.pos + size]);
            rd.pos += size + 2;
        }
    } else if let Some(length) = length {
        let n = int(&length)?;
        if n > MAX_BODY_BYTES as i64 {
            return Err("body too large".to_owned());
        }
        request.has_body = true;
        if n > 0 {
            let n = n as usize;
            if !rd.need(n).await? {
                return Ok(None);
            }
            request.body.extend_from_slice(&rd.buf[rd.pos..rd.pos + n]);
        }
    }
    Ok(Some(request))
}

// ── responses generated by the proxy itself ─────────────────────────

async fn write_all(stream: &mut TcpStream, data: &[u8]) -> io::Result<()> {
    timeout(CLIENT_TIMEOUT, stream.write_all(data))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "write timed out"))?
}

async fn simple_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    body: &str,
) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    write_all(stream, head.as_bytes()).await?;
    write_all(stream, body.as_bytes()).await?;
    linger_close(stream).await;
    Ok(())
}

/// Most bytes [`linger_close`] reads and discards.
const LINGER_BYTES: usize = 4 << 20;
/// Longest [`linger_close`] waits for the client to finish.
const LINGER_TIME: Duration = Duration::from_secs(2);

/// Every response the proxy writes itself ends the connection, often
/// before the client has finished sending (a body over the limit, a bad
/// head or chunk, a refused path). Closing a socket whose receive buffer
/// still holds unread bytes makes the kernel send RST instead of FIN, and
/// the client's stack may then drop the response it has not read yet
/// (macOS does; Linux keeps it but reports ECONNRESET). So half-close,
/// then read and discard until the client closes, [`LINGER_BYTES`] or
/// [`LINGER_TIME`], whichever comes first. Runs in the connection's own
/// task; the caller drops the socket afterwards.
async fn linger_close(stream: &mut TcpStream) {
    if stream.shutdown().await.is_err() {
        return;
    }
    let mut buf = vec![0; READ_CHUNK];
    let mut drained = 0usize;
    let _ = timeout(LINGER_TIME, async {
        while drained < LINGER_BYTES {
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => drained += n,
            }
        }
    })
    .await;
}

/// The shape llama-server answers with while its model loads.
async fn loading_response(stream: &mut TcpStream, why: &str) -> io::Result<()> {
    let body = format!(
        "{{\"error\":{{\"code\":503,\"message\":\"Loading model\",\"type\":\"unavailable_error\",\
         \"witchgrid\":{}}}}}",
        Value::String(why.to_owned())
    );
    simple_response(stream, 503, "Service Unavailable", &body).await
}

/// The 400 for a generation body the proxy cannot pin to the member.
pub(crate) const UNPINNABLE_BODY: &str = "witchgrid: generation request body must be a UTF-8 JSON \
     object this proxy can parse; refusing to forward it without this member's adapter selection";

fn error_body(message: &str) -> String {
    format!("{{\"error\":{}}}", Value::String(message.to_owned()))
}

// ── forwarding ──────────────────────────────────────────────────────

fn build_head(request: &Request, port: u16, body_len: usize, send_length: bool) -> Vec<u8> {
    // Keep an HTTP/1.0 client's version: llama-server frames its response
    // for the version it's asked with.
    let version: &[u8] = if request.version == b"HTTP/1.0" {
        b"HTTP/1.0"
    } else {
        b"HTTP/1.1"
    };
    let mut head = Vec::new();
    head.extend_from_slice(request.method.as_bytes());
    head.push(b' ');
    head.extend_from_slice(&request.raw_target);
    head.push(b' ');
    head.extend_from_slice(version);
    head.extend_from_slice(format!("\r\nHost: 127.0.0.1:{port}\r\n").as_bytes());
    for h in &request.headers {
        if HOP_BY_HOP.contains(&h.key.as_slice()) {
            continue;
        }
        head.extend_from_slice(&h.name);
        head.extend_from_slice(b": ");
        head.extend_from_slice(&h.value);
        head.extend_from_slice(b"\r\n");
    }
    if send_length {
        head.extend_from_slice(format!("Content-Length: {body_len}\r\n").as_bytes());
    }
    head.extend_from_slice(b"Connection: close\r\n\r\n");
    head
}

async fn upstream_read(up: &mut TcpStream, chunk: &mut [u8]) -> io::Result<usize> {
    timeout(UPSTREAM_TIMEOUT, up.read(chunk))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "upstream timed out"))?
}

/// `relay_with_alias`: buffer a small JSON response and rename the model.
/// Anything unexpected (chunked, non-JSON, non-200) passes through raw.
async fn relay_with_alias(
    client: &mut TcpStream,
    up: &mut TcpStream,
    target: &str,
    alias: &str,
) -> io::Result<()> {
    let mut raw = Vec::new();
    let mut chunk = vec![0; READ_CHUNK];
    loop {
        match upstream_read(up, &mut chunk).await {
            Ok(n) if n > 0 => raw.extend_from_slice(&chunk[..n]),
            _ => break,
        }
    }
    let Some(head_end) = find(&raw, b"\r\n\r\n") else {
        if !raw.is_empty() {
            write_all(client, &raw).await?;
        }
        return Ok(());
    };
    let head = &raw[..head_end];
    let lines: Vec<&[u8]> = split_crlf(head);
    let ok = find(lines[0], b" 200").is_some()
        && find(&head.to_ascii_lowercase(), b"transfer-encoding: chunked").is_none();
    let rewritten = if ok {
        std::str::from_utf8(&raw[head_end + 4..])
            .ok()
            .and_then(|body| rewrite_alias_json(target, body, alias))
    } else {
        None
    };
    let Some(body) = rewritten else {
        return write_all(client, &raw).await;
    };
    let mut out = lines[0].to_vec();
    out.extend_from_slice(b"\r\n");
    for line in &lines[1..] {
        let lower = line.to_ascii_lowercase();
        if !lower.starts_with(b"content-length:") && !lower.starts_with(b"connection:") {
            out.extend_from_slice(line);
            out.extend_from_slice(b"\r\n");
        }
    }
    out.extend_from_slice(
        format!(
            "Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .as_bytes(),
    );
    write_all(client, &out).await?;
    write_all(client, body.as_bytes()).await
}

fn split_crlf(bytes: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut start = 0;
    while let Some(at) = find(&bytes[start..], b"\r\n") {
        out.push(&bytes[start..start + at]);
        start += at + 2;
    }
    out.push(&bytes[start..]);
    out
}

async fn handle_one(mut client: TcpStream, member: &Arc<Member>) -> io::Result<()> {
    // A request that is not fully read by the deadline is dropped: the
    // connection closes without a response.
    let request = match timeout(REQUEST_DEADLINE, read_request(&mut client)).await {
        Err(_) | Ok(Ok(None)) => return Ok(()),
        Ok(Ok(Some(request))) => request,
        Ok(Err(error)) => {
            let _ = simple_response(&mut client, 400, "Bad Request", &error_body(&error)).await;
            return Ok(());
        }
    };
    // M1 (review r31): llama-server routes the percent-decoded path, so a
    // path decoding would change is refused before any policy check (see
    // `lora_share::path_is_encoded`). Everything below sees exactly the
    // path llama-server will route.
    if path_is_encoded(&request.target) {
        return simple_response(&mut client, 400, "Bad Request", &error_body(ENCODED_PATH)).await;
    }
    if request.method == "GET" && strip_query(&request.target) == PROBE_PATH {
        let body = json!({ "member_id": member.id, "agent_pid": member.agent_pid });
        let body = format!(
            "{{\"member_id\":{},\"agent_pid\":{}}}",
            body["member_id"], body["agent_pid"]
        );
        return simple_response(&mut client, 200, "OK", &body).await;
    }
    let context = blocking(member, member_context)
        .await?
        .map_err(io::Error::other)?;
    let (port, selection, alias) = match context {
        Context::Stopped => {
            return simple_response(
                &mut client,
                503,
                "Service Unavailable",
                &error_body("witchgrid: this shared-LoRA member was stopped"),
            )
            .await;
        }
        _ if blocked_reason(&request.method, &request.target).is_some() => {
            let reason = blocked_reason(&request.method, &request.target).unwrap_or_default();
            return simple_response(&mut client, 403, "Forbidden", &error_body(reason)).await;
        }
        Context::NoServer => {
            return loading_response(
                &mut client,
                "shared llama-server for this member is not running",
            )
            .await;
        }
        Context::Ready {
            port,
            selection,
            alias,
        } => (port, selection, alias),
    };

    // Body: inject the selection into generation requests; anything else
    // goes through as the exact bytes received.
    let injectable = is_injectable(&request.method, &request.target);
    let body_out = if request.has_body && !request.body.is_empty() {
        if injectable {
            // Hardening (PARITY "Observed mismatches"): v0.9.7 forwards a
            // generation body it cannot pin unchanged, so the request runs
            // with whatever adapter selection it carries, possibly another
            // member's. Refuse it instead; nothing goes upstream.
            let Some(injected) = inject_lora(&request.body, &selection) else {
                return simple_response(
                    &mut client,
                    400,
                    "Bad Request",
                    &error_body(UNPINNABLE_BODY),
                )
                .await;
            };
            Some(injected)
        } else {
            Some(request.body.clone())
        }
    } else if injectable {
        // Still pin the adapter so it never falls back to global scales.
        Some(format!("{{\"lora\":{selection}}}").into_bytes())
    } else {
        None
    };
    let body_len = body_out.as_ref().map_or(0, Vec::len);
    let send_length = body_out.is_some() || request.has_body;

    let connect = timeout(
        Duration::from_secs(10),
        TcpStream::connect(("127.0.0.1", port)),
    )
    .await;
    let Ok(Ok(mut up)) = connect else {
        return loading_response(
            &mut client,
            "shared llama-server not accepting connections yet",
        )
        .await;
    };
    let relay = async {
        up.write_all(&build_head(&request, port, body_len, send_length))
            .await?;
        if let Some(body) = body_out.as_deref().filter(|b| !b.is_empty()) {
            up.write_all(body).await?;
        }
        match alias.as_deref() {
            Some(alias) if is_alias_rewrite(&request.method, &request.target) => {
                relay_with_alias(&mut client, &mut up, &request.target, alias).await
            }
            _ => {
                // Raw relay: bytes go out the moment they arrive (SSE).
                let mut chunk = vec![0; READ_CHUNK];
                loop {
                    let n = upstream_read(&mut up, &mut chunk).await?;
                    if n == 0 {
                        return Ok(());
                    }
                    write_all(&mut client, &chunk[..n]).await?;
                }
            }
        }
    };
    // A client that went away or an upstream timeout ends the relay;
    // closing upstream is what cancels the generation in llama-server.
    let _: io::Result<()> = relay.await;
    drop(up);
    Ok(())
}

#[cfg(test)]
#[path = "lora_proxy_tests.rs"]
mod tests;
