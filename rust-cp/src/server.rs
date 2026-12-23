//! The HTTP accept loop (review r31 #4).
//!
//! `axum::serve` installs no hyper timer, so hyper's header-read timeout
//! never fires, and it accepts without bound. This loop serves each
//! connection with hyper's HTTP/1 builder (what axum's hyper-util `auto`
//! builder runs when, as here, only `http1` is enabled), plus:
//!
//! - a `TokioTimer` and a header-read timeout. The `auto` builder is not
//!   used because it first waits, untimed, for bytes to sniff the protocol
//!   version, so a connection that sends nothing would never time out.
//!   hyper arms the timer while it
//!   waits for a request head (including an idle keep-alive connection
//!   waiting for its next request) and disarms it once the head is parsed.
//!   It never applies to a request body or a response, so `/events` SSE,
//!   streamed inference and long handlers are not cut.
//! - a cap on open connections. When it is reached the loop stops calling
//!   `accept` until a connection closes; new clients wait in the kernel
//!   backlog instead of being reset.
//!
//! Graceful shutdown matches `axum::serve(..).with_graceful_shutdown`: on
//! the signal stop accepting, ask every connection to finish its in-flight
//! request, and wait for them to close, but for at most
//! [`Limits::drain_timeout`] ([`DRAIN_TIMEOUT`], 10 s): an in-flight
//! inference stream gets that long to finish, after which `serve` returns
//! anyway so the caller can checkpoint and exit before systemd's SIGKILL
//! (rust-agent/DEVIATIONS.md C51). Endless streams such as `/events` are
//! ended by their producers on the same signal (`App::shutting_down`).

use std::future::Future;
use std::io;
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use axum::Router;
use hyper::server::conn::http1::Builder;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, watch};

/// Longest the shutdown drain waits for open connections to close.
pub const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

/// Connection limits for [`serve`].
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Longest wait for a complete request head.
    pub header_read_timeout: Duration,
    /// Most connections open at once.
    pub max_connections: usize,
    /// Longest the shutdown drain waits for connections to close.
    pub drain_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            header_read_timeout: Duration::from_secs(30),
            max_connections: 1024,
            drain_timeout: DRAIN_TIMEOUT,
        }
    }
}

/// Serve `router` on `listener` until `shutdown` resolves, then drain.
pub async fn serve(
    listener: TcpListener,
    router: Router,
    limits: Limits,
    shutdown: impl Future<Output = ()> + Send + 'static,
) {
    // Dropping `signal_rx` closes the channel: the shutdown broadcast.
    let (signal_tx, signal_rx) = watch::channel(());
    tokio::spawn(async move {
        shutdown.await;
        drop(signal_rx);
    });
    // Every connection task holds a `close_rx`; the drain waits for all.
    let (close_tx, close_rx) = watch::channel(());
    let slots = Arc::new(Semaphore::new(limits.max_connections.max(1)));
    let mut builder = Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(limits.header_read_timeout);

    loop {
        let permit = tokio::select! {
            permit = Arc::clone(&slots).acquire_owned() => match permit {
                Ok(permit) => permit,
                Err(_) => break,
            },
            () = signal_tx.closed() => break,
        };
        let stream = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                Err(error) => {
                    accept_error(error).await;
                    continue;
                }
            },
            () = signal_tx.closed() => break,
        };
        let builder = builder.clone();
        let service = TowerToHyperService::new(router.clone());
        let signal_tx = signal_tx.clone();
        let close_rx = close_rx.clone();
        tokio::spawn(async move {
            let mut conn = pin!(
                builder
                    .serve_connection(TokioIo::new(Lingering::new(stream)), service)
                    .with_upgrades()
            );
            let mut signalled = pin!(signal_tx.closed());
            let mut draining = false;
            loop {
                tokio::select! {
                    _ = conn.as_mut() => break,
                    () = &mut signalled, if !draining => {
                        draining = true;
                        conn.as_mut().graceful_shutdown();
                    }
                }
            }
            drop(permit);
            drop(close_rx);
        });
    }

    drop(close_rx);
    drop(listener);
    if tokio::time::timeout(limits.drain_timeout, close_tx.closed())
        .await
        .is_err()
    {
        eprintln!(
            "[http] shutdown: {} connection(s) still open after {} s; exiting anyway",
            close_tx.receiver_count(),
            limits.drain_timeout.as_secs_f64()
        );
    }
}

/// Most bytes a closing connection reads and discards.
const LINGER_BYTES: usize = 4 << 20;
/// Longest a closing connection waits for the client to finish.
const LINGER_TIME: Duration = Duration::from_secs(2);

/// The accepted socket, with a bounded lingering close. hyper answers
/// some requests before reading their body (an answer decided from the
/// head, such as the CP's 404, 401 or 413 of review r31 M3, or a body
/// limit), half-closes, then drops the socket.
/// Dropping it with unread bytes queued makes the kernel send RST, which
/// can discard the answer before the client reads it (macOS). Here
/// `poll_shutdown` half-closes and then reads and discards until the
/// client closes, `LINGER_BYTES` or `LINGER_TIME`, whichever comes first.
/// It runs in the connection's own task and holds its connection slot.
struct Lingering {
    stream: TcpStream,
    drain: Option<Drain>,
}

struct Drain {
    deadline: Pin<Box<tokio::time::Sleep>>,
    left: usize,
    write_closed: bool,
}

impl Lingering {
    fn new(stream: TcpStream) -> Self {
        Lingering {
            stream,
            drain: None,
        }
    }
}

impl AsyncRead for Lingering {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Lingering {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let drain = this.drain.get_or_insert_with(|| Drain {
            deadline: Box::pin(tokio::time::sleep(LINGER_TIME)),
            left: LINGER_BYTES,
            write_closed: false,
        });
        if !drain.write_closed {
            ready!(Pin::new(&mut this.stream).poll_shutdown(cx))?;
            drain.write_closed = true;
        }
        let mut scratch = [0u8; 8192];
        loop {
            if drain.left == 0 || drain.deadline.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Ok(()));
            }
            let mut buf = ReadBuf::new(&mut scratch);
            match ready!(Pin::new(&mut this.stream).poll_read(cx, &mut buf)) {
                Ok(()) if !buf.filled().is_empty() => {
                    drain.left = drain.left.saturating_sub(buf.filled().len());
                }
                // EOF (the client is done) or a read error: close now.
                _ => return Poll::Ready(Ok(())),
            }
        }
    }
}

/// axum's accept-error policy: per-connection errors are skipped; anything
/// else (EMFILE, ENFILE, ENOMEM) backs off for a second.
async fn accept_error(error: io::Error) {
    if matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    ) {
        return;
    }
    eprintln!("[http] accept error: {error}");
    tokio::time::sleep(Duration::from_secs(1)).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, Bytes};
    use axum::routing::{get, post};
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use std::time::Instant;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::sync::mpsc;

    /// A response body fed by a channel: one frame per message.
    struct Feed(mpsc::Receiver<Bytes>);

    impl hyper::body::Body for Feed {
        type Data = Bytes;
        type Error = std::convert::Infallible;
        fn poll_frame(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Option<Result<hyper::body::Frame<Bytes>, Self::Error>>> {
            self.0
                .poll_recv(cx)
                .map(|chunk| chunk.map(|chunk| Ok(hyper::body::Frame::data(chunk))))
        }
    }

    /// `GET /drip`: ten chunks, `gap` apart. `POST /echo`: the body back.
    fn app(gap: Duration) -> Router {
        Router::new()
            .route(
                "/drip",
                get(move || async move {
                    let (tx, rx) = mpsc::channel(1);
                    tokio::spawn(async move {
                        for n in 0..10 {
                            tokio::time::sleep(gap).await;
                            if tx.send(Bytes::from(format!("tick {n}\n"))).await.is_err() {
                                return;
                            }
                        }
                    });
                    Body::new(Feed(rx))
                }),
            )
            // A stream that never ends (an `/events` feed that ignores
            // shutdown, or a stuck inference stream).
            .route(
                "/forever",
                get(|| async {
                    let (tx, rx) = mpsc::channel::<Bytes>(1);
                    tokio::spawn(async move {
                        while tx.send(Bytes::from_static(b"tick\n")).await.is_ok() {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    });
                    Body::new(Feed(rx))
                }),
            )
            .route("/echo", post(|body: Bytes| async move { body }))
            // Answers without reading the body.
            .route(
                "/refuse",
                post(|| async { (axum::http::StatusCode::PAYLOAD_TOO_LARGE, "no") }),
            )
    }

    async fn start(
        limits: Limits,
        gap: Duration,
    ) -> (
        std::net::SocketAddr,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(serve(listener, app(gap), limits, async move {
            let _ = stop_rx.await;
        }));
        (addr, stop_tx, task)
    }

    fn short() -> Limits {
        Limits {
            header_read_timeout: Duration::from_millis(400),
            max_connections: 64,
            ..Limits::default()
        }
    }

    /// Read until EOF; `None` if the peer is still open after `limit`.
    async fn read_to_close(stream: &mut TcpStream, limit: Duration) -> Option<String> {
        let mut out = Vec::new();
        let done = tokio::time::timeout(limit, async {
            let mut buf = [0u8; 4096];
            loop {
                match stream.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => out.extend_from_slice(&buf[..n]),
                }
            }
        })
        .await;
        done.ok()
            .map(|()| String::from_utf8_lossy(&out).into_owned())
    }

    /// An answer sent before the body is read reaches a client that is
    /// still uploading, with a clean EOF, and the drain is bounded.
    #[tokio::test]
    async fn an_answer_before_the_body_reaches_a_client_that_keeps_uploading() {
        let (addr, _stop, _task) = start(short(), Duration::from_millis(1)).await;
        for _ in 0..5 {
            let stream = TcpStream::connect(addr).await.unwrap();
            let (mut rd, mut wr) = stream.into_split();
            wr.write_all(b"POST /refuse HTTP/1.1\r\nHost: x\r\nContent-Length: 70000000\r\n\r\n")
                .await
                .unwrap();
            let writer = tokio::spawn(async move {
                let data = vec![b'x'; 256 * 1024];
                let mut sent = 0usize;
                while sent < 1 << 30 && wr.write_all(&data).await.is_ok() {
                    sent += data.len();
                }
                sent
            });
            let mut got = Vec::new();
            let read =
                tokio::time::timeout(Duration::from_secs(20), rd.read_to_end(&mut got)).await;
            assert!(matches!(read, Ok(Ok(_))), "{read:?}");
            let text = String::from_utf8_lossy(&got);
            assert!(text.starts_with("HTTP/1.1 413 "), "{text}");
            assert!(text.ends_with("no"), "{text}");
            let sent = tokio::time::timeout(Duration::from_secs(20), writer)
                .await
                .expect("the server kept draining an endless upload")
                .unwrap();
            assert!(sent < 1 << 30, "{sent} bytes taken");
        }
    }

    fn cp_app() -> std::sync::Arc<crate::App> {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::init(&db).unwrap();
        let config = crate::config::Config {
            host: "127.0.0.1".into(),
            port: 0,
            data_dir: None,
            stale_node_seconds: 90,
            measure_min_uptime_s: 45,
            auth: crate::config::AuthConfig {
                shared_secret: "s3cret".into(),
                protect_read: false,
                protect_inference: false,
            },
            curl_search_path: None,
        };
        crate::App::new(config, db)
    }

    /// The CP's early answers (404 past 64 KiB, 401 past 4 MiB, 413 past
    /// 32 MiB; review r31 M3) are sent before the body is read. They must
    /// reach a client that is still uploading, and end in a clean EOF
    /// rather than a reset.
    #[tokio::test]
    async fn early_answers_reach_a_client_that_keeps_uploading() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = cp_app();
        let _task = tokio::spawn(serve(
            listener,
            crate::router(app),
            short(),
            std::future::pending(),
        ));
        let cases = [
            (
                "POST /nope HTTP/1.1\r\nHost: x\r\nContent-Length: 70000000\r\n\r\n",
                "404",
            ),
            (
                "POST /api/profiles HTTP/1.1\r\nHost: x\r\nContent-Length: 70000000\r\n\r\n",
                "401",
            ),
            (
                "POST /api/profiles HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer s3cret\r\nContent-Length: 70000000\r\n\r\n",
                "413",
            ),
        ];
        for (head, status) in cases {
            for _ in 0..3 {
                let stream = TcpStream::connect(addr).await.unwrap();
                let (mut rd, mut wr) = stream.into_split();
                wr.write_all(head.as_bytes()).await.unwrap();
                let writer = tokio::spawn(async move {
                    let data = vec![b'x'; 256 * 1024];
                    let mut sent = 0usize;
                    while sent < 1 << 30 && wr.write_all(&data).await.is_ok() {
                        sent += data.len();
                    }
                    sent
                });
                let mut got = Vec::new();
                let read =
                    tokio::time::timeout(Duration::from_secs(20), rd.read_to_end(&mut got)).await;
                assert!(matches!(read, Ok(Ok(_))), "{status}: {read:?}");
                let text = String::from_utf8_lossy(&got);
                assert!(text.starts_with(&format!("HTTP/1.1 {status} ")), "{text}");
                // Bounded: an endless upload is cut off after the M3 read
                // limit plus the linger cap (and socket buffers).
                let sent = tokio::time::timeout(Duration::from_secs(20), writer)
                    .await
                    .expect("the server kept draining an endless upload")
                    .unwrap();
                assert!(sent < 1 << 30, "{status}: {sent} bytes taken");
            }
        }
    }

    #[tokio::test]
    async fn a_trickled_request_head_is_dropped_after_the_timeout() {
        let (addr, _stop, _task) = start(short(), Duration::from_millis(1)).await;
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let began = Instant::now();
        stream.write_all(b"GET /drip HTTP/1.1\r\n").await.unwrap();
        // One header byte every 50 ms: never a complete head.
        let trickle = async {
            loop {
                tokio::time::sleep(Duration::from_millis(50)).await;
                if stream.write_all(b"X").await.is_err() {
                    break;
                }
            }
        };
        let closed = tokio::time::timeout(Duration::from_secs(5), trickle).await;
        assert!(closed.is_ok(), "the server kept a trickled head open");
        let elapsed = began.elapsed();
        assert!(elapsed >= Duration::from_millis(350), "{elapsed:?}");

        // A silent connection (no bytes at all) is dropped the same way.
        let mut idle = TcpStream::connect(addr).await.unwrap();
        assert!(
            read_to_close(&mut idle, Duration::from_secs(5))
                .await
                .is_some()
        );
    }

    #[tokio::test]
    async fn a_long_streamed_response_and_a_slow_body_are_not_cut() {
        // Ten chunks 150 ms apart: 1.5 s, almost 4x the head timeout.
        let (addr, _stop, _task) = start(short(), Duration::from_millis(150)).await;
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(b"GET /drip HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let reply = read_to_close(&mut stream, Duration::from_secs(10))
            .await
            .unwrap();
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
        for n in 0..10 {
            assert!(reply.contains(&format!("tick {n}\n")), "{reply}");
        }

        // A request body trickled over 1.2 s is still read in full.
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(
                b"POST /echo HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: 6\r\n\r\n",
            )
            .await
            .unwrap();
        for byte in b"abcdef" {
            tokio::time::sleep(Duration::from_millis(200)).await;
            stream.write_all(&[*byte]).await.unwrap();
        }
        let reply = read_to_close(&mut stream, Duration::from_secs(5))
            .await
            .unwrap();
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
        assert!(reply.ends_with("abcdef"), "{reply}");
    }

    #[tokio::test]
    async fn connections_past_the_cap_wait_instead_of_being_reset() {
        let limits = Limits {
            header_read_timeout: Duration::from_secs(30),
            max_connections: 2,
            ..Limits::default()
        };
        let (addr, _stop, _task) = start(limits, Duration::from_millis(1)).await;
        let first = TcpStream::connect(addr).await.unwrap();
        let _second = TcpStream::connect(addr).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        // The third connect completes in the kernel backlog, but nothing
        // serves it while two connections are open.
        let mut third = TcpStream::connect(addr).await.unwrap();
        third
            .write_all(b"POST /echo HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: 2\r\n\r\nok")
            .await
            .unwrap();
        assert!(
            read_to_close(&mut third, Duration::from_millis(500))
                .await
                .is_none()
        );
        drop(first);
        let reply = read_to_close(&mut third, Duration::from_secs(5))
            .await
            .unwrap();
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
        assert!(reply.ends_with("ok"), "{reply}");
    }

    #[tokio::test]
    async fn shutdown_stops_accepting_and_drains_in_flight_responses() {
        let (addr, stop, task) = start(short(), Duration::from_millis(100)).await;
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(b"GET /drip HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        stop.send(()).unwrap();
        // The keep-alive response in flight still finishes, then the
        // connection closes and the server returns.
        let reply = read_to_close(&mut stream, Duration::from_secs(5))
            .await
            .unwrap();
        assert!(reply.contains("tick 9\n"), "{reply}");
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        assert!(TcpStream::connect(addr).await.is_err());
    }

    /// C51: a response that never ends cannot hold shutdown hostage; the
    /// drain gives up after `drain_timeout` and `serve` returns.
    #[tokio::test]
    async fn shutdown_drain_is_bounded_by_the_drain_timeout() {
        let limits = Limits {
            drain_timeout: Duration::from_millis(300),
            ..short()
        };
        let (addr, stop, task) = start(limits, Duration::from_millis(1)).await;
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(b"GET /forever HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        let mut buf = [0u8; 256];
        let n = stream.read(&mut buf).await.unwrap();
        assert!(buf[..n].starts_with(b"HTTP/1.1 200"));
        let began = Instant::now();
        stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("serve kept waiting on an endless response")
            .unwrap();
        let waited = began.elapsed();
        assert!(waited >= Duration::from_millis(250), "{waited:?}");
        assert!(waited < Duration::from_secs(2), "{waited:?}");
        assert_eq!(Limits::default().drain_timeout, Duration::from_secs(10));
    }
}
