//! Model pulls (peer + Hugging Face), transfer history and the peer blob
//! route: v0.9.7 `agent/transfers.hml` plus the `GET /models/{alias}/blob`
//! handler and derived query credential from `agent/agent.hml`.
//!
//! Request bodies follow the release's `parse` inside try/catch: text that is
//! not JSON is a 400 `bad json`; a root that is neither an object nor null,
//! or a member of the wrong type that the release dereferences, is a 500
//! `internal` (the release throws). Member lookup uses the release's
//! first-member, NUL-truncated key semantics.

use crate::auth::{self, Auth};
use crate::port_check::json_body;
use crate::profile::{concat_text, legacy_object_field, validate_legacy_json};
use crate::store::Store;
use crate::supervisor::ApiError;
use crate::{Shared, route_miss, run};
use axum::body::{Body, Bytes};
use axum::extract::{FromRequest, Request};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use hyper::body::{Frame, SizeHint};
use serde_json::value::RawValue;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::OpenOptionsExt;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::sync::{Mutex, mpsc};
use witchgrid_rust_agent::command::{self, CaptureError, Limits};

pub const SCHEMA: &str = "create table if not exists model_transfers (\
    id text primary key,\
    alias text not null,\
    source_kind text not null,\
    source_url text,\
    hf_repo text,\
    hf_file text,\
    target_path text not null,\
    status text not null,\
    bytes_downloaded integer default 0,\
    bytes_total integer default 0,\
    error text,\
    started_at text not null,\
    completed_at text\
    )";
pub const INDEX: &str =
    "create index if not exists ix_transfers_status on model_transfers(status, started_at)";

const BAD_ALIAS: &str = "invalid alias: must be a single path segment of [A-Za-z0-9._-], no '..'";
const BAD_URL: &str = "source.url must be a plain http(s) URL";
const BAD_HF: &str = "invalid repo/file: no '..', no leading '-', printable path chars only";
/// Blob streaming chunk, as the release's `STREAM_CHUNK_BYTES`.
pub const BLOB_CHUNK: usize = 64 * 1024;
/// Chunks the blob reader may run ahead of the socket.
const BLOB_QUEUE: usize = 2;
/// v0.9.7 `download_streaming` uses a 600 s stream timeout.
const PEER_IDLE: Duration = Duration::from_secs(600);
const PEER_CONNECT: Duration = Duration::from_secs(30);
/// `hf download` capture bounds. v0.9.7 waits forever with unbounded output.
const HF_LIMITS: Limits = Limits {
    bytes: 64 * 1024 * 1024,
    timeout: Duration::from_secs(24 * 3600),
};

fn bad(message: impl Into<String>) -> ApiError {
    ApiError {
        status: StatusCode::BAD_REQUEST,
        message: message.into(),
        exposed: true,
    }
}

fn internal() -> ApiError {
    ApiError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "internal".into(),
        exposed: true,
    }
}

/// A JSON value as the release's validators see it. Strings and arrays have
/// a `length`; every other type throws on the first member access.
#[derive(Debug)]
pub enum Arg {
    Str(String),
    Arr(Vec<Option<String>>),
    Other,
}

impl Arg {
    fn from_raw(raw: &RawValue) -> Result<Self, ApiError> {
        Ok(match raw.get().as_bytes()[0] {
            b'"' => Arg::Str(serde_json::from_str(raw.get()).map_err(|_| internal())?),
            b'[' => Arg::Arr(
                serde_json::from_str::<Vec<&RawValue>>(raw.get())
                    .map_err(|_| internal())?
                    .into_iter()
                    .map(|item| serde_json::from_str::<String>(item.get()).ok())
                    .collect(),
            ),
            _ => Arg::Other,
        })
    }

    #[cfg(test)]
    pub fn str(s: &str) -> Self {
        Arg::Str(s.to_owned())
    }
}

/// Array `find`: index of the first element equal to `needle`.
fn arr_find(items: &[Option<String>], needle: &str) -> Option<usize> {
    items
        .iter()
        .position(|item| item.as_deref() == Some(needle))
}

/// Err means the release throws (500).
type Thrown = Result<bool, ()>;

/// v0.9.7 `valid_alias`.
pub fn valid_alias(alias: &Arg) -> Thrown {
    match alias {
        Arg::Str(s) => {
            let n = s.chars().count();
            Ok(n > 0
                && n <= 128
                && !s.contains('/')
                && !s.contains("..")
                && !s.starts_with('-')
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')))
        }
        Arg::Arr(items) => {
            if items.is_empty() || items.len() > 128 {
                return Ok(false);
            }
            if arr_find(items, "/").is_some() || arr_find(items, "..").is_some() {
                return Ok(false);
            }
            Err(())
        }
        Arg::Other => Err(()),
    }
}

/// v0.9.7 `valid_hf_component`.
pub fn valid_hf_component(s: &Arg) -> Thrown {
    match s {
        Arg::Str(s) => {
            let n = s.chars().count();
            Ok(n > 0
                && n <= 256
                && !s.starts_with('-')
                && !s.contains("..")
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/')))
        }
        Arg::Arr(items) if items.is_empty() || items.len() > 256 => Ok(false),
        _ => Err(()),
    }
}

/// v0.9.7 `peer_host`: strip scheme, then path, then `:port`.
pub fn peer_host(url: &str) -> &str {
    let mut rest = url;
    if let Some(i) = rest.find("://") {
        rest = &rest[i + 3..];
    }
    if let Some(i) = rest.find('/') {
        rest = &rest[..i];
    }
    if let Some(i) = rest.find(':') {
        rest = &rest[..i];
    }
    rest
}

/// Hemlock `i32()` on a digit string: a leading 0 selects octal; empty,
/// invalid or out-of-range text throws.
fn hemlock_i32(text: &str) -> Option<i64> {
    let (digits, radix) = match text.strip_prefix('0') {
        Some(rest) if !rest.is_empty() => (rest, 8),
        _ => (text, 10),
    };
    if digits.is_empty() {
        return None;
    }
    let mut value: i64 = 0;
    for c in digits.chars() {
        value = value * radix + i64::from(c.to_digit(radix as u32)?);
        if value > i64::from(i32::MAX) {
            return None;
        }
    }
    Some(value)
}

/// v0.9.7 `host_is_lan`: private/loopback IPv4 literals pass, other IPv4
/// literals fail, anything that is not digits and dots is a hostname and
/// passes (no DNS in the release validator).
pub fn host_is_lan(host: &str) -> bool {
    if host.is_empty() {
        return false;
    }
    if !host.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return true;
    }
    let parts: Vec<&str> = host.split('.').collect();
    if parts.len() != 4 {
        return false;
    }
    let Some(octets) = parts
        .iter()
        .map(|p| hemlock_i32(p))
        .collect::<Option<Vec<i64>>>()
    else {
        return false;
    };
    if octets.iter().any(|o| !(0..=255).contains(o)) {
        return false;
    }
    let (a, b) = (octets[0], octets[1]);
    a == 127 || a == 10 || (a == 192 && b == 168) || (a == 172 && (16..=31).contains(&b))
}

/// The real request authority of an http(s) URL: (https, host, port,
/// authority text, request target). None when it has userinfo or no host.
pub fn split_url(url: &str) -> Option<(bool, String, u16, &str, &str)> {
    let (https, rest) = if let Some(rest) = url.strip_prefix("http://") {
        (false, rest)
    } else {
        (true, url.strip_prefix("https://")?)
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, target) = rest.split_at(end);
    if authority.contains('@') {
        return None;
    }
    let (host, port) = if let Some(inner) = authority.strip_prefix('[') {
        let (host, after) = inner.split_once(']')?;
        (host, after)
    } else {
        match authority.rfind(':') {
            Some(i) => (&authority[..i], &authority[i..]),
            None => (authority, ""),
        }
    };
    let port = match port {
        "" => {
            if https {
                443
            } else {
                80
            }
        }
        p => p.strip_prefix(':')?.parse().ok()?,
    };
    if host.is_empty() {
        return None;
    }
    let target = target.split('#').next().unwrap_or_default();
    Some((https, host.to_owned(), port, authority, target))
}

/// v0.9.7 `valid_peer_url`, plus a Rust-only rule: the authority the client
/// will actually contact must have no userinfo and pass `host_is_lan`. The
/// release only checks text before the first '/' and ':', so
/// `http://user@8.8.8.8/` or `http://8.8.8.8?x=/` pass there as "hostnames".
pub fn valid_peer_url(url: &Arg) -> Thrown {
    match url {
        Arg::Str(s) => {
            let n = s.chars().count();
            let release = n > 0
                && n <= 2048
                && (s.starts_with("http://") || s.starts_with("https://"))
                && !s.contains([' ', '\r', '\n'])
                && host_is_lan(peer_host(s));
            Ok(release && split_url(s).is_some_and(|(_, host, ..)| host_is_lan(&host)))
        }
        Arg::Arr(items) => {
            if items.is_empty() || items.len() > 2048 {
                return Ok(false);
            }
            if arr_find(items, "http://") != Some(0) && arr_find(items, "https://") != Some(0) {
                return Ok(false);
            }
            if [" ", "\r", "\n"]
                .iter()
                .any(|c| arr_find(items, c).is_some())
            {
                return Ok(false);
            }
            Err(())
        }
        Arg::Other => Err(()),
    }
}

/// v0.9.7 `scrub`: replace every non-overlapping occurrence, left to right.
pub fn scrub(s: &str, needle: &str, repl: &str) -> String {
    if needle.is_empty() {
        return s.to_owned();
    }
    s.replace(needle, repl)
}

/// v0.9.7 `target_path_for`.
pub fn target_path_for(canonical: &str, alias: &str) -> String {
    format!("{canonical}/{alias}.gguf")
}

#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    Peer { url: String },
    Hf { repo: String, file: String },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Pull {
    pub alias: String,
    pub source: Source,
}

fn field<'a>(object: &'a RawValue, key: &str) -> Result<Option<&'a RawValue>, ApiError> {
    Ok(legacy_object_field(object, key)
        .map_err(|_| internal())?
        .filter(|raw| raw.get() != "null"))
}

fn string(arg: Arg) -> String {
    match arg {
        Arg::Str(s) => s,
        _ => unreachable!("validators accept only strings"),
    }
}

/// Validate a `POST /models/pull` body in the release's order.
pub fn pull_request(body: &[u8]) -> Result<Pull, ApiError> {
    let text = json_body(body);
    let root: &RawValue = serde_json::from_slice(&text).map_err(|_| bad("bad json"))?;
    validate_legacy_json(root).map_err(|_| bad("bad json"))?;
    let required = || bad("alias + source required");
    let (alias, source) = match root.get().as_bytes()[0] {
        b'n' => return Err(required()),
        b'{' => (field(root, "alias")?, field(root, "source")?),
        _ => return Err(internal()),
    };
    let (Some(alias), Some(source)) = (alias, source) else {
        return Err(required());
    };
    let alias = Arg::from_raw(alias)?;
    if !valid_alias(&alias).map_err(|_| internal())? {
        return Err(bad(BAD_ALIAS));
    }
    if source.get().as_bytes()[0] != b'{' {
        return Err(internal());
    }
    let kind = field(source, "kind")?;
    let kind_text = kind.map_or_else(|| "null".to_owned(), concat_text);
    let is = |name: &str| kind.is_some_and(|k| k.get().starts_with('"')) && kind_text == name;
    let alias = string(alias);
    if is("peer") {
        let url = field(source, "url")?.ok_or_else(|| bad("source.url required for kind=peer"))?;
        let url = Arg::from_raw(url)?;
        if !valid_peer_url(&url).map_err(|_| internal())? {
            return Err(bad(BAD_URL));
        }
        let url = string(url);
        return Ok(Pull {
            alias,
            source: Source::Peer { url },
        });
    }
    if is("huggingface") {
        let (repo, file) = (field(source, "repo")?, field(source, "file")?);
        let (Some(repo), Some(file)) = (repo, file) else {
            return Err(bad(
                "source.repo + source.file required for kind=huggingface",
            ));
        };
        let repo = Arg::from_raw(repo)?;
        if !valid_hf_component(&repo).map_err(|_| internal())? {
            return Err(bad(BAD_HF));
        }
        let file = Arg::from_raw(file)?;
        if !valid_hf_component(&file).map_err(|_| internal())? {
            return Err(bad(BAD_HF));
        }
        return Ok(Pull {
            alias,
            source: Source::Hf {
                repo: string(repo),
                file: string(file),
            },
        });
    }
    Err(bad(format!(
        "unknown source kind: {kind_text} (expected 'peer' or 'huggingface')"
    )))
}

// ── model_transfers rows (same SQL as v0.9.7) ────────────────────────────

fn now(db: &Store) -> rusqlite::Result<String> {
    db.0.query_row("select datetime('now') as ts", [], |r| r.get(0))
}

/// Insert the queued row. ID and time come from SQLite, as in the release.
pub fn insert(db: &Store, pull: &Pull, target: &str) -> rusqlite::Result<String> {
    let id: String =
        db.0.query_row("select hex(randomblob(8)) as id", [], |r| r.get(0))?;
    let started = now(db)?;
    match &pull.source {
        Source::Peer { url } => db.0.execute(
            "insert into model_transfers \
             (id, alias, source_kind, source_url, target_path, status, started_at) \
             values (?, ?, 'peer', ?, ?, 'queued', ?)",
            (&id, &pull.alias, url, target, &started),
        )?,
        Source::Hf { repo, file } => db.0.execute(
            "insert into model_transfers \
             (id, alias, source_kind, hf_repo, hf_file, target_path, status, started_at) \
             values (?, ?, 'huggingface', ?, ?, ?, 'queued', ?)",
            (&id, &pull.alias, repo, file, target, &started),
        )?,
    };
    Ok(id)
}

pub fn mark_downloading(db: &Store, id: &str) -> rusqlite::Result<()> {
    db.0.execute(
        "update model_transfers set status='downloading' where id=?",
        [id],
    )?;
    Ok(())
}

pub fn mark_complete(db: &Store, id: &str, size: u64) -> rusqlite::Result<()> {
    let at = now(db)?;
    db.0.execute(
        "update model_transfers \
         set status='complete', bytes_downloaded=?, bytes_total=?, completed_at=? \
         where id=?",
        (size as i64, size as i64, at, id),
    )?;
    Ok(())
}

pub fn mark_error(db: &Store, id: &str, error: &str) -> rusqlite::Result<()> {
    db.0.execute(
        "update model_transfers set status='error', error=? where id=?",
        [error, id],
    )?;
    Ok(())
}

/// v0.9.7 `list_transfers`, serialized in column order.
pub fn list(db: &Store) -> rusqlite::Result<Box<RawValue>> {
    let mut statement = db.0.prepare(
        "select id, alias, source_kind, source_url, hf_repo, hf_file, \
         target_path, status, bytes_downloaded, bytes_total, error, \
         started_at, completed_at \
         from model_transfers \
         where status in ('queued','downloading') \
            or started_at > datetime('now','-1 hour') \
         order by started_at desc",
    )?;
    let names: Vec<String> = statement.column_names().map(str::to_owned).collect();
    let mut out = String::from("[");
    let mut rows = statement.query([])?;
    let mut first = true;
    while let Some(row) = rows.next()? {
        if !first {
            out.push(',');
        }
        first = false;
        out.push('{');
        for (i, name) in names.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let value: serde_json::Value = match row.get_ref(i)? {
                rusqlite::types::ValueRef::Null => serde_json::Value::Null,
                rusqlite::types::ValueRef::Integer(n) => n.into(),
                rusqlite::types::ValueRef::Real(f) => f.into(),
                rusqlite::types::ValueRef::Text(t) => String::from_utf8_lossy(t).into(),
                rusqlite::types::ValueRef::Blob(b) => String::from_utf8_lossy(b).into(),
            };
            out.push_str(&serde_json::to_string(name).expect("string"));
            out.push(':');
            out.push_str(&value.to_string());
        }
        out.push('}');
    }
    out.push(']');
    Ok(RawValue::from_string(out).expect("valid JSON"))
}

// ── pull tasks ───────────────────────────────────────────────────────────

/// Rust-only: pulls of the same target run one at a time. v0.9.7 accepts
/// both and lets them write the same `.partial` concurrently.
fn target_lock(target: &str) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<StdMutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
    // The map only holds Arcs, so a panic mid-update leaves it usable.
    let mut locks = LOCKS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    locks.retain(|_, lock| Arc::strong_count(lock) > 1);
    locks.entry(target.to_owned()).or_default().clone()
}

/// Removes the partial file unless the download published it.
struct Partial(Option<String>);

impl Drop for Partial {
    fn drop(&mut self) {
        if let Some(path) = self.0.take()
            && fs::symlink_metadata(&path).is_ok()
        {
            let _ = fs::remove_file(&path);
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Downloaded {
    pub bytes: u64,
    pub writes: u64,
    pub max_write: usize,
}

fn lan_addr(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => host_is_lan(&v4.to_string()),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return host_is_lan(&v4.to_string());
            }
            v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    }
}

const CONNECT_FAILED: &str = "Streaming HTTP connection failed or timed out";

/// A peer connection: plain TCP or TLS over TCP. A TLS peer that closes
/// without `close_notify` reads as an `UnexpectedEof` error, so a body cut
/// that way (even a close-delimited one) is never published.
trait PeerIo: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> PeerIo for T {}
const RESOLVE_FAILED: &str = "Failed to connect for streaming";

/// How peer connections are made: the TLS client configuration (built
/// once per process in production) and the connect budget, which covers
/// the TCP connect and the TLS handshake.
pub struct PeerClient<'a> {
    pub tls: &'a (dyn Fn() -> Result<Arc<rustls::ClientConfig>, String> + Sync),
    pub connect: Duration,
}

/// Stream `url` (http or https) into `target.partial`, then rename it over `target`.
/// Memory is bounded by one received frame; nothing is buffered whole.
/// Error texts match the release's where its client has an equivalent.
pub async fn download(url: &str, target: &str) -> Result<Downloaded, String> {
    let client = PeerClient {
        tls: &crate::tls::config,
        connect: PEER_CONNECT,
    };
    download_with(url, target, &client).await
}

pub async fn download_with(
    url: &str,
    target: &str,
    client: &PeerClient<'_>,
) -> Result<Downloaded, String> {
    let Some((https, host, port, authority, path)) = split_url(url) else {
        return Err(RESOLVE_FAILED.into());
    };
    let addrs: Vec<SocketAddr> = match tokio::net::lookup_host((host.as_str(), port)).await {
        Ok(addrs) => addrs.collect(),
        Err(_) => return Err(RESOLVE_FAILED.into()),
    };
    // Rust-only: every connected address must be private or loopback. The
    // release allows any hostname and connects wherever DNS points.
    let Some(addr) = addrs.into_iter().find(|a| lan_addr(a.ip())) else {
        return Err(format!("{RESOLVE_FAILED}: peer address is not on the LAN"));
    };
    // An unusable trust store fails closed before anything is sent.
    let tls = match https {
        true => Some((client.tls)().map_err(|e| format!("{CONNECT_FAILED}: {e}"))?),
        false => None,
    };
    // The connect timeout covers the TCP connect and, for https, the TLS
    // handshake (certificate and host name always verified, `crate::tls`).
    let connect = async {
        let tcp = tokio::net::TcpStream::connect(addr)
            .await
            .map_err(|_| CONNECT_FAILED.to_owned())?;
        let Some(config) = tls else {
            return Ok(Box::new(tcp) as Box<dyn PeerIo>);
        };
        crate::tls::handshake(config, &host, tcp)
            .await
            .map(|tls| Box::new(tls) as Box<dyn PeerIo>)
            .map_err(|e| format!("{CONNECT_FAILED}: {e}"))
    };
    let stream = match tokio::time::timeout(client.connect, connect).await {
        Ok(result) => result?,
        Err(_) => return Err(CONNECT_FAILED.into()),
    };
    let io = hyper_util::rt::TokioIo::new(stream);
    let Ok((mut sender, connection)) = hyper::client::conn::http1::handshake(io).await else {
        return Err(CONNECT_FAILED.into());
    };
    let driver = tokio::spawn(connection);
    let _abort = AbortOnDrop(driver);
    let path = if path.is_empty() { "/" } else { path };
    let request = hyper::Request::get(path)
        .header(header::HOST, authority)
        .body(http_body_util_empty())
        .map_err(|_| CONNECT_FAILED.to_owned())?;
    let response = match tokio::time::timeout(PEER_IDLE, sender.send_request(request)).await {
        Ok(Ok(response)) => response,
        _ => return Err(CONNECT_FAILED.into()),
    };
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(format!("download_streaming() failed with status {status}"));
    }
    let partial_path = format!("{target}.partial");
    let mut partial = Partial(Some(partial_path.clone()));
    let mid = |e: &dyn std::fmt::Display| format!("download_streaming() error mid-transfer: {e}");
    // Rust-only: never write through a planted symlink at the partial path.
    let mut file = {
        let path = partial_path.clone();
        tokio::task::spawn_blocking(move || {
            OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(path)
        })
        .await
        .map_err(|e| mid(&e))?
        .map_err(|e| mid(&e))?
    };
    let mut body = response.into_body();
    let mut stats = Downloaded::default();
    loop {
        let frame =
            std::future::poll_fn(|cx| hyper::body::Body::poll_frame(Pin::new(&mut body), cx));
        let frame = match tokio::time::timeout(PEER_IDLE, frame).await {
            Err(_) => return Err(mid(&"timed out")),
            Ok(None) => break,
            Ok(Some(Err(e))) => return Err(mid(&e)),
            Ok(Some(Ok(frame))) => frame,
        };
        let Ok(data) = frame.into_data() else {
            continue;
        };
        if data.is_empty() {
            continue;
        }
        stats.bytes += data.len() as u64;
        stats.writes += 1;
        stats.max_write = stats.max_write.max(data.len());
        file = tokio::task::spawn_blocking(move || file.write_all(&data).map(|()| file))
            .await
            .map_err(|e| mid(&e))?
            .map_err(|e| mid(&e))?;
    }
    let target = target.to_owned();
    tokio::task::spawn_blocking(move || {
        file.sync_all()?;
        drop(file);
        fs::rename(&partial_path, &target)
    })
    .await
    .map_err(|e| mid(&e))?
    .map_err(|e| mid(&e))?;
    partial.0 = None;
    Ok(stats)
}

fn http_body_util_empty() -> Body {
    Body::empty()
}

struct AbortOnDrop(tokio::task::JoinHandle<hyper::Result<()>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The token the pulling side appends, read fresh like the release does.
fn peer_auth_token() -> Option<String> {
    std::env::var_os("WITCHGRID_SHARED_SECRET")
        .filter(|s| !s.is_empty())
        .map(|s| auth::peer_token(s.as_encoded_bytes()))
}

/// The URL actually fetched: the clean URL plus `token=` when auth is on.
pub fn fetch_url(url: &str, token: Option<&str>) -> String {
    match token {
        Some(tok) => format!(
            "{url}{}token={tok}",
            if url.contains('?') { "&" } else { "?" }
        ),
        None => url.to_owned(),
    }
}

/// v0.9.7 `pull_hf_task` after the exec. Blocking.
pub fn hf_download(canonical: &str, repo: &str, file: &str, target: &str) -> Result<u64, String> {
    hf_download_with(OsStr::new("hf"), HF_LIMITS, canonical, repo, file, target)
}

fn hf_download_with(
    program: &OsStr,
    limits: Limits,
    canonical: &str,
    repo: &str,
    file: &str,
    target: &str,
) -> Result<u64, String> {
    let args = ["download", "--local-dir", canonical, "--", repo, file].map(OsStr::new);
    let captured = match command::capture_spawn(program, &args, limits) {
        Ok(captured) => captured,
        Err((CaptureError::Spawn, error)) => {
            // v0.9.7's forked child reports execvp failure and exits 127.
            let errno = error.and_then(|e| e.raw_os_error()).unwrap_or(libc::ENOENT);
            // std formats via strerror_r (thread-safe, unlike strerror on a
            // tokio worker) and appends " (os error N)"; strip that to keep
            // strerror's text, as engine_install does.
            let full = std::io::Error::from_raw_os_error(errno).to_string();
            let text = full
                .rsplit_once(" (os error ")
                .map_or(full.as_str(), |(message, _)| message);
            return Err(format!(
                "hf download exited 127: exec_argv() failed to execute 'hf': {text}\n"
            ));
        }
        Err((error, _)) => {
            return Err(format!(
                "hf download stopped by the Rust agent's capture bounds: {error:?}"
            ));
        }
    };
    if captured.exit_code != 0 {
        let tail = command::c_text(&captured.stderr);
        let n = tail.chars().count();
        let tail: String = tail.chars().skip(n.saturating_sub(1024)).collect();
        return Err(format!("hf download exited {}: {tail}", captured.exit_code));
    }
    let downloaded = format!("{canonical}/{file}");
    if !std::path::Path::new(&downloaded).exists() {
        return Err(format!(
            "hf download said success but expected file at {downloaded} is missing — check repo path"
        ));
    }
    if downloaded != target
        && let Err(e) = fs::rename(&downloaded, target)
    {
        return Err(format!("rename {downloaded} → {target} failed: {e}"));
    }
    fs::metadata(target)
        .map(|m| m.len())
        .map_err(|e| format!("stat {target} failed: {e}"))
}

async fn db<T: Send + 'static>(
    state: &Shared,
    operation: impl FnOnce(&Store) -> rusqlite::Result<T> + Send + 'static,
) -> Result<T, ApiError> {
    run(state.clone(), move |agent| {
        let (_, db) = agent.catalog();
        Ok(operation(db)?)
    })
    .await
}

/// Background task for an accepted pull.
pub async fn pull_task(state: Shared, id: String, pull: Pull, canonical: String, target: String) {
    let lock = target_lock(&target);
    let _held = lock.lock().await;
    let marked = id.clone();
    if let Err(e) = db(&state, move |db| mark_downloading(db, &marked)).await {
        eprintln!("[transfer] {id}: {}", e.message);
    }
    let result = match &pull.source {
        Source::Peer { url } => {
            let token = peer_auth_token();
            let fetch = fetch_url(url, token.as_deref());
            download(&fetch, &target)
                .await
                .map(|stats| stats.bytes)
                .and_then(|_| {
                    fs::metadata(&target)
                        .map(|m| m.len())
                        .map_err(|e| e.to_string())
                })
                .map_err(|msg| match &token {
                    // Errors can embed the fetch URL. Keep the token out.
                    Some(tok) => scrub(&msg, tok, "[token]"),
                    None => msg,
                })
        }
        Source::Hf { repo, file } => {
            let (repo, file, canonical, target) = (
                repo.clone(),
                file.clone(),
                canonical.clone(),
                target.clone(),
            );
            tokio::task::spawn_blocking(move || hf_download(&canonical, &repo, &file, &target))
                .await
                .unwrap_or_else(|e| Err(e.to_string()))
        }
    };
    let done = id.clone();
    match result {
        Ok(size) => {
            let outcome = db(&state, move |db| mark_complete(db, &done, size)).await;
            eprintln!("[transfer] {id} complete: {target} ({size} bytes)");
            if outcome.is_ok() {
                let rescan = run(state.clone(), |agent| {
                    let (catalog, db) = agent.catalog();
                    Ok(catalog.rescan(db)?)
                })
                .await;
                if let Err(e) = rescan {
                    eprintln!("[transfer] post-pull rescan failed: {}", e.message);
                }
            }
        }
        Err(msg) => {
            eprintln!("[transfer] {id} failed: {msg}");
            let _ = db(&state, move |db| mark_error(db, &done, &msg)).await;
        }
    }
}

// ── blob serving ─────────────────────────────────────────────────────────

/// The alias in a raw `/models/...` target, or the release's 404 message.
pub fn blob_alias(target: &str) -> Result<&str, &'static str> {
    let path = target.split_once('?').map_or(target, |(p, _)| p);
    let after = &path["/models/".len()..];
    let Some(slash) = after.find('/') else {
        return Err("expected /models/{alias}/blob");
    };
    if &after[slash..] != "/blob" {
        return Err("only /models/{alias}/blob is served");
    }
    Ok(&after[..slash])
}

/// A file body read on a helper thread at most `BLOB_QUEUE` chunks ahead
/// of the socket, so memory stays bounded at any model size.
pub struct FileBody {
    rx: mpsc::Receiver<io::Result<Bytes>>,
    remaining: u64,
}

impl FileBody {
    pub fn new(mut file: File, len: u64, read: Arc<AtomicU64>) -> Self {
        let (tx, rx) = mpsc::channel(BLOB_QUEUE);
        std::thread::spawn(move || {
            let mut left = len;
            while left > 0 {
                let want = left.min(BLOB_CHUNK as u64) as usize;
                let mut chunk = vec![0; want];
                let result = match file.read(&mut chunk) {
                    Ok(0) => Err(io::ErrorKind::UnexpectedEof.into()),
                    Ok(n) => {
                        chunk.truncate(n);
                        left -= n as u64;
                        read.fetch_add(n as u64, Ordering::Relaxed);
                        Ok(Bytes::from(chunk))
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => Err(e),
                };
                let failed = result.is_err();
                if tx.blocking_send(result).is_err() || failed {
                    return;
                }
            }
        });
        Self { rx, remaining: len }
    }
}

impl hyper::body::Body for FileBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        if self.remaining == 0 {
            return Poll::Ready(None);
        }
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                self.remaining -= chunk.len() as u64;
                Poll::Ready(Some(Ok(Frame::data(chunk))))
            }
            Poll::Ready(Some(Err(e))) => Poll::Ready(Some(Err(e))),
            Poll::Ready(None) => Poll::Ready(Some(Err(io::ErrorKind::UnexpectedEof.into()))),
            Poll::Pending => Poll::Pending,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.remaining == 0
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.remaining)
    }
}

fn json_error(status: StatusCode, message: &str) -> Response {
    ApiError {
        status,
        message: message.into(),
        exposed: true,
    }
    .into_response()
}

async fn blob(state: Shared, target: String) -> Response {
    let alias = match blob_alias(&target) {
        Ok(alias) => alias.to_owned(),
        Err(message) => return json_error(StatusCode::NOT_FOUND, message),
    };
    let lookup = alias.clone();
    let path = run(state, move |agent| Ok(agent.catalog().0.path_of(&lookup))).await;
    let path = match path {
        Ok(Some(path)) => path,
        Ok(None) => {
            return json_error(
                StatusCode::NOT_FOUND,
                &format!("alias not in this node's catalog: {alias}"),
            );
        }
        Err(e) => return e.into_response(),
    };
    let opened = tokio::task::spawn_blocking(move || {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        Ok::<_, io::Error>((file, len))
    })
    .await;
    let Ok(Ok((file, len))) = opened else {
        // v0.9.7 throws while writing the response. Rust reports it.
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal");
    };
    let Ok(alias_header) = HeaderValue::from_str(&alias) else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal");
    };
    let body = FileBody::new(file, len, Arc::default());
    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/octet-stream"),
            ),
            (
                header::HeaderName::from_static("x-witchgrid-alias"),
                alias_header,
            ),
        ],
        Body::new(body),
    )
        .into_response()
}

// ── dispatch for every `/models/...` target ──────────────────────────────

/// v0.9.7 matches exact (method, full target) routes first, then the GET
/// `/models/` prefix route, whose auth also accepts the derived `?token=`.
pub async fn dispatch(state: Shared, auth: Auth, req: Request) -> Response {
    let target = req
        .uri()
        .path_and_query()
        .map_or_else(|| req.uri().path().to_owned(), |p| p.as_str().to_owned());
    let method = req.method().clone();
    let exact = |m: Method, t: &str| method == m && target == t;
    let route = if exact(Method::GET, "/models/transfers") {
        Route::Transfers
    } else if exact(Method::POST, "/models/pull") {
        Route::Pull
    } else if exact(Method::POST, "/models/delete") {
        Route::Delete
    } else if method == Method::GET {
        Route::Blob
    } else {
        return route_miss().await;
    };
    let Some(req) = auth.authorize(req, route == Route::Blob).await else {
        return auth::unauthorized();
    };
    match route {
        Route::Blob => blob(state, target).await,
        Route::Transfers => match db(&state, list).await {
            Ok(list) => axum::Json(list).into_response(),
            Err(e) => e.into_response(),
        },
        Route::Pull => match pull(state, req).await {
            Ok(response) => response,
            Err(e) => e.into_response(),
        },
        Route::Delete => {
            let body = match Bytes::from_request(req, &()).await {
                Ok(body) => body,
                Err(e) => return e.into_response(),
            };
            let result = async {
                let path = crate::models::delete_request(&body)?;
                run(state, move |agent| {
                    let (catalog, db) = agent.catalog();
                    catalog.delete(db, &path)
                })
                .await
            }
            .await;
            match result {
                Ok(raw) => axum::Json(raw).into_response(),
                Err(e) => e.into_response(),
            }
        }
    }
}

#[derive(PartialEq)]
enum Route {
    Transfers,
    Pull,
    Delete,
    Blob,
}

async fn pull(state: Shared, req: Request) -> Result<Response, ApiError> {
    let body = Bytes::from_request(req, &())
        .await
        .map_err(|_| bad("bad json"))?;
    let pull = pull_request(&body)?;
    let queued = pull.clone();
    let (id, canonical, target) = run(state.clone(), move |agent| {
        let (catalog, db) = agent.catalog();
        let canonical = catalog.canonical().to_owned();
        let target = target_path_for(&canonical, &queued.alias);
        let id = insert(db, &queued, &target)?;
        Ok((id, canonical, target))
    })
    .await?;
    tokio::spawn(pull_task(
        state,
        id.clone(),
        pull,
        canonical,
        target.clone(),
    ));
    #[derive(serde::Serialize)]
    struct Accepted<'a> {
        transfer_id: &'a str,
        target_path: &'a str,
    }
    Ok((
        StatusCode::ACCEPTED,
        axum::Json(Accepted {
            transfer_id: &id,
            target_path: &target,
        }),
    )
        .into_response())
}

#[cfg(test)]
#[path = "transfers_tests.rs"]
mod tests;
