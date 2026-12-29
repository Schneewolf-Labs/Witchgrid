//! Minimal outbound HTTP/1.1 client for CP→agent RPC and workload probes.
//!
//! The release uses curl (`cp_get_fast`: 3 s connect, 6 s total) for the
//! `/services` fan-out and libwebsockets (`cp_post_json`, 60 s; `get`, 5 s)
//! for stop and readiness. Requests here are `Connection: close`, carry a
//! Content-Length body, accept Content-Length, chunked or close-delimited
//! responses, and never follow redirects.
//!
//! `https://` URLs go over rustls (ring provider) with certificate and
//! hostname verification always on, trusting `$CURL_CA_BUNDLE`, else
//! `$SSL_CERT_FILE`, else (only when neither is set) the system bundle; a
//! configured bundle that cannot be loaded fails closed
//! (rust-cp/PARITY.md difference 3).

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use rustls::ClientConfig;
use rustls::RootCertStore;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, ServerName};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;

/// Upper bound on a buffered response. Agent listings are small.
const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub body: String,
    /// The response's own `Content-Type` (the first one), if it sent one.
    /// Pass-through replies relay it (C80, #22 #34: `crate::proxies::relay`).
    pub content_type: Option<String>,
}

#[derive(Debug, Clone, Copy)]
pub struct Timeouts {
    pub connect: Duration,
    pub total: Duration,
}

/// `cp_get_fast`: dashboard and `/services` fan-out budget.
pub const FAST: Timeouts = Timeouts {
    connect: Duration::from_secs(3),
    total: Duration::from_secs(6),
};
/// `CP_AGENT_TIMEOUT_MS` (60 s) for agent RPC.
pub const AGENT_RPC: Timeouts = Timeouts {
    connect: Duration::from_secs(60),
    total: Duration::from_secs(60),
};
/// Hemlock `@stdlib/http.get` default (5 s) used by one-shot readiness.
pub const PROBE: Timeouts = Timeouts {
    connect: Duration::from_secs(5),
    total: Duration::from_secs(5),
};

struct Target {
    tls: bool,
    host: String,
    port: u16,
    authority: String,
    path: String,
}

/// The host [`parse_url`] would connect to (None: not a URL the client can
/// use), and whether the authority it splits off (up to the first `/`, `?`
/// or `#`) carries userinfo, which `parse_url` silently drops.
pub fn connect_host(url: &str) -> (Option<String>, bool) {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    (parse_url(url).ok().map(|t| t.host), authority.contains('@'))
}

fn parse_url(url: &str) -> Result<Target, String> {
    let (tls, rest) = if let Some(rest) = url.strip_prefix("http://") {
        (false, rest)
    } else if let Some(rest) = url.strip_prefix("https://") {
        (true, rest)
    } else {
        return Err("Invalid URL format".to_owned());
    };
    let default_port = if tls { 443 } else { 80 };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    let mut path = rest[end..].split('#').next().unwrap_or("").to_owned();
    if path.is_empty() {
        path = "/".to_owned();
    } else if path.starts_with('?') {
        path.insert(0, '/');
    }
    let hostport = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let (host, port) = if let Some(bracketed) = hostport.strip_prefix('[') {
        let (host, after) = bracketed
            .split_once(']')
            .ok_or_else(|| "Invalid URL format".to_owned())?;
        let port = match after.strip_prefix(':') {
            Some(p) => p.parse().map_err(|_| "Invalid URL format".to_owned())?,
            None if after.is_empty() => default_port,
            None => return Err("Invalid URL format".to_owned()),
        };
        (host.to_owned(), port)
    } else {
        match hostport.rsplit_once(':') {
            Some((host, p)) => (
                host.to_owned(),
                p.parse().map_err(|_| "Invalid URL format".to_owned())?,
            ),
            None => (hostport.to_owned(), default_port),
        }
    };
    if host.is_empty()
        || hostport.bytes().any(|b| b <= b' ' || b == 0x7f)
        || path.bytes().any(|b| b <= b' ' || b == 0x7f)
    {
        return Err("Invalid URL format".to_owned());
    }
    Ok(Target {
        tls,
        host,
        port,
        authority: hostport.to_owned(),
        path,
    })
}

/// Bundles curl and OpenSSL fall back to when no variable names one
/// (Debian/Ubuntu/Arch, then Fedora/RHEL, then macOS: `/etc/ssl/cert.pem`
/// is the bundle the system LibreSSL and `/usr/bin/curl` use there; it
/// also exists on Alpine and the BSDs).
const SYSTEM_BUNDLES: [&str; 3] = [
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/cert.pem",
];

/// The CA bundle to trust: `$CURL_CA_BUNDLE` if set non-empty, else
/// `$SSL_CERT_FILE` if set non-empty, else the first existing system
/// bundle. A configured variable fails closed: its file is used even when
/// missing (loading it then fails, naming the file), never replaced by a
/// system bundle, as curl (error 77) and OpenSSL (no roots) do.
fn pick_bundle(
    env: impl Fn(&str) -> Option<String>,
    exists: impl Fn(&Path) -> bool,
) -> Result<PathBuf, String> {
    if let Some(configured) = ["CURL_CA_BUNDLE", "SSL_CERT_FILE"]
        .iter()
        .find_map(|name| env(name).filter(|v| !v.is_empty()))
    {
        return Ok(PathBuf::from(configured));
    }
    SYSTEM_BUNDLES
        .iter()
        .map(PathBuf::from)
        .find(|path| exists(path))
        .ok_or_else(|| "no CA bundle found".to_owned())
}

/// Every certificate in a PEM bundle as a trust root. A missing,
/// unreadable or certificate-less file is an error.
fn load_roots(path: &Path) -> Result<RootCertStore, String> {
    let shown = path.display();
    let certs = CertificateDer::pem_file_iter(path)
        .map_err(|e| format!("CA bundle {shown}: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("CA bundle {shown}: {e}"))?;
    let mut roots = RootCertStore::empty();
    let (added, _ignored) = roots.add_parsable_certificates(certs);
    if added == 0 {
        return Err(format!("CA bundle {shown}: no usable certificates"));
    }
    Ok(roots)
}

fn build_tls_config(bundle: Result<PathBuf, String>) -> Result<Arc<ClientConfig>, String> {
    let path = bundle?;
    let roots = load_roots(&path)?;
    let config =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|e| format!("TLS setup: {e}"))?
            .with_root_certificates(roots)
            .with_no_client_auth();
    Ok(Arc::new(config))
}

/// The process-wide TLS client configuration, built on first use.
fn tls_config() -> Result<Arc<ClientConfig>, String> {
    static CONFIG: OnceLock<Result<Arc<ClientConfig>, String>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            build_tls_config(pick_bundle(
                |name| std::env::var(name).ok(),
                |path| path.is_file(),
            ))
        })
        .clone()
}

/// A TLS session (a tokio-rustls `TlsStream` in production, a scripted stream in tests).
trait TlsIo: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> TlsIo for T {}

/// A connection to an agent or workload: plain TCP or TLS over TCP.
enum Conn {
    Plain(TcpStream),
    Tls(Box<dyn TlsIo>),
}

impl AsyncRead for Conn {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Conn::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Conn::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Conn {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Conn::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Conn::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Conn::Plain(s) => Pin::new(s).poll_flush(cx),
            Conn::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Conn::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Conn::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

/// Which addresses a request may connect to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    /// Agent RPC (it carries the shared bearer): the resolved address must
    /// pass [`crate::registry::ip_is_lan`] (rust-agent/DEVIATIONS.md C52).
    Lan,
    /// Workload traffic (inference proxy, readiness probes): no bearer is
    /// sent, and the release imposes no address rule.
    Any,
}

/// The addresses to connect to: `host` resolved once. For [`Reach::Lan`]
/// only the LAN addresses among the results, so a DNS name that points
/// outside the LAN is refused, and sockets are opened to exactly the
/// addresses that were checked (no second lookup, no rebinding window).
pub async fn resolve(host: &str, port: u16, reach: Reach) -> Result<Vec<SocketAddr>, String> {
    let resolved: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| format!("connect failed: {e}"))?
        .collect();
    let allowed: Vec<SocketAddr> = match reach {
        Reach::Any => resolved,
        Reach::Lan => resolved
            .into_iter()
            .filter(|addr| crate::registry::ip_is_lan(addr.ip()))
            .collect(),
    };
    if allowed.is_empty() {
        return Err(match reach {
            Reach::Any => format!("connect failed: {host} did not resolve"),
            Reach::Lan => format!("connect failed: {host} is not a LAN address"),
        });
    }
    Ok(allowed)
}

/// Connect to `target`, completing the TLS handshake for `https://`.
/// Callers bound the whole thing with their connect/total timeouts.
async fn connect(target: &Target, reach: Reach) -> Result<Conn, String> {
    #[cfg(test)]
    if target.host == memory::HOST {
        return memory::connect(target.port).map(|half| Conn::Tls(Box::new(half)));
    }
    // Each resolved address in turn, as `TcpStream::connect((host, port))`
    // does; the last error is reported. One attempt per address: a refused
    // connection fails at once, with no retry or backoff.
    let mut last = String::new();
    let mut tcp = None;
    for addr in resolve(&target.host, target.port, reach).await? {
        match TcpStream::connect(addr).await {
            Ok(stream) => {
                tcp = Some(stream);
                break;
            }
            Err(error) => last = format!("connect failed: {error}"),
        }
    }
    let Some(tcp) = tcp else {
        return Err(last);
    };
    if !target.tls {
        return Ok(Conn::Plain(tcp));
    }
    let config = tls_config()?;
    let name = ServerName::try_from(target.host.clone())
        .map_err(|e| format!("invalid TLS server name: {e}"))?;
    let stream = TlsConnector::from(config)
        .connect(name, tcp)
        .await
        .map_err(|e| format!("TLS handshake failed: {e}"))?;
    Ok(Conn::Tls(Box::new(stream)))
}

/// An in-process transport for paused-clock deadline tests (C61):
/// `connect` to [`memory::HOST`] reaches a [`memory::Listener`] over a
/// `tokio::io::duplex` pair instead of a socket.
///
/// Why not loopback TCP: with `start_paused`, tokio advances the clock as
/// soon as every task is waiting and the I/O driver has no ready event.
/// Loopback readiness comes from the kernel (epoll, kqueue), and on macOS
/// a refused non-blocking connect or freshly written bytes can still be in
/// flight in the kernel at that check, so the clock jumped to the timer
/// wheel's next deadline (CI run 51398324141: a refused connect "took"
/// 16.384 s, headers sent at 25 s were read at 41 s). A duplex write wakes
/// the reader's task directly, inside the runtime, before the runtime can
/// look idle: the clock only moves when every task is really waiting on a
/// timer (a script's `Wait` or a CP deadline), on every OS.
#[cfg(test)]
pub(crate) mod memory {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU16, Ordering};

    use tokio::io::DuplexStream;
    use tokio::sync::mpsc;

    /// The host name routed here (`.invalid` never resolves, RFC 6761).
    pub(crate) const HOST: &str = "in-memory.invalid";

    type Listeners = Mutex<HashMap<u16, mpsc::UnboundedSender<DuplexStream>>>;

    fn listeners() -> &'static Listeners {
        static LISTENERS: std::sync::OnceLock<Listeners> = std::sync::OnceLock::new();
        LISTENERS.get_or_init(Default::default)
    }

    /// A fresh port number, unique in this test process.
    pub(crate) fn free_port() -> u16 {
        static NEXT: AtomicU16 = AtomicU16::new(1);
        NEXT.fetch_add(1, Ordering::Relaxed)
    }

    /// Accepts the connections made to `HOST:port` until dropped.
    pub(crate) struct Listener {
        pub(crate) port: u16,
        accepted: mpsc::UnboundedReceiver<DuplexStream>,
    }

    impl Listener {
        pub(crate) fn bind() -> Listener {
            let port = free_port();
            let (sender, accepted) = mpsc::unbounded_channel();
            listeners().lock().unwrap().insert(port, sender);
            Listener { port, accepted }
        }

        pub(crate) async fn accept(&mut self) -> DuplexStream {
            self.accepted.recv().await.expect("listener registered")
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            listeners().lock().unwrap().remove(&self.port);
        }
    }

    /// The client half of a new connection to `port`; nothing listening is
    /// refused at once, as a closed loopback port.
    pub(super) fn connect(port: u16) -> Result<DuplexStream, String> {
        let refused = || "connect failed: Connection refused".to_owned();
        let listeners = listeners().lock().unwrap();
        let sender = listeners.get(&port).ok_or_else(refused)?;
        let (client, server) = tokio::io::duplex(64 * 1024);
        sender.send(server).map_err(|_| refused())?;
        Ok(client)
    }
}

pub async fn request(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
    timeouts: Timeouts,
    reach: Reach,
) -> Result<Response, String> {
    let target = parse_url(url)?;
    timeout(timeouts.total, async {
        let stream = timeout(timeouts.connect, connect(&target, reach))
            .await
            .map_err(|_| "connect timed out".to_owned())??;
        exchange(stream, method, &target, headers, body).await
    })
    .await
    .map_err(|_| "request timed out".to_owned())?
}

async fn exchange(
    mut stream: Conn,
    method: &str,
    target: &Target,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> Result<Response, String> {
    let mut head = format!(
        "{method} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nAccept: */*\r\n",
        target.path, target.authority
    );
    for (name, value) in headers {
        if name.contains(['\r', '\n']) || value.contains(['\r', '\n']) {
            return Err("invalid header".to_owned());
        }
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(body) = body {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    stream
        .write_all(head.as_bytes())
        .await
        .map_err(|e| format!("write failed: {e}"))?;
    if let Some(body) = body {
        stream
            .write_all(body.as_bytes())
            .await
            .map_err(|e| format!("write failed: {e}"))?;
    }
    stream
        .flush()
        .await
        .map_err(|e| format!("write failed: {e}"))?;
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    let mut parser = ResponseParser::default();
    loop {
        if let Some(response) = parser.parse(&buffer, method, false)? {
            return Ok(response);
        }
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|e| format!("read failed: {e}"))?;
        if n == 0 {
            return parser
                .parse(&buffer, method, true)?
                .ok_or_else(|| "connection closed before a complete response".to_owned());
        }
        if buffer.len() + n > MAX_RESPONSE_BYTES {
            return Err("response too large".to_owned());
        }
        buffer.extend_from_slice(&chunk[..n]);
    }
}

/// Parse a buffered response in one go. Returns `None` while more bytes
/// are needed.
#[cfg(test)]
fn parse_response(buffer: &[u8], method: &str, eof: bool) -> Result<Option<Response>, String> {
    ResponseParser::default().parse(buffer, method, eof)
}

/// Decode a whole chunked body in one go (`None`: incomplete).
#[cfg(test)]
fn decode_chunked(data: &[u8]) -> Result<Option<Vec<u8>>, String> {
    Chunked::at(0).advance(data)
}

/// First `needle` in `buffer[from..]`, as an offset into `buffer`.
fn find(buffer: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    buffer
        .get(from..)?
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|at| at + from)
}

/// How a buffered response's body is delimited.
#[derive(Debug)]
enum BodyKind {
    Empty,
    Chunked(Chunked),
    Length(usize),
    Close,
}

/// The parsed head of a buffered response.
#[derive(Debug)]
struct Head {
    status: u16,
    body_start: usize,
    body: BodyKind,
    content_type: Option<String>,
}

/// Incremental [`exchange`] response parser (review r31 #6). `exchange`
/// appends to one buffer and calls [`ResponseParser::parse`] after every
/// read. The head is parsed once, and a chunked body is decoded from where
/// the previous call stopped, so a large response costs one pass instead
/// of one pass per read. Results and error texts are those of parsing the
/// whole buffer from the start each time.
#[derive(Debug, Default)]
struct ResponseParser {
    /// Where the next header-end search starts.
    head_scan: usize,
    head: Option<Head>,
}

impl ResponseParser {
    /// `buffer` must only ever grow between calls.
    fn parse(
        &mut self,
        buffer: &[u8],
        method: &str,
        eof: bool,
    ) -> Result<Option<Response>, String> {
        if self.head.is_none() {
            let Some(header_end) = find(buffer, self.head_scan, b"\r\n\r\n") else {
                // A terminator split across reads starts in the last 3 bytes.
                self.head_scan = buffer.len().saturating_sub(3);
                return if eof {
                    Err("malformed response".to_owned())
                } else {
                    Ok(None)
                };
            };
            self.head = Some(parse_head(buffer, header_end, method)?);
        }
        let Some(head) = self.head.as_mut() else {
            return Ok(None);
        };
        let rest = &buffer[head.body_start..];
        let body: Vec<u8> = match &mut head.body {
            BodyKind::Empty => Vec::new(),
            BodyKind::Chunked(chunks) => match chunks.advance(buffer)? {
                Some(body) => body,
                None if eof => return Err("truncated chunked body".to_owned()),
                None => return Ok(None),
            },
            BodyKind::Length(length) => {
                if rest.len() < *length {
                    return if eof {
                        Err("truncated body".to_owned())
                    } else {
                        Ok(None)
                    };
                }
                rest[..*length].to_vec()
            }
            BodyKind::Close if eof => rest.to_vec(),
            BodyKind::Close => return Ok(None),
        };
        Ok(Some(Response {
            status: head.status,
            body: String::from_utf8_lossy(&body).into_owned(),
            content_type: head.content_type.clone(),
        }))
    }
}

/// Parse the head ending at `header_end` (the offset of its `\r\n\r\n`).
fn parse_head(buffer: &[u8], header_end: usize, method: &str) -> Result<Head, String> {
    let head = std::str::from_utf8(&buffer[..header_end]).map_err(|_| "malformed response")?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let mut parts = status_line.split(' ');
    if !parts.next().unwrap_or("").starts_with("HTTP/") {
        return Err("malformed status line".to_owned());
    }
    let status: u16 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| "malformed status line".to_owned())?;
    let mut length = None;
    let mut chunked = false;
    let mut content_type = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-type") {
            content_type.get_or_insert_with(|| value.to_owned());
        } else if name.eq_ignore_ascii_case("content-length") {
            length = Some(value.parse::<usize>().map_err(|_| "bad content-length")?);
        } else if name.eq_ignore_ascii_case("transfer-encoding")
            && value.to_ascii_lowercase().contains("chunked")
        {
            chunked = true;
        }
    }
    let body_start = header_end + 4;
    let no_body =
        method == "HEAD" || status == 204 || status == 304 || (100..200).contains(&status);
    let body = if no_body {
        BodyKind::Empty
    } else if chunked {
        BodyKind::Chunked(Chunked::at(body_start))
    } else if let Some(length) = length {
        BodyKind::Length(length)
    } else {
        BodyKind::Close
    };
    Ok(Head {
        status,
        body_start,
        body,
        content_type,
    })
}

/// Incremental chunked-body decoder over a growing buffer.
#[derive(Debug)]
struct Chunked {
    /// Offset of the next undecoded byte (a size line, or chunk data when
    /// `size` is set).
    pos: usize,
    /// Where the next size-line CRLF search starts.
    scan: usize,
    /// The current chunk's size, once its size line has been parsed.
    size: Option<usize>,
    out: Vec<u8>,
}

impl Chunked {
    fn at(pos: usize) -> Self {
        Chunked {
            pos,
            scan: pos,
            size: None,
            out: Vec::new(),
        }
    }

    /// Decode as far as `buffer` allows: the whole body once the last
    /// chunk is in, `None` while more bytes are needed.
    fn advance(&mut self, buffer: &[u8]) -> Result<Option<Vec<u8>>, String> {
        loop {
            let size = match self.size {
                Some(size) => size,
                None => {
                    let Some(line_end) = find(buffer, self.scan, b"\r\n") else {
                        // A CRLF split across reads starts at the last byte.
                        self.scan = buffer.len().saturating_sub(1).max(self.pos);
                        return Ok(None);
                    };
                    let size_text = std::str::from_utf8(&buffer[self.pos..line_end])
                        .map_err(|_| "bad chunk size")?;
                    let size_text = size_text.split(';').next().unwrap_or("").trim();
                    let size =
                        usize::from_str_radix(size_text, 16).map_err(|_| "bad chunk size")?;
                    self.pos = line_end + 2;
                    if size == 0 {
                        return Ok(Some(std::mem::take(&mut self.out)));
                    }
                    // `size + 2` wraps for a size near usize::MAX (release
                    // builds have no overflow checks) and the slice below
                    // then panics; no chunk can be larger than the whole
                    // response cap anyway.
                    size.checked_add(2)
                        .filter(|_| size <= MAX_RESPONSE_BYTES)
                        .ok_or("chunk too large")?;
                    self.size = Some(size);
                    size
                }
            };
            if buffer.len() - self.pos < size + 2 {
                return Ok(None);
            }
            if &buffer[self.pos + size..self.pos + size + 2] != b"\r\n" {
                return Err("bad chunk terminator".to_owned());
            }
            self.out
                .extend_from_slice(&buffer[self.pos..self.pos + size]);
            self.pos += size + 2;
            self.scan = self.pos;
            self.size = None;
        }
    }
}

// ── inference upstream (the `/v1/llama` proxy) ────────────────────────

/// How the body of an upstream response ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Framing {
    /// No body (HEAD, 1xx, 204, 304).
    Empty,
    /// `Content-Length` bytes remain.
    Length(usize),
    /// `Transfer-Encoding: chunked`; `0` while a size line is expected,
    /// else the bytes left in the current chunk plus its CRLF.
    Chunked {
        left: usize,
        crlf: bool,
    },
    /// Close-delimited.
    Close,
    Done,
}

/// An upstream response whose headers have been read and whose body is
/// read incrementally.
pub struct Upstream {
    pub status: u16,
    /// The response header fields as received, in order (C77, #37).
    pub headers: Vec<(String, String)>,
    stream: Conn,
    buffer: Vec<u8>,
    framing: Framing,
}

/// Why an upstream request failed before its response headers arrived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenError {
    pub message: String,
    /// True when TCP/TLS connection failed before any request bytes were sent.
    pub connect_failed: bool,
}

impl OpenError {
    fn other(message: impl Into<String>) -> Self {
        OpenError {
            message: message.into(),
            connect_failed: false,
        }
    }

    fn connect(message: impl Into<String>) -> Self {
        OpenError {
            message: message.into(),
            connect_failed: true,
        }
    }
}

/// Send `head` (request line and header lines, already in wire order,
/// without the blank line) and `body`, then read the response headers.
/// Connecting must finish within `connect_deadline`; connecting, sending
/// and receiving the headers together share one `deadline`.
pub async fn open_upstream(
    url: &str,
    head: &[u8],
    body: &[u8],
    method: &str,
    connect_deadline: Duration,
    deadline: Duration,
) -> Result<Upstream, OpenError> {
    let target = parse_url(url).map_err(OpenError::other)?;
    timeout(
        deadline,
        open_exchange(target, head, body, method, connect_deadline),
    )
    .await
    .map_err(|_| OpenError::other("timed out waiting for response headers"))?
}

async fn open_exchange(
    target: Target,
    head: &[u8],
    body: &[u8],
    method: &str,
    connect_deadline: Duration,
) -> Result<Upstream, OpenError> {
    // Workloads: no bearer is sent upstream.
    let stream = timeout(connect_deadline, connect(&target, Reach::Any))
        .await
        .map_err(|_| OpenError::connect("connect timed out"))?
        .map_err(OpenError::connect)?;
    open_on(stream, head, body, method).await
}

/// Send the request on a connected `stream` and read the response headers.
async fn open_on(
    mut stream: Conn,
    head: &[u8],
    body: &[u8],
    method: &str,
) -> Result<Upstream, OpenError> {
    let fail = |what: &str| OpenError::other(what);
    let mut request = Vec::with_capacity(head.len() + 2 + body.len());
    request.extend_from_slice(head);
    request.extend_from_slice(b"\r\n");
    request.extend_from_slice(body);
    stream
        .write_all(&request)
        .await
        .map_err(|e| OpenError::other(format!("write failed: {e}")))?;
    stream
        .flush()
        .await
        .map_err(|e| OpenError::other(format!("write failed: {e}")))?;
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    let header_end = loop {
        if let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break end;
        }
        if buffer.len() > 1024 * 1024 {
            return Err(fail("response headers too large"));
        }
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|e| OpenError::other(format!("read failed: {e}")))?;
        if n == 0 {
            return Err(fail("connection closed before response headers"));
        }
        buffer.extend_from_slice(&chunk[..n]);
    };
    let head_text =
        std::str::from_utf8(&buffer[..header_end]).map_err(|_| fail("malformed response"))?;
    let (status, framing) = upstream_framing(head_text, method)?;
    let headers = head_text
        .split("\r\n")
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_owned(), value.trim().to_owned()))
        .collect();
    buffer.drain(..header_end + 4);
    Ok(Upstream {
        status,
        headers,
        stream,
        buffer,
        framing,
    })
}

fn upstream_framing(head: &str, method: &str) -> Result<(u16, Framing), OpenError> {
    let bad = || OpenError::other("malformed status line");
    let mut lines = head.split("\r\n");
    let mut parts = lines.next().unwrap_or("").split(' ');
    if !parts.next().unwrap_or("").starts_with("HTTP/") {
        return Err(bad());
    }
    let status: u16 = parts.next().and_then(|s| s.parse().ok()).ok_or_else(bad)?;
    let mut length = None;
    let mut chunked = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let (name, value) = (name.trim(), value.trim());
        if name.eq_ignore_ascii_case("content-length") {
            length = value.parse::<usize>().ok();
        } else if name.eq_ignore_ascii_case("transfer-encoding")
            && value.to_ascii_lowercase().contains("chunked")
        {
            chunked = true;
        }
    }
    let framing = if method == "HEAD" || matches!(status, 204 | 304) || status < 200 {
        Framing::Empty
    } else if chunked {
        Framing::Chunked {
            left: 0,
            crlf: false,
        }
    } else if let Some(length) = length {
        Framing::Length(length)
    } else {
        Framing::Close
    };
    Ok((status, framing))
}

/// The end of an upstream body read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BodyEnd {
    /// The framing said the body is complete.
    Complete,
    /// The upstream closed, reset or broke framing first.
    Truncated,
    /// No byte arrived within the idle budget.
    Idle,
}

impl Upstream {
    /// The next decoded piece of the body, or how it ended.
    pub async fn next_chunk(&mut self, idle: Duration) -> Result<Vec<u8>, BodyEnd> {
        loop {
            if let Some(piece) = self.take_decoded()? {
                return Ok(piece);
            }
            let mut chunk = [0u8; 16 * 1024];
            let n = match timeout(idle, self.stream.read(&mut chunk)).await {
                Err(_) => return Err(BodyEnd::Idle),
                Ok(Err(_)) => {
                    // Any read error (TCP RST, broken pipe, TLS EOF without
                    // close_notify) cuts the body even when close-delimited.
                    self.framing = Framing::Done;
                    return Err(BodyEnd::Truncated);
                }
                Ok(Ok(0)) => {
                    // Close-delimited bodies end on clean EOF; anything else was cut.
                    let end = if self.framing == Framing::Close {
                        BodyEnd::Complete
                    } else {
                        BodyEnd::Truncated
                    };
                    self.framing = Framing::Done;
                    return Err(end);
                }
                Ok(Ok(n)) => n,
            };
            self.buffer.extend_from_slice(&chunk[..n]);
        }
    }

    /// Decode what is buffered: `Ok(Some)` data, `Ok(None)` need more
    /// bytes, `Err` the body ended.
    fn take_decoded(&mut self) -> Result<Option<Vec<u8>>, BodyEnd> {
        loop {
            match self.framing {
                Framing::Empty | Framing::Done => {
                    self.framing = Framing::Done;
                    return Err(BodyEnd::Complete);
                }
                Framing::Length(0) => {
                    self.framing = Framing::Done;
                    return Err(BodyEnd::Complete);
                }
                Framing::Length(left) => {
                    if self.buffer.is_empty() {
                        return Ok(None);
                    }
                    let n = left.min(self.buffer.len());
                    self.framing = Framing::Length(left - n);
                    return Ok(Some(self.buffer.drain(..n).collect()));
                }
                Framing::Close => {
                    if self.buffer.is_empty() {
                        return Ok(None);
                    }
                    return Ok(Some(std::mem::take(&mut self.buffer)));
                }
                Framing::Chunked { left: 0, crlf } => {
                    if crlf {
                        if self.buffer.len() < 2 {
                            return Ok(None);
                        }
                        if &self.buffer[..2] != b"\r\n" {
                            self.framing = Framing::Done;
                            return Err(BodyEnd::Truncated);
                        }
                        self.buffer.drain(..2);
                        self.framing = Framing::Chunked {
                            left: 0,
                            crlf: false,
                        };
                        continue;
                    }
                    let Some(line_end) = self.buffer.windows(2).position(|w| w == b"\r\n") else {
                        if self.buffer.len() > 4096 {
                            self.framing = Framing::Done;
                            return Err(BodyEnd::Truncated);
                        }
                        return Ok(None);
                    };
                    let size = std::str::from_utf8(&self.buffer[..line_end])
                        .ok()
                        .and_then(|t| {
                            usize::from_str_radix(t.split(';').next().unwrap_or("").trim(), 16).ok()
                        });
                    self.buffer.drain(..line_end + 2);
                    match size {
                        Some(0) => {
                            self.framing = Framing::Done;
                            return Err(BodyEnd::Complete);
                        }
                        Some(size) => {
                            self.framing = Framing::Chunked {
                                left: size,
                                crlf: true,
                            }
                        }
                        None => {
                            self.framing = Framing::Done;
                            return Err(BodyEnd::Truncated);
                        }
                    }
                }
                Framing::Chunked { left, crlf } => {
                    if self.buffer.is_empty() {
                        return Ok(None);
                    }
                    let n = left.min(self.buffer.len());
                    self.framing = Framing::Chunked {
                        left: left - n,
                        crlf,
                    };
                    return Ok(Some(self.buffer.drain(..n).collect()));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A one-shot HTTP server on `bind` answering 200 "ok"; returns its port.
    async fn one_shot(bind: &str) -> u16 {
        let listener = tokio::net::TcpListener::bind(bind).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf).await;
                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .await;
            }
        });
        port
    }

    /// C52: agent RPC connects only to an address that resolved to the
    /// LAN, and to exactly that address.
    #[tokio::test]
    async fn agent_rpc_connects_only_to_lan_addresses() {
        // Public literals are refused before any connection is attempted.
        for url in [
            "http://8.8.8.8:8766/services",
            "http://[2001:4860:4860::8888]:8766/services",
            "http://[::ffff:8.8.8.8]:8766/services",
            "http://0x08080808:8766/services",
            "http://134744072:8766/services",
        ] {
            let error = request("GET", url, &[], None, FAST, Reach::Lan)
                .await
                .unwrap_err();
            assert!(error.contains("is not a LAN address"), "{url}: {error}");
        }
        assert!(
            resolve("::ffff:8.8.8.8", 1, Reach::Lan)
                .await
                .unwrap_err()
                .contains("not a LAN address")
        );
        // A hostname resolving to loopback is accepted; every address
        // returned is LAN.
        let addrs = resolve("localhost", 8766, Reach::Lan).await.unwrap();
        assert!(!addrs.is_empty());
        assert!(
            addrs
                .iter()
                .all(|a| a.ip().is_loopback() && a.port() == 8766)
        );
        // ... and a request to it reaches the server.
        let port = one_shot("127.0.0.1:0").await;
        let response = request(
            "GET",
            &format!("http://localhost:{port}/services"),
            &[],
            None,
            FAST,
            Reach::Lan,
        )
        .await
        .unwrap();
        assert_eq!((response.status, response.body.as_str()), (200, "ok"));
        let port = one_shot("127.0.0.1:0").await;
        let response = request(
            "GET",
            &format!("http://127.0.0.1:{port}/"),
            &[],
            None,
            FAST,
            Reach::Lan,
        )
        .await
        .unwrap();
        assert_eq!(response.status, 200);
        // Workload traffic is not LAN-restricted: a public literal is
        // resolved and returned as is (no connection is made here).
        assert_eq!(
            resolve("8.8.8.8", 80, Reach::Any).await.unwrap(),
            vec!["8.8.8.8:80".parse().unwrap()]
        );
    }

    #[test]
    fn huge_chunk_sizes_are_refused_not_wrapped() {
        // Review r31 L-chunk: `ffffffffffffffff + 2` wrapped to 1.
        assert_eq!(
            decode_chunked(b"ffffffffffffffff\r\nx").unwrap_err(),
            "chunk too large"
        );
        assert_eq!(
            decode_chunked(b"fffffffffffffffe\r\nxyz\r\n0\r\n\r\n").unwrap_err(),
            "chunk too large"
        );
        let over = format!("{:x}\r\n", MAX_RESPONSE_BYTES + 1);
        assert_eq!(
            decode_chunked(over.as_bytes()).unwrap_err(),
            "chunk too large"
        );
        // A complete response through `parse_response` gets the error too.
        let response =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\nx";
        assert!(parse_response(response, "GET", true).is_err());
        // Ordinary chunks still decode.
        assert_eq!(
            decode_chunked(b"3\r\nabc\r\n0\r\n\r\n").unwrap(),
            Some(b"abc".to_vec())
        );
        assert_eq!(decode_chunked(b"3\r\nab").unwrap(), None);
    }

    #[test]
    fn upstream_framing_from_headers() {
        let f = |head: &str, method: &str| upstream_framing(head, method).unwrap();
        assert_eq!(
            f("HTTP/1.1 200 OK\r\nContent-Length: 5", "POST"),
            (200, Framing::Length(5))
        );
        assert_eq!(
            f("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked", "POST"),
            (
                200,
                Framing::Chunked {
                    left: 0,
                    crlf: false
                }
            )
        );
        assert_eq!(f("HTTP/1.0 500 X", "POST"), (500, Framing::Close));
        assert_eq!(
            f("HTTP/1.1 200 OK\r\nContent-Length: 5", "HEAD").1,
            Framing::Empty
        );
        assert_eq!(f("HTTP/1.1 204 No Content", "GET").1, Framing::Empty);
        assert!(upstream_framing("garbage", "GET").is_err());
    }

    #[test]
    fn url_parsing() {
        let t = parse_url("http://10.0.0.5:8766/services").unwrap();
        assert_eq!(
            (t.host.as_str(), t.port, t.path.as_str()),
            ("10.0.0.5", 8766, "/services")
        );
        let t = parse_url("http://node//services").unwrap();
        assert_eq!(
            (t.host.as_str(), t.port, t.path.as_str()),
            ("node", 80, "//services")
        );
        let t = parse_url("http://[::1]:9/x?y").unwrap();
        assert_eq!(
            (t.host.as_str(), t.port, t.path.as_str()),
            ("::1", 9, "/x?y")
        );
        assert!(parse_url("/services").is_err());
        assert!(parse_url("ftp://h/services").is_err());
        assert!(parse_url("http://h:notaport/").is_err());
        assert!(!parse_url("http://h/").unwrap().tls);
    }

    #[test]
    fn https_url_parsing() {
        let t = parse_url("https://agent.lan/services").unwrap();
        assert!(t.tls);
        assert_eq!(
            (
                t.host.as_str(),
                t.port,
                t.authority.as_str(),
                t.path.as_str()
            ),
            ("agent.lan", 443, "agent.lan", "/services")
        );
        let t = parse_url("https://127.0.0.1:8766").unwrap();
        assert_eq!(
            (t.tls, t.host.as_str(), t.port, t.path.as_str()),
            (true, "127.0.0.1", 8766, "/")
        );
        let t = parse_url("https://[::1]/x").unwrap();
        assert_eq!((t.host.as_str(), t.port), ("::1", 443));
        assert!(parse_url("https://h:notaport/").is_err());
        assert!(parse_url("https:///x").is_err());
        assert!(parse_url("HTTPS://h/").is_err());
    }

    const TEST_ROOT: &str = "-----BEGIN CERTIFICATE-----
MIIBkjCCATmgAwIBAgIUCny949WvDuhYC9sxXgtZy/yy4jcwCgYIKoZIzj0EAwIw
HjEcMBoGA1UEAwwTd2l0Y2hncmlkLXRlc3Qtcm9vdDAgFw0yNjEyMjEwNjUxNDFa
GA8yMTI2MTEyNzA2NTE0MVowHjEcMBoGA1UEAwwTd2l0Y2hncmlkLXRlc3Qtcm9v
dDBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IABHay2wTqL2UundeR+tieWGnK6bcJ
tbGW+pg2IeKEb+6As7SbJaNXwD9NOsbAI8GSOz2hdJa3tj/mt2T6m9i2eaOjUzBR
MB0GA1UdDgQWBBTwlhMXsXrUxVyyorEO/00Dka+PYDAfBgNVHSMEGDAWgBTwlhMX
sXrUxVyyorEO/00Dka+PYDAPBgNVHRMBAf8EBTADAQH/MAoGCCqGSM49BAMCA0cA
MEQCIC4q0rN53MhxLalrlL2kx0tKEnH6pNsMvaWX8A9JZwk1AiANwpFRyL4xz08c
bqtg6MtvYW2Vs38AqtVy9y4HakqDOA==
-----END CERTIFICATE-----
";

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wg-client-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn trust_roots_from_pem_files() {
        let dir = temp_dir("roots");
        let good = dir.join("good.pem");
        std::fs::write(&good, format!("comment line\n{TEST_ROOT}\n{TEST_ROOT}")).unwrap();
        assert_eq!(load_roots(&good).unwrap().len(), 2);
        assert!(build_tls_config(Ok(good)).is_ok());

        let missing = dir.join("missing.pem");
        assert!(load_roots(&missing).unwrap_err().contains("missing.pem"));
        let garbage = dir.join("garbage.pem");
        std::fs::write(&garbage, b"\x00\xffnot a certificate\n").unwrap();
        assert!(load_roots(&garbage).is_err());
        let empty = dir.join("empty.pem");
        std::fs::write(&empty, b"").unwrap();
        assert!(load_roots(&empty).is_err());
        let corrupt = dir.join("corrupt.pem");
        std::fs::write(
            &corrupt,
            "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        assert!(load_roots(&corrupt).is_err());
        let truncated = dir.join("truncated.pem");
        std::fs::write(&truncated, &TEST_ROOT[..200]).unwrap();
        assert!(load_roots(&truncated).is_err());
        assert!(load_roots(&dir).is_err());

        assert_eq!(
            build_tls_config(Err("no CA bundle found".to_owned())).unwrap_err(),
            "no CA bundle found".to_owned()
        );
        assert!(build_tls_config(Ok(garbage)).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bundle_choice_follows_curl_then_openssl_then_system() {
        let env = |vars: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                vars.iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| (*v).to_owned())
            }
        };
        let all = |_: &Path| true;
        let both = &[("CURL_CA_BUNDLE", "/c.pem"), ("SSL_CERT_FILE", "/s.pem")];
        assert_eq!(pick_bundle(env(both), all), Ok("/c.pem".into()));
        let only_ssl = &[("SSL_CERT_FILE", "/s.pem")];
        assert_eq!(pick_bundle(env(only_ssl), all), Ok("/s.pem".into()));
        let empty_curl = &[("CURL_CA_BUNDLE", ""), ("SSL_CERT_FILE", "/s.pem")];
        assert_eq!(pick_bundle(env(empty_curl), all), Ok("/s.pem".into()));
        assert_eq!(
            pick_bundle(env(&[]), all),
            Ok("/etc/ssl/certs/ca-certificates.crt".into())
        );
        let rhel = |p: &Path| p == Path::new("/etc/pki/tls/certs/ca-bundle.crt");
        assert_eq!(
            pick_bundle(env(&[("CURL_CA_BUNDLE", "")]), rhel),
            Ok("/etc/pki/tls/certs/ca-bundle.crt".into())
        );
        let macos = |p: &Path| p == Path::new("/etc/ssl/cert.pem");
        assert_eq!(pick_bundle(env(&[]), macos), Ok("/etc/ssl/cert.pem".into()));
        assert_eq!(pick_bundle(env(only_ssl), macos), Ok("/s.pem".into()));
        assert_eq!(
            pick_bundle(env(&[]), |_| false),
            Err("no CA bundle found".to_owned())
        );
        // Fail closed: a configured but missing file is still the choice,
        // never replaced by $SSL_CERT_FILE or a system bundle.
        let only_system = |p: &Path| p.starts_with("/etc");
        assert_eq!(pick_bundle(env(both), only_system), Ok("/c.pem".into()));
        assert_eq!(pick_bundle(env(only_ssl), only_system), Ok("/s.pem".into()));
        let dir = temp_dir("failclosed");
        let missing = dir.join("absent.pem");
        let named = missing.to_string_lossy().into_owned();
        let error = build_tls_config(pick_bundle(
            |name: &str| (name == "CURL_CA_BUNDLE").then(|| named.clone()),
            |p: &Path| p.is_file(),
        ))
        .unwrap_err();
        assert!(error.contains("absent.pem"), "{error}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A stream that yields scripted reads (bytes or errors), then EOF,
    /// and swallows writes: stands in for a TLS session.
    struct Scripted(std::collections::VecDeque<std::io::Result<Vec<u8>>>);

    impl AsyncRead for Scripted {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            match self.get_mut().0.pop_front() {
                Some(Ok(bytes)) => {
                    buf.put_slice(&bytes);
                    Poll::Ready(Ok(()))
                }
                Some(Err(e)) => Poll::Ready(Err(e)),
                None => Poll::Ready(Ok(())),
            }
        }
    }

    impl AsyncWrite for Scripted {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    /// A TLS session sending a close-delimited response, then either a
    /// clean end (`close_notify`: EOF) or an abrupt one (tokio-rustls
    /// reports `UnexpectedEof`).
    fn tls_close_delimited(clean: bool) -> Conn {
        let mut reads = std::collections::VecDeque::new();
        reads.push_back(Ok(
            b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\npart".to_vec()
        ));
        if !clean {
            reads.push_back(Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "peer closed connection without sending TLS close_notify",
            )));
        }
        Conn::Tls(Box::new(Scripted(reads)))
    }

    #[tokio::test]
    async fn tls_eof_without_close_notify_truncates_close_delimited_bodies() {
        let target = parse_url("https://127.0.0.1/x").unwrap();
        let ok = exchange(tls_close_delimited(true), "GET", &target, &[], None).await;
        assert_eq!(
            ok,
            Ok(Response {
                status: 200,
                body: "part".into(),
                content_type: None,
            })
        );
        let cut = exchange(tls_close_delimited(false), "GET", &target, &[], None).await;
        assert!(cut.unwrap_err().starts_with("read failed:"));

        let idle = Duration::from_secs(5);
        let mut clean = open_on(
            tls_close_delimited(true),
            b"GET /x HTTP/1.1\r\n",
            b"",
            "GET",
        )
        .await
        .unwrap();
        assert_eq!(clean.next_chunk(idle).await, Ok(b"part".to_vec()));
        assert_eq!(clean.next_chunk(idle).await, Err(BodyEnd::Complete));
        let mut abrupt = open_on(
            tls_close_delimited(false),
            b"GET /x HTTP/1.1\r\n",
            b"",
            "GET",
        )
        .await
        .unwrap();
        assert_eq!(abrupt.next_chunk(idle).await, Ok(b"part".to_vec()));
        assert_eq!(abrupt.next_chunk(idle).await, Err(BodyEnd::Truncated));
    }

    #[test]
    fn response_content_type_is_the_first_one_sent_c80() {
        let typed = b"HTTP/1.1 404 Not Found\r\ncontent-type:  application/json \r\n\
            Content-Type: text/html\r\nContent-Length: 2\r\n\r\n{}";
        let response = parse_response(typed, "GET", false).unwrap().unwrap();
        assert_eq!(response.content_type.as_deref(), Some("application/json"));
        let bare = b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nx";
        let response = parse_response(bare, "GET", false).unwrap().unwrap();
        assert_eq!(response.content_type, None);
    }

    #[test]
    fn response_framing() {
        let full = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n[]";
        assert_eq!(
            parse_response(full, "GET", false).unwrap(),
            Some(Response {
                status: 200,
                body: "[]".into(),
                content_type: None,
            })
        );
        assert_eq!(
            parse_response(&full[..full.len() - 1], "GET", false).unwrap(),
            None
        );
        let chunked =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n[1\r\n1\r\n]\r\n0\r\n\r\n";
        assert_eq!(
            parse_response(chunked, "GET", false).unwrap().unwrap().body,
            "[1]"
        );
        let close = b"HTTP/1.0 503 X\r\n\r\nbusy";
        assert_eq!(parse_response(close, "GET", false).unwrap(), None);
        assert_eq!(
            parse_response(close, "GET", true).unwrap().unwrap().status,
            503
        );
        let empty = b"HTTP/1.1 204 No Content\r\n\r\n";
        assert_eq!(
            parse_response(empty, "POST", false).unwrap().unwrap().body,
            ""
        );
    }

    // ── review r31 #6: the incremental parser against the old one ─────

    /// The pre-r31-#6 parser, verbatim: re-scans and re-decodes the whole
    /// buffer on every call. The oracle for the incremental one.
    /// Parse a buffered response. Returns `None` while more bytes are needed.
    fn old_parse_response(
        buffer: &[u8],
        method: &str,
        eof: bool,
    ) -> Result<Option<Response>, String> {
        let Some(header_end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") else {
            return if eof {
                Err("malformed response".to_owned())
            } else {
                Ok(None)
            };
        };
        let head = std::str::from_utf8(&buffer[..header_end]).map_err(|_| "malformed response")?;
        let mut lines = head.split("\r\n");
        let status_line = lines.next().unwrap_or("");
        let mut parts = status_line.split(' ');
        if !parts.next().unwrap_or("").starts_with("HTTP/") {
            return Err("malformed status line".to_owned());
        }
        let status: u16 = parts
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| "malformed status line".to_owned())?;
        let mut length = None;
        let mut chunked = false;
        let mut content_type = None;
        for line in lines {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            let name = name.trim();
            let value = value.trim();
            if name.eq_ignore_ascii_case("content-type") {
                content_type.get_or_insert_with(|| value.to_owned());
            } else if name.eq_ignore_ascii_case("content-length") {
                length = Some(value.parse::<usize>().map_err(|_| "bad content-length")?);
            } else if name.eq_ignore_ascii_case("transfer-encoding")
                && value.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
        let rest = &buffer[header_end + 4..];
        let no_body =
            method == "HEAD" || status == 204 || status == 304 || (100..200).contains(&status);
        let body: Vec<u8> = if no_body {
            Vec::new()
        } else if chunked {
            match old_decode_chunked(rest)? {
                Some(body) => body,
                None if eof => return Err("truncated chunked body".to_owned()),
                None => return Ok(None),
            }
        } else if let Some(length) = length {
            if rest.len() < length {
                return if eof {
                    Err("truncated body".to_owned())
                } else {
                    Ok(None)
                };
            }
            rest[..length].to_vec()
        } else if eof {
            rest.to_vec()
        } else {
            return Ok(None);
        };
        Ok(Some(Response {
            status,
            body: String::from_utf8_lossy(&body).into_owned(),
            content_type,
        }))
    }

    fn old_decode_chunked(mut data: &[u8]) -> Result<Option<Vec<u8>>, String> {
        let mut out = Vec::new();
        loop {
            let Some(line_end) = data.windows(2).position(|w| w == b"\r\n") else {
                return Ok(None);
            };
            let size_text = std::str::from_utf8(&data[..line_end]).map_err(|_| "bad chunk size")?;
            let size_text = size_text.split(';').next().unwrap_or("").trim();
            let size = usize::from_str_radix(size_text, 16).map_err(|_| "bad chunk size")?;
            data = &data[line_end + 2..];
            if size == 0 {
                return Ok(Some(out));
            }
            // `size + 2` wraps for a size near usize::MAX (release builds have
            // no overflow checks) and the slice below then panics; no chunk
            // can be larger than the whole response cap anyway.
            let end = size
                .checked_add(2)
                .filter(|_| size <= MAX_RESPONSE_BYTES)
                .ok_or("chunk too large")?;
            if data.len() < end {
                return Ok(None);
            }
            out.extend_from_slice(&data[..size]);
            data = &data[end..];
        }
    }

    /// A tiny deterministic generator for split points.
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self, bound: usize) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 33) as usize) % bound.max(1)
        }
    }

    fn chunked(head: &str, pieces: &[&[u8]], trailer: &str) -> Vec<u8> {
        let mut out = head.as_bytes().to_vec();
        for (n, piece) in pieces.iter().enumerate() {
            let ext = if n % 3 == 1 { ";ext=1" } else { "" };
            out.extend_from_slice(format!("{:x}{ext}\r\n", piece.len()).as_bytes());
            out.extend_from_slice(piece);
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(format!("0\r\n{trailer}\r\n").as_bytes());
        out
    }

    /// Feed `bytes` to one incremental parser in random-sized reads and
    /// check that after every read it answers exactly what the old
    /// whole-buffer parser answers, then the same at EOF.
    fn agrees(bytes: &[u8], method: &str, seed: u64, max_read: usize) {
        let mut rng = Lcg(seed);
        let mut parser = ResponseParser::default();
        let mut buffer = Vec::new();
        let mut at = 0;
        loop {
            let new = parser.parse(&buffer, method, false);
            let old = old_parse_response(&buffer, method, false);
            assert_eq!(
                new,
                old,
                "seed {seed} at {} of {}",
                buffer.len(),
                bytes.len()
            );
            if !matches!(new, Ok(None)) {
                return;
            }
            if at == bytes.len() {
                break;
            }
            let n = (1 + rng.next(max_read)).min(bytes.len() - at);
            buffer.extend_from_slice(&bytes[at..at + n]);
            at += n;
        }
        assert_eq!(
            parser.parse(&buffer, method, true),
            old_parse_response(&buffer, method, true),
            "seed {seed} at EOF"
        );
    }

    #[test]
    fn incremental_parse_matches_the_whole_buffer_parse() {
        let te = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
        let mixed: Vec<Vec<u8>> = (0..40)
            .map(|n| {
                (0..(n * 7) % 23 + 1)
                    .map(|b| b"\r\nab\xff"[b % 5])
                    .collect()
            })
            .collect();
        let mixed: Vec<&[u8]> = mixed.iter().map(Vec::as_slice).collect();
        let mut cases: Vec<(Vec<u8>, &str)> = vec![
            (chunked(te, &mixed, ""), "GET"),
            (chunked(te, &mixed, "X-T: 1\r\n"), "GET"),
            (chunked(te, &[&b"x"[..]; 300], ""), "GET"),
            (chunked(te, &mixed, "")[..400].to_vec(), "GET"),
            (
                b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\nhello world+extra".to_vec(),
                "GET",
            ),
            (
                b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\nhello".to_vec(),
                "GET",
            ),
            (
                b"HTTP/1.1 200 OK\r\nServer: x\r\n\r\nclose-delimited body".to_vec(),
                "GET",
            ),
            (
                b"HTTP/1.1 204 No Content\r\nContent-Length: 5\r\n\r\n".to_vec(),
                "GET",
            ),
            (
                b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n".to_vec(),
                "HEAD",
            ),
            (
                b"HTTP/1.1 200 OK\r\nContent-Length: nope\r\n\r\n".to_vec(),
                "GET",
            ),
            (b"HTTP/1.1 OK\r\n\r\n".to_vec(), "GET"),
            (b"FTP/1.1 200 OK\r\n\r\n".to_vec(), "GET"),
            (b"HTTP/1.1 200 \xff\r\n\r\n".to_vec(), "GET"),
            (b"HTTP/1.1 200 OK\r\nno terminator".to_vec(), "GET"),
            (format!("{te}3\r\nabc\r\nzz\r\n").into_bytes(), "GET"),
            (
                [format!("{te}3\r\nabc\r\n").as_bytes(), b"\xff\r\n"].concat(),
                "GET",
            ),
            (format!("{te}ffffffffffffffff\r\nx").into_bytes(), "GET"),
            (
                format!("{te}{:x}\r\nx", MAX_RESPONSE_BYTES + 1).into_bytes(),
                "GET",
            ),
            (format!("{te}3\r\nab").into_bytes(), "GET"),
        ];
        // `\r\n` landing exactly on read boundaries.
        cases.push((chunked(te, &[b"\r", b"\n", b"\r\n"], ""), "GET"));
        for (bytes, method) in &cases {
            for seed in 0..40 {
                for max_read in [1, 3, 17, 512] {
                    agrees(bytes, method, seed, max_read);
                }
            }
        }
    }

    #[test]
    fn a_large_chunked_response_decodes_in_one_pass_and_matches() {
        // 8 MiB in chunks of 1..4096 bytes, fed in 16 KiB reads.
        let mut rng = Lcg(7);
        let mut expected = Vec::new();
        let mut pieces = Vec::new();
        while expected.len() < 8 * 1024 * 1024 {
            let piece: Vec<u8> = (0..1 + rng.next(4096))
                .map(|_| rng.next(256) as u8)
                .collect();
            expected.extend_from_slice(&piece);
            pieces.push(piece);
        }
        let pieces: Vec<&[u8]> = pieces.iter().map(Vec::as_slice).collect();
        let bytes = chunked(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n",
            &pieces,
            "",
        );
        let mut parser = ResponseParser::default();
        let mut buffer = Vec::new();
        let mut response = None;
        for read in bytes.chunks(16 * 1024) {
            if let Some(done) = parser.parse(&buffer, "GET", false).unwrap() {
                response = Some(done);
                break;
            }
            buffer.extend_from_slice(read);
        }
        let response = match response {
            Some(response) => response,
            None => parser.parse(&buffer, "GET", false).unwrap().unwrap(),
        };
        assert_eq!(response.status, 200);
        assert_eq!(response.body, String::from_utf8_lossy(&expected));
        assert_eq!(
            Some(response),
            old_parse_response(&bytes, "GET", false).unwrap()
        );
    }

    #[tokio::test]
    async fn read_error_on_close_delimited_upstream_is_truncated() {
        let mut reads = std::collections::VecDeque::new();
        reads.push_back(Ok(
            b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\npart".to_vec()
        ));
        reads.push_back(Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "connection reset by peer",
        )));
        let mut upstream = open_on(
            Conn::Tls(Box::new(Scripted(reads))),
            b"GET /x HTTP/1.1\r\n",
            b"",
            "GET",
        )
        .await
        .unwrap();
        let idle = Duration::from_secs(5);
        assert_eq!(upstream.next_chunk(idle).await, Ok(b"part".to_vec()));
        assert_eq!(upstream.next_chunk(idle).await, Err(BodyEnd::Truncated));
    }

    #[test]
    fn chunked_advance_rejects_bad_terminator_and_parse_url_rejects_host_controls() {
        assert_eq!(
            decode_chunked(b"2\r\nokXX0\r\n\r\n").unwrap_err(),
            "bad chunk terminator"
        );
        for bad in [
            "http://host\r\nX-Injected: 1/x",
            "http://host name/x",
            "http://[::1\r\n]:8766/x",
            "http://host\x7f/x",
        ] {
            assert!(parse_url(bad).is_err(), "{bad:?}");
        }
    }
}
