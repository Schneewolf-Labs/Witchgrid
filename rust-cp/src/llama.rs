//! The inference proxy `/v1/llama/{profile}/{suffix}` with auto-spawn and
//! cold-start readiness, following v0.9.7 `cp/cp.hml` (`LLAMA_PREFIX`,
//! `handle_llama_proxy`, `auto_spawn`, `auto_spawn_pinned`,
//! `auto_spawn_local`, `wait_for_service_ready`, `known_sources_for`) and
//! the streaming branch of `cp/http_server.hml::write_response`.
//!
//! One deliberate difference: cold starts are single-flight per resolved
//! profile ([`ColdStarts`]), where v0.9.7 places and spawns once per
//! request (C47, PARITY.md "Fixed release defects").
//!
//! A body `_auth_token` admits a request as in v0.9.7, but is never sent
//! on to the workload: [`without_auth_token`] cuts the member out of the
//! forwarded body (C73, issue #42; v0.9.7 forwards it as sent).
//!
//! Upstream timing is the budget the release's source asks for, not what
//! the release binary does (fixed release defect C61, PARITY.md "Fixed
//! release defects"). Measured against the pinned v0.9.7 binary, both
//! modes give up with a 502 when the workload has not sent response
//! headers within 20 s, whatever the 600 s budget passed in the source, and
//! an established stream ends silently after 60 s without a chunk
//! (`read_binary(60000)`). llama-server sends nothing on a non-streaming
//! completion until it has finished, and long prompt processing can go
//! more than 60 s between stream chunks, so here: response headers are
//! waited for up to 600 s in both modes ([`UPSTREAM_HEADERS`]), a buffered
//! request is bounded by 600 s as a whole ([`BUFFERED_TOTAL`]), and a
//! stream ends after 600 s without a chunk ([`STREAM_IDLE`]). A refused
//! connection is still an immediate 502 (a connect that hangs, after 20 s
//! as before: [`UPSTREAM_CONNECT`]), and the wire format (statuses,
//! content types, SSE framing, error bodies) is unchanged.
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::Bytes;
use http_body::Frame;
use rusqlite::Connection;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

use crate::App;
use crate::client::{self, BodyEnd, Upstream};
use crate::hjson::{self, HValue};
use crate::http::{Reply, Req};
use crate::hval::{HResult, Internal, bind, concat, opt, req as field};
use crate::lora_share;
use crate::placement::{
    self, apply_device, find_shared_join, pick_placement, pick_placement_local,
    pick_placement_via_alias, pick_port, resolve_device,
};
use crate::profiles::{all_profiles_map, fetch_profile_by_name};
use crate::registry::{extract_host, lookup_agent};
use crate::rpc;
use crate::services::{
    Target, find_service_for_profile, health_path_for, health_path_for_profile,
    resolve_profile_name,
};

pub const LLAMA_PREFIX: &str = "/v1/llama/";
/// `AUTOSPAWN_READY_TIMEOUT_SECONDS`.
pub const AUTOSPAWN_READY_TIMEOUT_SECONDS: i64 = 60;
/// The whole-request budget the release's source passes for an inference
/// request (`http_request_timeout`, 600 000 ms). A buffered request
/// (connect, response headers and body) never takes longer than this.
pub const BUFFERED_TOTAL: Duration = Duration::from_secs(600);
/// How long an upstream (buffered or streamed) may take to send its
/// response headers: the source's 600 s budget. Fixed release defect C61:
/// the v0.9.7 binary gives up after 20 s, so a non-streaming generation
/// longer than that (llama-server sends nothing until it has finished)
/// could not be proxied.
pub const UPSTREAM_HEADERS: Duration = BUFFERED_TOTAL;
/// How long connecting to an upstream may take: the 20 s the release
/// binary gives a request before it fails, which also bounds its connect.
/// A workload that cannot be reached is given up on as soon as before;
/// only a connected workload that is still working gets [`UPSTREAM_HEADERS`].
pub const UPSTREAM_CONNECT: Duration = Duration::from_secs(20);
/// How long an established stream may go without a chunk before it is
/// ended. Fixed release defect C61: the v0.9.7 binary ends it after 60 s
/// (`read_binary(60000)`), which long prompt processing between chunks
/// can exceed. As in the release, a stream has no total cap.
pub const STREAM_IDLE: Duration = Duration::from_secs(600);
/// Upper bound on a buffered upstream body. The release has none.
pub const MAX_BUFFERED_BYTES: usize = 64 * 1024 * 1024;
/// Pause between readiness probes (`sleep(1.0)`).
const READY_POLL: Duration = Duration::from_secs(1);

const PROFILE_REQUIRED: &str = r#"{"error":"profile required: /v1/llama/{profile}/{path}"}"#;
const BUFFERED_FAILURE: &str = "HTTP request failed or timed out";
const STREAM_FAILURE: &str = "Streaming HTTP connection failed or timed out";

/// Split the raw target after the prefix into `(profile, suffix)`. The
/// profile is everything up to the first `/` (a query string with no
/// slash stays part of it); the suffix keeps its leading `/` and query.
pub fn split_target(path: &str) -> (String, String) {
    let after = path.get(LLAMA_PREFIX.len()..).unwrap_or("");
    match after.find('/') {
        None => (after.to_owned(), "/".to_owned()),
        Some(slash) => (after[..slash].to_owned(), after[slash..].to_owned()),
    }
}

/// Hemlock strings are NUL-terminated: request and buffered response
/// bodies end at the first NUL byte.
pub fn c_string(bytes: &[u8]) -> &[u8] {
    match bytes.iter().position(|&b| b == 0) {
        Some(nul) => &bytes[..nul],
        None => bytes,
    }
}

/// `payload?.stream == true` for a body that parses as a JSON object.
pub fn wants_stream(body: &[u8]) -> bool {
    if body.is_empty() {
        return false;
    }
    match hjson::parse(body) {
        Ok(value @ HValue::Obj(_)) => value.get("stream") == Some(&HValue::Bool(true)),
        _ => false,
    }
}

/// The libwebsockets request head the release sends upstream, in wire
/// order. Streams add `User-Agent` and `Accept`. `Host` carries no port.
pub fn upstream_head(
    method: &str,
    suffix: &str,
    host: &str,
    body_len: usize,
    stream: bool,
) -> String {
    let mut head = format!(
        "{method} {suffix} HTTP/1.1\r\nPragma: no-cache\r\nCache-Control: no-cache\r\n\
         Host: {host}\r\nOrigin: http://{host}\r\nconnection: close\r\n"
    );
    if stream {
        head.push_str(
            "User-Agent: hemlock/1.0\r\nAccept: text/event-stream, application/json, */*\r\n",
        );
    }
    head.push_str("Content-Type: application/json\r\n");
    if body_len > 0 {
        head.push_str(&format!("Content-Length: {body_len}\r\n"));
    }
    head
}

fn error_reply(status: u16, message: String) -> Reply {
    Reply::value(status, &json!({"error": message}))
}

pub async fn handle(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let (alias, suffix) = split_target(&req.path);
    if alias.is_empty() {
        return Ok(Reply::json(400, PROFILE_REQUIRED));
    }
    let profile_name = resolve_profile_name(&app.db(), &alias)?;
    let looked_at = app.cold_starts.completed();
    let target = match find_service_for_profile(app, &profile_name).await? {
        Some(target) => target,
        None => match cold_start(app, &profile_name, looked_at).await? {
            Ok(target) => target,
            Err(reply) => return Ok(reply),
        },
    };
    let body = without_auth_token(c_string(&req.raw));
    Ok(forward(&target, &suffix, &req.method, &body).await)
}

/// The body sent to the workload: `body` without its top-level
/// `_auth_token` members (fixed release defect C73, issue #42). That member
/// is the CP's credential (a body fallback for the bearer, [`crate::auth`]);
/// v0.9.7 forwards it to the workload inside the body, where it ends up in
/// workload logs and prompts. Only the members' bytes are cut out (with
/// one separating comma), so the rest of the body is exactly as sent: no
/// re-serialization, key order, number spelling and whitespace kept. A body
/// without such a member, or that is not a JSON object, is returned as is.
/// Keys are compared decoded, so `"\u005fauth_token"` counts too.
/// `Content-Length` follows, as the upstream head is built from the length.
pub fn without_auth_token(body: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    use std::borrow::Cow;
    let Some(members) = object_members(body) else {
        return Cow::Borrowed(body);
    };
    let is_token = |&(key_start, key_end, _): &(usize, usize, usize)| {
        serde_json::from_slice::<String>(&body[key_start..key_end])
            .is_ok_and(|key| key == crate::auth::BODY_TOKEN_KEY)
    };
    if !members.iter().any(is_token) {
        return Cow::Borrowed(body);
    }
    let (Some(first), Some(last)) = (members.first(), members.last()) else {
        return Cow::Borrowed(body);
    };
    let mut out = body[..first.0].to_vec();
    let mut previous_end: Option<usize> = None;
    for member in &members {
        if is_token(member) {
            continue;
        }
        if let Some(end) = previous_end {
            // The separator that followed the previous kept member.
            let next_start = members.iter().find(|m| m.0 > end).map_or(member.0, |m| m.0);
            out.extend_from_slice(&body[end..next_start]);
        }
        out.extend_from_slice(&body[member.0..member.2]);
        previous_end = Some(member.2);
    }
    out.extend_from_slice(&body[last.2..]);
    Cow::Owned(out)
}

/// The top-level members of a JSON object body as `(key start, key end,
/// value end)` byte offsets (key spans include the quotes), or `None` when
/// the body is not shaped as one object. Values are skipped, not checked.
fn object_members(body: &[u8]) -> Option<Vec<(usize, usize, usize)>> {
    let ws = |mut i: usize| {
        while body.get(i).is_some_and(|b| b" \t\n\r".contains(b)) {
            i += 1;
        }
        i
    };
    let mut i = ws(0);
    if body.get(i) != Some(&b'{') {
        return None;
    }
    i = ws(i + 1);
    let mut members = Vec::new();
    if body.get(i) == Some(&b'}') {
        return (ws(i + 1) == body.len()).then_some(members);
    }
    loop {
        if body.get(i) != Some(&b'"') {
            return None;
        }
        let key_start = i;
        let key_end = skip_string(body, i)?;
        i = ws(key_end);
        if body.get(i) != Some(&b':') {
            return None;
        }
        let value_end = skip_value(body, ws(i + 1))?;
        members.push((key_start, key_end, value_end));
        i = ws(value_end);
        match body.get(i) {
            Some(b',') => i = ws(i + 1),
            Some(b'}') => return (ws(i + 1) == body.len()).then_some(members),
            _ => return None,
        }
    }
}

/// End offset (past the closing quote) of the string starting at `i`.
fn skip_string(body: &[u8], mut i: usize) -> Option<usize> {
    i += 1;
    loop {
        match body.get(i)? {
            b'\\' => i += 2,
            b'"' => return Some(i + 1),
            _ => i += 1,
        }
    }
}

/// End offset of the JSON value starting at `i`: a string, a bracketed
/// value (nesting followed through strings), or a bare scalar.
fn skip_value(body: &[u8], mut i: usize) -> Option<usize> {
    match body.get(i)? {
        b'"' => skip_string(body, i),
        b'{' | b'[' => {
            let mut depth = 0usize;
            loop {
                match body.get(i)? {
                    b'"' => {
                        i = skip_string(body, i)?;
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(i + 1);
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
        }
        _ => {
            let start = i;
            while body.get(i).is_some_and(|b| !b" \t\n\r,}]{[\":".contains(b)) {
                i += 1;
            }
            (i > start).then_some(i)
        }
    }
}

/// Send the request to the running workload at `target` and relay its
/// answer: streamed when the body asks for `stream: true`, else buffered.
pub(crate) async fn forward(target: &Target, suffix: &str, method: &str, body: &[u8]) -> Reply {
    let url = format!("http://{}:{}{}", target.host, concat(&target.port), suffix);
    if wants_stream(body) {
        let head = upstream_head(method, suffix, &target.host, body.len(), true);
        return match client::open_upstream(
            &url,
            &head,
            body,
            method,
            UPSTREAM_CONNECT,
            UPSTREAM_HEADERS,
        )
        .await
        {
            Ok(upstream) => Reply::stream(upstream.status, SseBody::pump(upstream)),
            Err(_) => unreachable_reply(&url, STREAM_FAILURE),
        };
    }
    let head = upstream_head(method, suffix, &target.host, body.len(), false);
    let buffered = tokio::time::timeout(
        BUFFERED_TOTAL,
        buffered_exchange(&url, &head, body, method, UPSTREAM_HEADERS),
    )
    .await;
    match buffered {
        Ok(Some((status, bytes))) => Reply::bytes(status, c_string(&bytes).to_vec()),
        _ => unreachable_reply(&url, BUFFERED_FAILURE),
    }
}

fn unreachable_reply(url: &str, failure: &str) -> Reply {
    error_reply(502, format!("llama-server unreachable at {url}: {failure}"))
}

/// The whole upstream answer, or `None` for the release's 502. Response
/// headers are waited for up to `headers`. A body cut short by the
/// upstream is returned as received, as the release does. The caller
/// bounds the whole exchange.
pub(crate) async fn buffered_exchange(
    url: &str,
    head: &str,
    body: &[u8],
    method: &str,
    headers: Duration,
) -> Option<(u16, Vec<u8>)> {
    let mut upstream = client::open_upstream(url, head, body, method, UPSTREAM_CONNECT, headers)
        .await
        .ok()?;
    let mut out = Vec::new();
    loop {
        // The caller's outer bound (BUFFERED_TOTAL for the proxy) is what
        // limits the body; this idle budget never fires before it.
        match upstream.next_chunk(BUFFERED_TOTAL).await {
            Ok(piece) => {
                if out.len() + piece.len() > MAX_BUFFERED_BYTES {
                    return None;
                }
                out.extend_from_slice(&piece);
            }
            Err(BodyEnd::Complete | BodyEnd::Truncated) => return Some((upstream.status, out)),
            Err(BodyEnd::Idle) => return None,
        }
    }
}

// ── streaming body ────────────────────────────────────────────────────

/// A response body fed chunk by chunk from an upstream. The upstream is
/// read by a task that stops, and closes the upstream connection, when
/// the client goes away; the one-slot channel gives backpressure.
pub struct SseBody {
    rx: mpsc::Receiver<Bytes>,
}

impl std::fmt::Debug for SseBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SseBody")
    }
}

impl SseBody {
    /// A body fed by another task; it ends when `tx` is dropped.
    pub fn from_channel(rx: mpsc::Receiver<Bytes>) -> Self {
        SseBody { rx }
    }

    pub fn pump(mut upstream: Upstream) -> Self {
        let (tx, rx) = mpsc::channel::<Bytes>(1);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = tx.closed() => break,
                    next = upstream.next_chunk(STREAM_IDLE) => match next {
                        Ok(piece) => {
                            if tx.send(Bytes::from(piece)).await.is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    },
                }
            }
            // Dropping `upstream` closes the connection to the workload.
        });
        SseBody { rx }
    }
}

impl http_body::Body for SseBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        self.rx
            .poll_recv(cx)
            .map(|piece| piece.map(|data| Ok(Frame::data(data))))
    }
}

// ── auto-spawn ────────────────────────────────────────────────────────

/// `wait_for_service_ready`: probe, sleep a second, repeat until HTTP 200
/// (ready) or `timeout_seconds` of wall-clock time have passed. Fixed
/// release defect C70 (issues #45, #68): v0.9.7 counts `timeout_seconds`
/// probes, and each probe may take its whole 5 s client timeout, so an
/// upstream that accepts and then hangs stretches the budget to ~6x. Here
/// the deadline is fixed when the wait starts, and every probe and pause
/// is clipped to the time left, so the wait ends at the deadline.
/// `timeout_seconds <= 0` answers false without a probe.
pub async fn wait_for_service_ready(
    host: &str,
    port: &Value,
    health_path: &str,
    timeout_seconds: i64,
) -> bool {
    let url = format!("http://{host}:{}{health_path}", concat(port));
    let budget = Duration::from_secs(u64::try_from(timeout_seconds).unwrap_or(0));
    // None: a budget past the clock's range, i.e. no deadline at all.
    let deadline = tokio::time::Instant::now().checked_add(budget);
    let left = || deadline.map(|d| d.saturating_duration_since(tokio::time::Instant::now()));
    loop {
        let remaining = left();
        if remaining.is_some_and(|r| r.is_zero()) || budget.is_zero() {
            return false;
        }
        let clip = |d: Duration| remaining.map_or(d, |r| d.min(r));
        let probe = client::Timeouts {
            connect: clip(client::PROBE.connect),
            total: clip(client::PROBE.total),
        };
        if let Ok(response) =
            client::request("GET", &url, &[], None, probe, client::Reach::Any).await
            && response.status == 200
        {
            return true;
        }
        match left() {
            Some(r) if r.is_zero() => return false,
            r => tokio::time::sleep(r.map_or(READY_POLL, |r| READY_POLL.min(r))).await,
        }
    }
}

type Spawned = Result<Target, Reply>;

// ── single-flight cold starts ─────────────────────────────────────────

/// In-flight cold starts, keyed by resolved profile name. v0.9.7 runs every
/// cold start on its own, so two requests that find no service both place
/// and spawn (and can pick the same port); here the second one waits for
/// the first and shares its outcome. Failures are never kept: the entry
/// goes when its start ends, and a later request starts again.
#[derive(Default)]
pub struct ColdStarts {
    state: std::sync::Mutex<ColdState>,
}

#[derive(Default)]
struct ColdState {
    /// Bumped by every successful start; see [`ColdStarts::completed`].
    completed: u64,
    next_id: u64,
    flights: std::collections::HashMap<String, Flight>,
    /// The latest successful start per profile, with its `completed` value.
    ready: std::collections::HashMap<String, (u64, Target)>,
}

struct Flight {
    id: u64,
    outcome: watch::Receiver<Option<Outcome>>,
}

/// A cold start's result, in a form every waiter can have a copy of.
#[derive(Clone, Debug)]
enum Outcome {
    Ready(Target),
    Refused {
        status: u16,
        headers: Vec<(String, String)>,
        body: String,
        raw: Option<Vec<u8>>,
    },
    Internal(String),
}

impl Outcome {
    fn of(result: HResult<Spawned>) -> Self {
        match result {
            Ok(Ok(target)) => Outcome::Ready(target),
            // Cold-start refusals are buffered JSON; a stream cannot occur.
            Ok(Err(reply)) => Outcome::Refused {
                status: reply.status,
                headers: reply.headers,
                body: reply.body,
                raw: reply.raw,
            },
            Err(Internal(error)) => Outcome::Internal(error),
        }
    }

    fn spawned(self) -> HResult<Spawned> {
        match self {
            Outcome::Ready(target) => Ok(Ok(target)),
            Outcome::Refused {
                status,
                headers,
                body,
                raw,
            } => Ok(Err(Reply {
                headers,
                raw,
                ..Reply::json(status, body)
            })),
            Outcome::Internal(error) => Err(Internal(error)),
        }
    }
}

impl ColdStarts {
    fn lock(&self) -> std::sync::MutexGuard<'_, ColdState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// A marker taken before a request looks for a running service: a
    /// start that succeeds after it answers that request too, even when
    /// it finished between the lookup and the request joining it.
    pub fn completed(&self) -> u64 {
        self.lock().completed
    }

    /// How many cold starts are in flight.
    pub fn in_flight(&self) -> usize {
        self.lock().flights.len()
    }
}

/// Owns a profile's in-flight entry. Dropping it removes the entry, so a
/// start that ends any way at all (finished, panicked, its task cancelled)
/// never leaves one behind; waiters then see the channel close.
struct FlightGuard {
    app: Arc<App>,
    profile: String,
    id: u64,
    outcome: watch::Sender<Option<Outcome>>,
}

impl FlightGuard {
    fn finish(self, outcome: Outcome) {
        {
            let mut state = self.app.cold_starts.lock();
            if let Outcome::Ready(target) = &outcome {
                state.completed += 1;
                let completed = state.completed;
                state
                    .ready
                    .insert(self.profile.clone(), (completed, target.clone()));
            }
            remove_flight(&mut state, &self.profile, self.id);
        }
        self.outcome.send_replace(Some(outcome));
    }
}

impl Drop for FlightGuard {
    fn drop(&mut self) {
        remove_flight(&mut self.app.cold_starts.lock(), &self.profile, self.id);
    }
}

fn remove_flight(state: &mut ColdState, profile: &str, id: u64) {
    if state.flights.get(profile).is_some_and(|f| f.id == id) {
        state.flights.remove(profile);
    }
}

enum Join {
    Wait(watch::Receiver<Option<Outcome>>),
    Lead(FlightGuard, watch::Receiver<Option<Outcome>>),
    Done(Target),
}

/// `auto_spawn`, at most once at a time per profile. The start runs in its
/// own task, so no requester's disconnect cancels it for the others; each
/// requester only waits for its outcome.
async fn cold_start(app: &Arc<App>, profile_name: &str, looked_at: u64) -> HResult<Spawned> {
    let join = {
        let mut state = app.cold_starts.lock();
        if let Some(flight) = state.flights.get(profile_name) {
            Join::Wait(flight.outcome.clone())
        } else if let Some((completed, target)) = state.ready.get(profile_name)
            && *completed > looked_at
        {
            Join::Done(target.clone())
        } else {
            state.next_id += 1;
            let id = state.next_id;
            let (tx, rx) = watch::channel(None);
            state.flights.insert(
                profile_name.to_owned(),
                Flight {
                    id,
                    outcome: rx.clone(),
                },
            );
            let guard = FlightGuard {
                app: Arc::clone(app),
                profile: profile_name.to_owned(),
                id,
                outcome: tx,
            };
            Join::Lead(guard, rx)
        }
    };
    let mut outcome = match join {
        Join::Done(target) => return Ok(Ok(target)),
        Join::Wait(rx) => rx,
        Join::Lead(guard, rx) => {
            tokio::spawn(async move {
                let result = auto_spawn(&guard.app, &guard.profile).await;
                guard.finish(Outcome::of(result));
            });
            rx
        }
    };
    let shared = match outcome.wait_for(Option::is_some).await {
        Ok(value) => value.clone(),
        Err(_) => None,
    };
    match shared {
        Some(outcome) => outcome.spawned(),
        None => Err(Internal(format!(
            "auto-spawn of {profile_name} ended without an outcome"
        ))),
    }
}

/// `auto_spawn(profile_name)`.
async fn auto_spawn(app: &Arc<App>, profile_name: &str) -> HResult<Spawned> {
    let name = Value::String(profile_name.to_owned());
    let stored = fetch_profile_by_name(&app.db(), &name)?;
    let Some(mut profile_h) = stored else {
        return Ok(Err(error_reply(
            503,
            format!("no agent advertises profile: {profile_name}"),
        )));
    };
    let device = resolve_device(None, &profile_h.to_serde())?;
    apply_device(&mut profile_h, &device)?;
    let profile = profile_h.to_serde();

    if opt(&profile, "pin")?.is_some() {
        return auto_spawn_pinned(app, profile_name, &profile).await;
    }
    if opt(&profile, "binary")?.and_then(Value::as_str) == Some("local") {
        return auto_spawn_local(app, profile_name, profile_h, &profile).await;
    }

    let mut pick = None;
    let mut resolved_model = None;
    if lora_share::is_sharing_profile(&profile)? {
        pick = find_shared_join(app, &name, &profile, None).await?;
        if let Some(p) = &pick {
            resolved_model = Some(p.model_path.clone());
        }
    }
    if pick.is_none()
        && let Some(alias) = opt(&profile, "model_alias")?
    {
        pick = pick_placement_via_alias(app, alias, &profile)?;
        if let Some(p) = &pick {
            resolved_model = Some(p.model_path.clone());
        }
    }
    if pick.is_none() {
        let Some(default_model) = opt(&profile, "default_model")?.cloned() else {
            return Ok(Err(no_model_reply(app, profile_name, &profile)?));
        };
        resolved_model = Some(default_model.clone());
        match pick_placement(app, &default_model, &profile)? {
            Err((status, message)) => return Ok(Err(error_reply(status, message))),
            Ok(found) => pick = found,
        }
    }
    let Some(pick) = pick else {
        return Ok(Err(error_reply(
            503,
            format!(
                "auto-spawn declined: no GPU has free VRAM for {profile_name} at context {}",
                concat(field(&profile, "context")?)
            ),
        )));
    };
    let default_port = field(&profile, "default_port")?.clone();
    let port = pick_port(app, &pick.agent_url, &default_port).await?;
    let payload = spawn_payload(
        profile_name,
        profile_h,
        resolved_model.as_ref(),
        &port,
        &pick.gpu_indices,
        &pick.tensor_split,
    );
    println!(
        "[autospawn] {profile_name} on {} gpus={} port={}",
        concat(&pick.node_id),
        gpu_csv(&pick.gpu_indices),
        concat(&port)
    );
    if let Err(reply) = post_spawn(app, &pick.agent_url, &payload).await {
        return Ok(Err(reply));
    }
    let host = extract_host(&pick.agent_url).to_owned();
    let binary = opt(&profile, "binary")?;
    if !wait_for_service_ready(
        &host,
        &port,
        health_path_for(binary),
        AUTOSPAWN_READY_TIMEOUT_SECONDS,
    )
    .await
    {
        return Ok(Err(error_reply(
            503,
            format!(
                "auto-spawned service did not become ready in {AUTOSPAWN_READY_TIMEOUT_SECONDS}s"
            ),
        )));
    }
    println!(
        "[autospawn] {profile_name} ready on {host}:{}",
        concat(&port)
    );
    Ok(Ok(Target { host, port }))
}

/// The 503 for a profile with neither a placeable `model_alias` nor a
/// `default_model`, with the release's hunt hints when an alias is set.
fn no_model_reply(app: &App, profile_name: &str, profile: &Value) -> HResult<Reply> {
    let alias = opt(profile, "model_alias")?;
    let shown = alias.map_or_else(|| "<none>".to_owned(), concat);
    let mut body = serde_json::Map::new();
    body.insert(
        "error".into(),
        Value::String(format!(
            "no running service for profile {profile_name} and no model resolvable (alias \
             '{shown}' not in any node's catalog and no default_model)"
        )),
    );
    if let Some(alias) = alias {
        body.insert("alias".into(), alias.clone());
        body.insert(
            "known_sources".into(),
            known_sources_for(app, &app.db(), alias, None)?,
        );
        body.insert(
            "hint".into(),
            Value::String(
                "POST /models/distribute {alias, target_node, source_kind?} to fetch it".into(),
            ),
        );
    }
    Ok(Reply::value(503, &Value::Object(body)))
}

/// `known_sources_for(alias, target_node)`: fresh peers that have the alias
/// on disk (no operator-state filter, unordered as in the release) other
/// than `target_node`, and every profile naming the alias with an
/// `hf_source`.
pub fn known_sources_for(
    app: &App,
    db: &Connection,
    alias: &Value,
    target_node: Option<&Value>,
) -> HResult<Value> {
    let Value::String(alias_text) = alias else {
        return Err(Internal("known_sources_for: alias must be a string".into()));
    };
    let mut statement = db.prepare(
        "select nm.node_id as node_id, nm.path as path, n.agent_url as agent_url \
         from node_models nm join nodes n on nm.node_id = n.node_id \
         where nm.alias = ? and n.agent_url is not null \
         and n.last_seen_at > datetime('now', ?)",
    )?;
    let rows: Vec<(rusqlite::types::Value, rusqlite::types::Value)> = statement
        .query_map(
            (
                bind(alias)?,
                format!("-{} seconds", app.config.stale_node_seconds),
            ),
            |r| Ok((r.get(0)?, r.get(2)?)),
        )?
        .collect::<Result<_, _>>()?;
    let mut peer = Vec::new();
    for (node_id, agent_url) in rows {
        let node_id = crate::hval::from_sql(node_id);
        if Some(&node_id) == target_node {
            continue; // can't pull from self
        }
        let agent_url = concat(&crate::hval::from_sql(agent_url));
        peer.push(json!({
            "node_id": node_id,
            "agent_url": agent_url,
            "blob_url": format!("{agent_url}/models/{alias_text}/blob"),
        }));
    }
    let mut hf = Vec::new();
    if let HValue::Obj(profiles) = all_profiles_map(db)? {
        for (name, p) in profiles {
            let p = p.to_serde();
            if opt(&p, "model_alias")?.and_then(Value::as_str) == Some(alias_text.as_str())
                && let Some(source) = opt(&p, "hf_source")?
            {
                hf.push(json!({
                    "profile": name,
                    "repo": field(source, "repo")?,
                    "file": field(source, "file")?,
                }));
            }
        }
    }
    Ok(json!({"peer": peer, "hf": hf}))
}

fn gpu_csv(gpus: &Value) -> String {
    match gpus {
        Value::Array(items) => items.iter().map(concat).collect::<Vec<_>>().join(","),
        other => concat(other),
    }
}

pub(crate) fn spawn_payload(
    profile_name: &str,
    profile: HValue,
    model: Option<&Value>,
    port: &Value,
    gpus: &Value,
    tensor_split: &Value,
) -> HValue {
    HValue::Obj(vec![
        ("profile_name".into(), HValue::Str(profile_name.to_owned())),
        ("profile".into(), profile),
        (
            "model".into(),
            model.map_or(HValue::Null, HValue::from_serde),
        ),
        ("port".into(), HValue::from_serde(port)),
        ("gpus".into(), HValue::from_serde(gpus)),
        ("tensor_split".into(), HValue::from_serde(tensor_split)),
    ])
}

/// `cp_post_json(<agent>/services, payload)`: transport failure is a 502,
/// a non-2xx answer is passed through.
async fn post_spawn(app: &Arc<App>, agent_url: &str, payload: &HValue) -> Result<(), Reply> {
    match rpc::post_json(app, &format!("{agent_url}/services"), payload).await {
        Err(error) => Err(error_reply(
            502,
            format!("auto-spawn: agent unreachable: {error}"),
        )),
        Ok(response) if !rpc::is_2xx(&response) => Err(Reply::json(response.status, response.body)),
        Ok(_) => Ok(()),
    }
}

/// `auto_spawn_pinned`: `POST /services {profile}` semantics, then wait on
/// the pinned node.
async fn auto_spawn_pinned(
    app: &Arc<App>,
    profile_name: &str,
    profile: &Value,
) -> HResult<Spawned> {
    let request = Req {
        method: "POST".into(),
        path: "/services".into(),
        authorization: None,
        body: json!({"profile": profile_name}).to_string(),
        raw: Vec::new(),
    };
    let reply = placement::spawn(app, &request).await?;
    if !(200..300).contains(&reply.status) {
        return Ok(Err(reply));
    }
    let svc = hjson::parse_str(&reply.body).map_err(Internal)?.to_serde();
    let node_id = field(&svc, "node_id")?.clone();
    let agent_url = lookup_agent(&app.db(), &bind(&node_id)?)?;
    let host = extract_host(agent_url.as_deref().unwrap_or("")).to_owned();
    let mut timeout = AUTOSPAWN_READY_TIMEOUT_SECONDS;
    let health_path = {
        let db = app.db();
        if opt(profile, "binary")?.and_then(Value::as_str) == Some("local") {
            let decl =
                placement::local_decl_on_node(&db, &node_id, opt(profile, "local_service")?)?;
            if let Some(t) = decl
                .as_ref()
                .map(|d| opt(d, "startup_timeout_s"))
                .transpose()?
                .flatten()
            {
                timeout = crate::hval::to_i64(t)?;
            }
        }
        health_path_for_profile(&db, Some(profile))?
    };
    let port = field(&svc, "port")?.clone();
    println!(
        "[autospawn] {profile_name} (pinned) on {} port={}",
        concat(&node_id),
        concat(&port)
    );
    if !wait_for_service_ready(&host, &port, &health_path, timeout).await {
        return Ok(Err(error_reply(
            503,
            format!("auto-spawned (pinned) service did not become ready in {timeout}s"),
        )));
    }
    Ok(Ok(Target { host, port }))
}

/// `auto_spawn_local`: declaration-driven placement, then wait on the
/// declared health path for the declared startup timeout.
async fn auto_spawn_local(
    app: &Arc<App>,
    profile_name: &str,
    profile_h: HValue,
    profile: &Value,
) -> HResult<Spawned> {
    let lp = match pick_placement_local(app, profile)? {
        Ok(lp) => lp,
        Err((status, message)) => return Ok(Err(error_reply(status, message))),
    };
    let default_port = match opt(profile, "default_port")? {
        Some(port) => port.clone(),
        None => field(&lp.decl, "port")?.clone(),
    };
    let port = pick_port(app, &lp.agent_url, &default_port).await?;
    println!(
        "[autospawn] local {profile_name} ({}) on {} gpus={} port={}",
        concat(field(profile, "local_service")?),
        concat(&lp.node_id),
        gpu_csv(&lp.gpu_indices),
        concat(&port)
    );
    let payload = spawn_payload(
        profile_name,
        profile_h,
        Some(&lp.model_path),
        &port,
        &lp.gpu_indices,
        &Value::Null,
    );
    if let Err(reply) = post_spawn(app, &lp.agent_url, &payload).await {
        return Ok(Err(reply));
    }
    let host = extract_host(&lp.agent_url).to_owned();
    let timeout = match opt(&lp.decl, "startup_timeout_s")? {
        Some(t) => crate::hval::to_i64(t)?,
        None => AUTOSPAWN_READY_TIMEOUT_SECONDS,
    };
    let health_path = opt(&lp.decl, "health_path")?.map_or_else(|| "/health".to_owned(), concat);
    if !wait_for_service_ready(&host, &port, &health_path, timeout).await {
        return Ok(Err(error_reply(
            503,
            format!("auto-spawned local service did not become ready in {timeout}s"),
        )));
    }
    println!(
        "[autospawn] {profile_name} ready on {host}:{}",
        concat(&port)
    );
    Ok(Ok(Target { host, port }))
}

/// A scripted raw-socket workload for paused-clock deadline tests (C61),
/// shared by the proxy and bench tests.
#[cfg(test)]
pub(crate) mod fake_workload {
    use std::time::Duration;

    use serde_json::json;

    use crate::services::Target;

    /// What a scripted fake workload does after reading the request.
    pub(crate) enum Act {
        Wait(Duration),
        Send(&'static [u8]),
        /// Keep the connection open and say nothing more.
        Hang,
    }

    /// A raw loopback workload that answers one request with `script`,
    /// then closes the connection. Its waits run on the test's (paused)
    /// clock, so a 70 s gap costs no wall time.
    pub(crate) async fn scripted_workload(script: Vec<Act>) -> Target {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = socket.read(&mut buf).await.unwrap();
                assert!(n > 0, "the CP closed before sending its request");
                request.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&request);
                if let Some(end) = text.find("\r\n\r\n") {
                    let length = text[..end]
                        .lines()
                        .find_map(|l| l.strip_prefix("Content-Length: "))
                        .map_or(0, |v| v.parse::<usize>().unwrap());
                    if request.len() >= end + 4 + length {
                        break;
                    }
                }
            }
            for act in script {
                match act {
                    Act::Wait(gap) => tokio::time::sleep(gap).await,
                    // A write after the CP gave up may fail; that is the point.
                    Act::Send(bytes) => {
                        if socket.write_all(bytes).await.is_err() {
                            return;
                        }
                    }
                    Act::Hang => std::future::pending::<()>().await,
                }
            }
        });
        Target {
            host: "127.0.0.1".into(),
            port: json!(port),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// C73 (#42): the body token is cut out, everything else kept as sent.
    #[test]
    fn the_body_token_is_not_forwarded_c73() {
        let strip = |body: &str| {
            String::from_utf8(without_auth_token(body.as_bytes()).into_owned()).unwrap()
        };
        for (body, sent) in [
            (r#"{"_auth_token":"s"}"#, "{}"),
            (r#" { "_auth_token" : "s" } "#, " {  } "),
            (r#"{"_auth_token":"s","a":1}"#, r#"{"a":1}"#),
            (r#"{"a":1.50, "_auth_token":"s"}"#, r#"{"a":1.50}"#),
            (
                r#"{"a":[1,{"b":"}"}],"_auth_token":"s","c":"x\"y"}"#,
                r#"{"a":[1,{"b":"}"}],"c":"x\"y"}"#,
            ),
            (r#"{"_auth_token":"s","stream":true}"#, r#"{"stream":true}"#),
            (
                r#"{"_auth_token":"s","z":0,"_auth_token":null}"#,
                r#"{"z":0}"#,
            ),
            (
                r#"{"_auth_token":{"x":[1]},"prompt":"hi"}"#,
                r#"{"prompt":"hi"}"#,
            ),
        ] {
            assert_eq!(strip(body), sent, "{body}");
        }
        for body in [
            "",
            "{}",
            r#"{"prompt":"_auth_token","n":1e3 , "x":{"_auth_token":"s"}}"#,
            r#"[{"_auth_token":"s"}]"#,
            r#""_auth_token""#,
            r#"_auth_token=s"#,
            r#"{"_auth_token":"s""#,
            r#"{"_auth_token":"s"} x"#,
            r#"{"_auth_token":}"#,
        ] {
            assert!(
                matches!(
                    without_auth_token(body.as_bytes()),
                    std::borrow::Cow::Borrowed(_)
                ),
                "{body}"
            );
        }
        // Bytes that are not UTF-8 survive untouched around the cut.
        let raw = b"{\"p\":\"\xff\",\"_auth_token\":\"s\"}";
        assert_eq!(&*without_auth_token(raw), b"{\"p\":\"\xff\"}");
    }

    #[test]
    fn target_split_keeps_raw_query() {
        let s = |p: &str| split_target(p);
        assert_eq!(
            s("/v1/llama/chat/v1/x?a=1"),
            ("chat".into(), "/v1/x?a=1".into())
        );
        assert_eq!(s("/v1/llama/chat"), ("chat".into(), "/".into()));
        assert_eq!(s("/v1/llama/chat/"), ("chat".into(), "/".into()));
        assert_eq!(s("/v1/llama/chat?x=1"), ("chat?x=1".into(), "/".into()));
        assert_eq!(s("/v1/llama/"), (String::new(), "/".into()));
        assert_eq!(s("/v1/llama//x"), (String::new(), "/x".into()));
    }

    #[test]
    fn stream_flag_follows_release_parse() {
        assert!(wants_stream(br#"{"stream":true}"#));
        assert!(wants_stream(br#"{"stream":true,"stream":false}"#));
        assert!(!wants_stream(br#"{"stream":false,"stream":true}"#));
        assert!(!wants_stream(br#"{"stream":1}"#));
        assert!(!wants_stream(br#"{"stream":"true"}"#));
        assert!(!wants_stream(br#"[{"stream":true}]"#));
        assert!(!wants_stream(br#"{"stream":true} x"#));
        assert!(!wants_stream(b""));
        assert!(wants_stream(b"{\"stream\":true,\"a\":\"\xff\"}"));
    }

    #[test]
    fn bodies_end_at_the_first_nul() {
        assert_eq!(c_string(b"abc\0def"), b"abc");
        assert_eq!(c_string(b"\xff\xfe"), b"\xff\xfe");
        assert_eq!(c_string(b"\0"), b"");
    }

    #[test]
    fn upstream_heads_match_the_release() {
        assert_eq!(
            upstream_head("POST", "/x?a=1", "10.0.0.5", 7, false),
            "POST /x?a=1 HTTP/1.1\r\nPragma: no-cache\r\nCache-Control: no-cache\r\nHost: 10.0.0.5\r\n\
             Origin: http://10.0.0.5\r\nconnection: close\r\nContent-Type: application/json\r\n\
             Content-Length: 7\r\n"
        );
        let get = upstream_head("GET", "/", "h", 0, false);
        assert!(!get.contains("Content-Length"));
        let stream = upstream_head("POST", "/c", "h", 15, true);
        assert!(stream.contains(
            "connection: close\r\nUser-Agent: hemlock/1.0\r\nAccept: text/event-stream, application/json, */*\r\nContent-Type"
        ));
    }

    fn bare_app() -> Arc<App> {
        let config = crate::config::Config {
            host: "127.0.0.1".into(),
            port: 0,
            data_dir: None,
            stale_node_seconds: 90,
            measure_min_uptime_s: 45,
            auth: Default::default(),
            curl_search_path: None,
        };
        App::new(config, Connection::open_in_memory().unwrap())
    }

    /// Register a flight for `profile` whose start never ends on its own.
    fn hanging_flight(app: &Arc<App>, profile: &str) -> tokio::task::JoinHandle<()> {
        let (tx, rx) = watch::channel(None);
        app.cold_starts
            .lock()
            .flights
            .insert(profile.into(), Flight { id: 7, outcome: rx });
        let guard = FlightGuard {
            app: Arc::clone(app),
            profile: profile.into(),
            id: 7,
            outcome: tx,
        };
        tokio::spawn(async move {
            let _guard = guard;
            std::future::pending::<()>().await;
        })
    }

    fn join(app: &Arc<App>, profile: &'static str) -> tokio::task::JoinHandle<HResult<Spawned>> {
        let app = Arc::clone(app);
        tokio::spawn(async move { cold_start(&app, profile, 0).await })
    }

    #[tokio::test]
    async fn a_cancelled_start_removes_its_entry_and_a_leaving_waiter_cancels_nothing() {
        let app = bare_app();
        let leader = hanging_flight(&app, "p");
        let waiter = join(&app, "p");
        let leaver = join(&app, "p");
        tokio::time::sleep(Duration::from_millis(50)).await;
        // A waiter whose client goes away leaves the start alone.
        leaver.abort();
        let _ = leaver.await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(app.cold_starts.in_flight(), 1);
        assert!(!leader.is_finished() && !waiter.is_finished());
        // Cancelling the start drops its guard: the entry goes and the
        // waiter gets an internal error instead of hanging.
        leader.abort();
        let _ = leader.await;
        assert_eq!(app.cold_starts.in_flight(), 0);
        let result = waiter.await.unwrap();
        assert!(matches!(result, Err(Internal(_))), "{result:?}");
    }

    #[tokio::test]
    async fn waiters_share_the_outcome_and_a_success_answers_only_older_lookups() {
        let app = bare_app();
        let (tx, rx) = watch::channel(None);
        app.cold_starts
            .lock()
            .flights
            .insert("p".into(), Flight { id: 1, outcome: rx });
        let guard = FlightGuard {
            app: Arc::clone(&app),
            profile: "p".into(),
            id: 1,
            outcome: tx,
        };
        let waiters = [join(&app, "p"), join(&app, "p")];
        tokio::time::sleep(Duration::from_millis(50)).await;
        let target = Target {
            host: "h".into(),
            port: json!(5),
        };
        guard.finish(Outcome::Ready(target));
        for waiter in waiters {
            let Ok(Ok(got)) = waiter.await.unwrap() else {
                panic!("waiter did not get the target");
            };
            assert_eq!((got.host.as_str(), &got.port), ("h", &json!(5)));
        }
        assert_eq!(app.cold_starts.in_flight(), 0);
        // A lookup that began before the success finished takes it ...
        let Ok(Ok(got)) = cold_start(&app, "p", 0).await else {
            panic!("a lookup older than the success should take it");
        };
        assert_eq!(got.host, "h");
        // ... one that began after it starts anew (here: the bare database
        // has no tables, so the start fails, and that failure is not kept).
        let marker = app.cold_starts.completed();
        for _ in 0..2 {
            assert!(matches!(
                cold_start(&app, "p", marker).await,
                Err(Internal(_))
            ));
            assert_eq!(app.cold_starts.in_flight(), 0);
        }
    }

    // ── upstream deadlines (C61), on a paused clock ───────────────────

    use super::fake_workload::{Act, scripted_workload};

    /// Every frame of a streamed reply with its arrival time after `start`.
    async fn frames(reply: Reply, start: tokio::time::Instant) -> Vec<(Duration, String)> {
        let mut body = reply.stream.expect("a streamed reply");
        let mut out = Vec::new();
        while let Some(frame) =
            std::future::poll_fn(|cx| http_body::Body::poll_frame(Pin::new(&mut body), cx)).await
        {
            let data = frame.unwrap().into_data().unwrap();
            out.push((start.elapsed(), String::from_utf8(data.to_vec()).unwrap()));
        }
        out
    }

    fn secs(d: Duration) -> u64 {
        d.as_secs()
    }

    const OK_BODY: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                             Content-Length: 15\r\n\r\n{\"content\":\"x\"}";
    const SSE_HEAD: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";

    #[tokio::test(start_paused = true)]
    async fn buffered_headers_after_25_s_are_waited_for() {
        // v0.9.7 answers 502 at 20 s here; llama-server sends nothing on a
        // non-streaming completion until it has finished (C61).
        let target =
            scripted_workload(vec![Act::Wait(Duration::from_secs(25)), Act::Send(OK_BODY)]).await;
        let start = tokio::time::Instant::now();
        let reply = forward(&target, "/completion", "POST", br#"{"prompt":"p"}"#).await;
        assert_eq!(reply.status, 200);
        assert_eq!(reply.raw.as_deref(), Some(&br#"{"content":"x"}"#[..]));
        assert_eq!(secs(start.elapsed()), 25);
        // Just inside the budget still succeeds.
        let target = scripted_workload(vec![
            Act::Wait(Duration::from_secs(599)),
            Act::Send(OK_BODY),
        ])
        .await;
        let reply = forward(&target, "/completion", "POST", b"{}").await;
        assert_eq!(reply.status, 200);
    }

    #[tokio::test(start_paused = true)]
    async fn headers_that_never_come_end_in_the_502_at_600_s() {
        for (body, failure) in [
            (&b"{}"[..], BUFFERED_FAILURE),
            (&br#"{"stream":true}"#[..], STREAM_FAILURE),
        ] {
            let target = scripted_workload(vec![Act::Hang]).await;
            let start = tokio::time::Instant::now();
            let reply = forward(&target, "/c", "POST", body).await;
            assert_eq!(secs(start.elapsed()), 600, "{failure}");
            assert_eq!(reply.status, 502);
            assert!(reply.stream.is_none());
            let url = format!("http://127.0.0.1:{}/c", concat(&target.port));
            let expected =
                json!({"error": format!("llama-server unreachable at {url}: {failure}")});
            assert_eq!(
                serde_json::from_str::<Value>(&reply.body).unwrap(),
                expected
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_buffered_request_is_bounded_by_600_s_as_a_whole() {
        // Headers after 300 s, then the body stalls: the whole exchange,
        // not each phase, gets the 600 s.
        let target = scripted_workload(vec![
            Act::Wait(Duration::from_secs(300)),
            Act::Send(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabc"),
            Act::Hang,
        ])
        .await;
        let start = tokio::time::Instant::now();
        let reply = forward(&target, "/c", "POST", b"{}").await;
        assert_eq!(secs(start.elapsed()), 600);
        assert_eq!(reply.status, 502);
        assert!(reply.body.ends_with(&format!("{BUFFERED_FAILURE}\"}}")));
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_connection_is_still_an_immediate_502() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let target = Target {
            host: "127.0.0.1".into(),
            port: json!(port),
        };
        for body in [&b"{}"[..], &br#"{"stream":true}"#[..]] {
            let start = tokio::time::Instant::now();
            let reply = forward(&target, "/c", "POST", body).await;
            assert_eq!(reply.status, 502);
            assert_eq!(start.elapsed(), Duration::ZERO);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_stream_keeps_going_across_gaps_over_60_s() {
        // v0.9.7 waits 20 s for the headers and ends the stream 60 s after
        // the last chunk; long prompt processing exceeds both (C61).
        let target = scripted_workload(vec![
            Act::Wait(Duration::from_secs(25)),
            Act::Send(SSE_HEAD),
            Act::Send(b"data: 0\n\n"),
            Act::Wait(Duration::from_secs(70)),
            Act::Send(b"data: 1\n\n"),
            Act::Wait(Duration::from_secs(599)),
            Act::Send(b"data: 2\n\n"),
        ])
        .await;
        let start = tokio::time::Instant::now();
        let reply = forward(&target, "/completion", "POST", br#"{"stream":true}"#).await;
        assert_eq!(reply.status, 200);
        assert_eq!(secs(start.elapsed()), 25);
        let got = frames(reply, start).await;
        let timed: Vec<(u64, &str)> = got.iter().map(|(t, d)| (secs(*t), d.as_str())).collect();
        assert_eq!(
            timed,
            [
                (25, "data: 0\n\n"),
                (95, "data: 1\n\n"),
                (694, "data: 2\n\n")
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_stream_ends_after_600_s_without_a_chunk() {
        let target = scripted_workload(vec![
            Act::Send(SSE_HEAD),
            Act::Send(b"data: 0\n\n"),
            Act::Wait(Duration::from_secs(700)),
            Act::Send(b"data: late\n\n"),
        ])
        .await;
        let start = tokio::time::Instant::now();
        let reply = forward(&target, "/completion", "POST", br#"{"stream":true}"#).await;
        assert_eq!(reply.status, 200);
        let got = frames(reply, start).await;
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].1, "data: 0\n\n");
        // The body ended (frames() returned) at the idle deadline.
        assert_eq!(secs(start.elapsed()), 600);
    }

    #[tokio::test]
    async fn readiness_gives_up_after_the_iteration_budget() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = json!(listener.local_addr().unwrap().port());
        let probes = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&probes);
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                counter.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf).await;
                let _ = socket
                    .write_all(b"HTTP/1.1 503 X\r\nContent-Length: 7\r\n\r\nloading")
                    .await;
            }
        });
        let started = std::time::Instant::now();
        assert!(!wait_for_service_ready("127.0.0.1", &port, "/health", 2).await);
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_secs(2) && elapsed < Duration::from_secs(4));
        assert_eq!(probes.load(Ordering::SeqCst), 2);
        assert!(!wait_for_service_ready("127.0.0.1", &port, "/health", 0).await);
        assert_eq!(probes.load(Ordering::SeqCst), 2);
        server.abort();
    }

    /// C70 (#45, #68): an upstream that accepts and never answers holds
    /// each probe for its whole client timeout; the wait still ends at its
    /// wall-clock budget, not at budget x (probe timeout + pause).
    #[tokio::test]
    async fn readiness_is_wall_clock_bounded_against_a_hanging_upstream_c70() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = json!(listener.local_addr().unwrap().port());
        let server = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });
        for budget in [2_i64, 7] {
            let started = std::time::Instant::now();
            assert!(!wait_for_service_ready("127.0.0.1", &port, "/health", budget).await);
            let elapsed = started.elapsed();
            let budget = Duration::from_secs(budget.unsigned_abs());
            assert!(elapsed >= budget, "{elapsed:?}");
            // Within budget + one probe timeout + 1 s; in fact at the budget.
            assert!(
                elapsed < budget + client::PROBE.total + Duration::from_secs(1),
                "{elapsed:?}"
            );
            assert!(elapsed < budget + Duration::from_millis(500), "{elapsed:?}");
        }
        server.abort();
    }

    #[tokio::test]
    async fn readiness_succeeds_once_health_answers_200() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = json!(listener.local_addr().unwrap().port());
        let probes = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&probes);
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                // The first probe is "loading", the second is ready.
                let reply: &[u8] = if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                    b"HTTP/1.1 503 X\r\nContent-Length: 7\r\n\r\nloading"
                } else {
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok"
                };
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf).await;
                let _ = socket.write_all(reply).await;
            }
        });
        let started = std::time::Instant::now();
        assert!(wait_for_service_ready("127.0.0.1", &port, "/health", 5).await);
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(probes.load(Ordering::SeqCst), 2);
        server.abort();
    }
}
