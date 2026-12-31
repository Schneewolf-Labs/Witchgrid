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
//! Fixed release defects C77 (rust-agent/DEVIATIONS.md), where v0.9.7
//! sends a fixed libwebsockets head upstream and relabels the answer:
//! - #43: the client's end-to-end request headers are forwarded
//!   ([`proxy_request_head`]); hop-by-hop fields, `Host` (set to the
//!   workload's), `Expect`, `Authorization` (the CP's credential field)
//!   and anything else carrying the CP's shared secret are not. No `Origin` or `User-Agent` of the CP's own is added.
//! - #37: the upstream's status and end-to-end response headers
//!   (`Content-Type` included) are relayed ([`relayed_headers`]); framing
//!   is the CP's own.
//! - #38: an upstream body cut short is a 502 when buffered; a stream
//!   whose headers were already sent is aborted without its terminating
//!   chunk ([`StreamCut`]), so the client sees an incomplete response.
//! - #39: request and response bodies are bytes, NULs included.
//! - #40: `/v1/llama/{p}?q` names profile `p` and forwards `/?q`; a name
//!   that is neither a profile nor an alias and that no agent lists is a
//!   404 naming it ([`unknown_profile`]); every other cold-start refusal
//!   stays the release's 503.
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
//! as before: [`UPSTREAM_CONNECT`]), and the CP's own error bodies are
//! unchanged.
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
use crate::http::{Reply, Req, UpstreamBody};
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
    Target, find_service_or_listing, health_path_for, health_path_for_profile, resolve_profile_name,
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
/// profile is everything up to the first `/` or `?`; the suffix keeps its
/// leading `/` and query, and a query straight after the profile is sent
/// on as `/?query` (C77, #40: v0.9.7 makes `p?q=1` the profile name).
pub fn split_target(path: &str) -> (String, String) {
    let after = path.get(LLAMA_PREFIX.len()..).unwrap_or("");
    match after.find(['/', '?']) {
        None => (after.to_owned(), "/".to_owned()),
        Some(end) if after.as_bytes()[end] == b'?' => {
            (after[..end].to_owned(), format!("/{}", &after[end..]))
        }
        Some(slash) => (after[..slash].to_owned(), after[slash..].to_owned()),
    }
}

/// Hemlock strings are NUL-terminated: in the release every request body
/// ends at the first NUL byte. Every route but this proxy still sees
/// bodies that way (`http::entry`); the bench reads its answers this way.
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
/// The bench's own completion requests still use it; the proxy forwards
/// the client's headers instead ([`proxy_request_head`], C77).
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
            "User-Agent: witchgrid-cp/1.0\r\nAccept: text/event-stream, application/json, */*\r\n",
        );
    }
    head.push_str("Content-Type: application/json\r\n");
    if body_len > 0 {
        head.push_str(&format!("Content-Length: {body_len}\r\n"));
    }
    head
}

/// The 404 for a name that is no stored profile or alias and that no agent
/// lists (fixed release defect C77, #40): v0.9.7 answers it with the 503
/// "no agent advertises profile" of a profile it cannot start, so a typo
/// looks like a fleet outage. A name an agent lists keeps the 503.
fn unknown_profile(profile_name: &str) -> Reply {
    Reply::value(
        404,
        &json!({"error": format!("unknown profile: {profile_name}"), "profile": profile_name}),
    )
}

fn error_reply(status: u16, message: String) -> Reply {
    Reply::value(status, &json!({"error": message}))
}

/// Hop-by-hop fields (RFC 9110 7.6.1 and the obsolete `Keep-Alive` and
/// `Proxy-Connection`), lower case. Fields named `proxy-*` and fields
/// listed in `Connection` are hop-by-hop too ([`is_hop_by_hop`]).
const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-connection",
    "transfer-encoding",
    "te",
    "trailer",
    "upgrade",
];

/// The lower-case field names a message's `Connection` values list.
fn connection_listed<'a>(values: impl Iterator<Item = &'a [u8]>) -> Vec<String> {
    values
        .flat_map(|v| {
            String::from_utf8_lossy(v)
                .split(',')
                .map(|t| t.trim().to_ascii_lowercase())
                .collect::<Vec<_>>()
        })
        .filter(|t| !t.is_empty())
        .collect()
}

fn is_hop_by_hop(name: &str, listed: &[String]) -> bool {
    let name = name.to_ascii_lowercase();
    HOP_BY_HOP.contains(&name.as_str()) || name.starts_with("proxy-") || listed.contains(&name)
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

/// `value` of request field `name` without the CP's own credential, or
/// `None` when nothing of it is to be forwarded (C77, #43). The CP admits
/// `Authorization: Bearer <secret>` or a body `_auth_token` (cut by
/// [`without_auth_token`]), so:
/// - `Authorization` is the CP's field and is never forwarded, whatever it
///   holds: it may be a CP token the CP does not check (auth off, a
///   rotated secret), which must not end up in workload logs either. As in
///   v0.9.7, nothing upstream depends on it; a workload API key can still
///   go as `X-Api-Key` (which llama-server also reads).
/// - A `Cookie` loses its `_auth_token` pairs and any pair carrying the
///   secret; the rest goes on.
/// - Any other field carrying the secret, under any spelling, stays here.
fn without_secret<'a>(
    name: &str,
    value: &'a [u8],
    secret: &str,
) -> Option<std::borrow::Cow<'a, [u8]>> {
    use std::borrow::Cow;
    let secret = secret.as_bytes();
    if name.eq_ignore_ascii_case("authorization") {
        return None;
    }
    if name.eq_ignore_ascii_case("cookie") {
        let token_name = crate::auth::BODY_TOKEN_KEY.as_bytes();
        let pairs: Vec<&[u8]> = value
            .split(|&b| b == b';')
            .map(<[u8]>::trim_ascii)
            .filter(|pair| !pair.is_empty())
            .collect();
        let kept: Vec<&[u8]> = pairs
            .iter()
            .copied()
            .filter(|pair| {
                let key = pair.split(|&b| b == b'=').next().unwrap_or_default();
                key.trim_ascii() != token_name && !contains(pair, secret)
            })
            .collect();
        return match (kept.len() == pairs.len(), kept.is_empty()) {
            (true, _) => Some(Cow::Borrowed(value)),
            (false, true) => None,
            (false, false) => Some(Cow::Owned(kept.join(&b"; "[..]))),
        };
    }
    (!contains(value, secret)).then_some(Cow::Borrowed(value))
}

/// `host:port` for URLs and `Host` headers (IPv6 literals bracketed).
fn host_port(host: &str, port: &Value) -> String {
    let port = concat(port);
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// `host:port` for a `Host` field (IPv6 literals bracketed).
fn authority(target: &Target) -> String {
    host_port(&target.host, &target.port)
}

/// The request head sent to the workload (fixed release defect C77, #43;
/// v0.9.7 sends [`upstream_head`] whatever the client sent): the request
/// line, `Host` naming the workload, the client's header fields in their
/// order except hop-by-hop ones, `Host`, `Content-Length`, `Expect` and
/// the CP's credentials ([`without_secret`]), then
/// `Content-Type: application/json` when the client sent a body without a
/// type (the release's label, which llama-server endpoints expect),
/// `Connection: close` and the body's `Content-Length` (when there is a
/// body, or the client framed an empty one).
pub(crate) fn proxy_request_head(
    method: &str,
    suffix: &str,
    target: &Target,
    client: &axum::http::HeaderMap,
    body_len: usize,
    secret: &str,
) -> Vec<u8> {
    let mut head = format!(
        "{method} {suffix} HTTP/1.1\r\nHost: {}\r\n",
        authority(target)
    )
    .into_bytes();
    let listed = connection_listed(client.get_all("connection").iter().map(|v| v.as_bytes()));
    let (mut typed, mut framed) = (false, false);
    for (name, value) in client {
        let name = name.as_str();
        if matches!(name, "content-length" | "transfer-encoding") {
            framed = true;
        }
        if matches!(name, "host" | "content-length" | "expect") || is_hop_by_hop(name, &listed) {
            continue;
        }
        let Some(value) = without_secret(name, value.as_bytes(), secret) else {
            continue;
        };
        typed |= name == "content-type";
        head.extend_from_slice(name.as_bytes());
        head.extend_from_slice(b": ");
        head.extend_from_slice(&value);
        head.extend_from_slice(b"\r\n");
    }
    if !typed && body_len > 0 {
        head.extend_from_slice(b"Content-Type: application/json\r\n");
    }
    head.extend_from_slice(b"Connection: close\r\n");
    if body_len > 0 || framed {
        head.extend_from_slice(format!("Content-Length: {body_len}\r\n").as_bytes());
    }
    head
}

/// The upstream response fields relayed to the client (fixed release
/// defect C77, #37; v0.9.7 relabels every answer `application/json`, or
/// `text/event-stream` for a `stream: true` request): all of them in their
/// order except hop-by-hop ones and `Content-Length` (the CP frames the
/// body itself), and `Access-Control-*`: the CP serves no CORS, and an
/// upstream's (llama-server allows any origin) would let any web page a
/// LAN user opens read the inference plane through the CP.
pub fn relayed_headers(upstream: &[(String, String)]) -> Vec<(String, String)> {
    let listed = connection_listed(
        upstream
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case("connection"))
            .map(|(_, v)| v.as_bytes()),
    );
    upstream
        .iter()
        .filter(|(name, _)| {
            let lower = name.to_ascii_lowercase();
            lower != "content-length"
                && !lower.starts_with("access-control-")
                && !is_hop_by_hop(&lower, &listed)
        })
        .cloned()
        .collect()
}

pub async fn handle(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let (alias, suffix) = split_target(&req.path);
    if alias.is_empty() {
        return Ok(Reply::json(400, PROFILE_REQUIRED));
    }
    handle_for_profile(app, req, &alias, &suffix).await
}

/// Standard OpenAI-compatible `GET /v1/models` listing all configured profiles
/// and profile aliases so standard OpenAI SDKs can discover routable model IDs.
pub fn openai_models(app: &Arc<App>) -> HResult<Reply> {
    let db = app.db();
    let mut ids: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    if let HValue::Obj(profiles) = all_profiles_map(&db)? {
        for (name, _) in profiles {
            ids.insert(name);
        }
    }
    if let Ok(mut stmt) = db.prepare("select alias_name from profile_aliases")
        && let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0))
    {
        for alias in rows.flatten() {
            ids.insert(alias);
        }
    }
    let data: Vec<Value> = ids
        .into_iter()
        .map(|id| {
            json!({
                "id": id,
                "object": "model",
                "created": 0,
                "owned_by": "witchgrid",
            })
        })
        .collect();
    Ok(Reply::value(
        200,
        &json!({ "object": "list", "data": data }),
    ))
}

/// Standard OpenAI-compatible root endpoints (`/v1/chat/completions`,
/// `/v1/completions`, `/v1/embeddings`): reads `model` from the JSON request
/// body and delegates to [`handle_for_profile`] so alias resolution, auto-spawn,
/// idle tracking, header forwarding, and SSE streaming work identically to
/// `/v1/llama/{profile}/*`.
pub async fn handle_openai(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(&req.raw) else {
        return Ok(Reply::json(
            400,
            r#"{"error":"JSON object body with 'model' field required"}"#,
        ));
    };
    let Some(model) = map
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(Reply::json(
            400,
            r#"{"error":"'model' string field required in JSON body"}"#,
        ));
    };
    handle_for_profile(app, req, model, &req.path).await
}

pub async fn handle_for_profile(
    app: &Arc<App>,
    req: &Req,
    alias: &str,
    suffix: &str,
) -> HResult<Reply> {
    let profile_name = resolve_profile_name(&app.db(), alias)?;
    let body = without_auth_token(&req.raw);
    let client = Client {
        headers: &req.headers,
        secret: &app.config.auth.shared_secret,
    };

    if let Some(cached) = app
        .target_cache
        .get(&profile_name, app.tuning.target_cache_ttl)
    {
        let guard = app.idle.begin_request(app, &profile_name);
        match forward_guarded_checked(&cached, suffix, &req.method, &body, &client, Some(guard))
            .await
        {
            ForwardResult::Reply(reply) => return Ok(reply),
            ForwardResult::ConnectFailed(_) => {
                // Cached target became unreachable before sending bytes; drop and re-resolve once.
                app.target_cache.invalidate(&profile_name);
            }
        }
    }

    let looked_at = app.cold_starts.completed();
    let target = match find_service_or_listing(app, &profile_name).await? {
        (Some(target), _) => {
            app.target_cache.put(&profile_name, target.clone());
            target
        }
        (None, false) if fetch_profile_by_name(&app.db(), &json!(profile_name))?.is_none() => {
            return Ok(unknown_profile(&profile_name));
        }
        (None, _) => match cold_start(app, &profile_name, looked_at).await? {
            Ok(target) => target,
            Err(reply) => return Ok(reply),
        },
    };
    let guard = app.idle.begin_request(app, &profile_name);
    Ok(
        forward_guarded_checked(&target, suffix, &req.method, &body, &client, Some(guard))
            .await
            .into_reply(),
    )
}

/// What [`forward`] sends on from the client besides the body.
pub(crate) struct Client<'a> {
    pub headers: &'a axum::http::HeaderMap,
    /// The CP's shared secret ("" when none): never forwarded.
    pub secret: &'a str,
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

enum ForwardResult {
    Reply(Reply),
    ConnectFailed(Reply),
}

impl ForwardResult {
    fn into_reply(self) -> Reply {
        match self {
            ForwardResult::Reply(r) | ForwardResult::ConnectFailed(r) => r,
        }
    }
}

/// Send the request to the running workload at `target` and relay its
/// answer: streamed when the body asks for `stream: true`, else buffered.
/// Either way the upstream's status and end-to-end headers are relayed
/// (C77, #37).
#[cfg(test)]
pub(crate) async fn forward(
    target: &Target,
    suffix: &str,
    method: &str,
    body: &[u8],
    client: &Client<'_>,
) -> Reply {
    forward_guarded_checked(target, suffix, method, body, client, None)
        .await
        .into_reply()
}

async fn forward_guarded_checked(
    target: &Target,
    suffix: &str,
    method: &str,
    body: &[u8],
    client: &Client<'_>,
    guard: Option<crate::idle::ActivityGuard>,
) -> ForwardResult {
    let url = format!("http://{}{}", authority(target), suffix);
    let head = proxy_request_head(
        method,
        suffix,
        target,
        client.headers,
        body.len(),
        client.secret,
    );
    if wants_stream(body) {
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
            Ok(mut upstream) => {
                let mut headers = relayed_headers(&std::mem::take(&mut upstream.headers));
                // The release marks every relayed stream uncacheable; kept
                // as a default the upstream's own Cache-Control overrides.
                if !headers
                    .iter()
                    .any(|(n, _)| n.eq_ignore_ascii_case("cache-control"))
                {
                    headers.push(("Cache-Control".into(), "no-cache".into()));
                }
                ForwardResult::Reply(Reply::upstream(
                    upstream.status,
                    headers,
                    UpstreamBody::Stream(SseBody::pump_guarded(upstream, guard)),
                ))
            }
            Err(err) if err.connect_failed => {
                ForwardResult::ConnectFailed(unreachable_reply(&url, STREAM_FAILURE))
            }
            Err(_) => ForwardResult::Reply(unreachable_reply(&url, STREAM_FAILURE)),
        };
    }
    let deadline = tokio::time::Instant::now() + BUFFERED_TOTAL;
    let opened = match client::open_upstream(
        &url,
        &head,
        body,
        method,
        UPSTREAM_CONNECT,
        UPSTREAM_HEADERS,
    )
    .await
    {
        Ok(upstream) => upstream,
        Err(err) => {
            drop(guard);
            let reply = unreachable_reply(&url, BUFFERED_FAILURE);
            return if err.connect_failed {
                ForwardResult::ConnectFailed(reply)
            } else {
                ForwardResult::Reply(reply)
            };
        }
    };
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    let buffered = tokio::time::timeout(remaining, read_fetched(opened)).await;
    drop(guard);
    ForwardResult::Reply(match buffered {
        Ok(Some(answer)) if answer.complete => Reply::upstream(
            answer.status,
            relayed_headers(&answer.headers),
            UpstreamBody::Bytes(answer.body),
        ),
        // C77 (#38): v0.9.7 relays a cut body as if it were the answer.
        Ok(Some(_)) => error_reply(
            502,
            format!("llama-server at {url} sent an incomplete response: {TRUNCATED}"),
        ),
        _ => unreachable_reply(&url, BUFFERED_FAILURE),
    })
}

/// Why a relayed upstream body is incomplete.
const TRUNCATED: &str = "the connection closed before the body was complete";

fn unreachable_reply(url: &str, failure: &str) -> Reply {
    error_reply(502, format!("llama-server unreachable at {url}: {failure}"))
}

/// A whole buffered upstream answer.
pub(crate) struct Fetched {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// False when the upstream closed or broke framing before the end.
    pub complete: bool,
}

async fn read_fetched(mut upstream: Upstream) -> Option<Fetched> {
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
            Err(end @ (BodyEnd::Complete | BodyEnd::Truncated)) => {
                return Some(Fetched {
                    status: upstream.status,
                    headers: std::mem::take(&mut upstream.headers),
                    body: out,
                    complete: end == BodyEnd::Complete,
                });
            }
            Err(BodyEnd::Idle) => return None,
        }
    }
}

/// The whole upstream answer, or `None` for the release's 502 (no
/// response headers within `headers`, a stalled body, or a body over
/// [`MAX_BUFFERED_BYTES`]). The caller bounds the whole exchange.
async fn fetch(
    url: &str,
    head: &[u8],
    body: &[u8],
    method: &str,
    headers: Duration,
) -> Option<Fetched> {
    let upstream = client::open_upstream(url, head, body, method, UPSTREAM_CONNECT, headers)
        .await
        .ok()?;
    read_fetched(upstream).await
}

/// The bench's exchange: the status and body, or `None` for the release's
/// 502. A body cut short by the upstream is returned as received, as the
/// release does (the bench then fails to parse it).
pub(crate) async fn buffered_exchange(
    url: &str,
    head: &str,
    body: &[u8],
    method: &str,
    headers: Duration,
) -> Option<(u16, Vec<u8>)> {
    let fetched = fetch(url, head.as_bytes(), body, method, headers).await?;
    Some((fetched.status, fetched.body))
}

// ── streaming body ────────────────────────────────────────────────────

/// A response body fed chunk by chunk from an upstream. The upstream is
/// read by a task that stops, and closes the upstream connection, when
/// the client goes away; the one-slot channel gives backpressure.
pub struct SseBody {
    feed: Feed,
}

enum Feed {
    /// Ends cleanly when the sender is dropped (`/events`).
    Plain(mpsc::Receiver<Bytes>),
    /// An upstream relay: an `Err` aborts the response (C77, #38).
    Relay(mpsc::Receiver<Result<Bytes, StreamCut>>),
}

/// A relayed stream that did not end the way its framing says: the client
/// connection is aborted, without the terminating chunk, so the client
/// sees an incomplete response rather than a complete short one (fixed
/// release defect C77, #38; v0.9.7 ends it cleanly).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamCut(&'static str);

impl std::fmt::Display for StreamCut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for StreamCut {}

impl std::fmt::Debug for SseBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SseBody")
    }
}

impl SseBody {
    /// A body fed by another task; it ends when `tx` is dropped.
    pub fn from_channel(rx: mpsc::Receiver<Bytes>) -> Self {
        SseBody {
            feed: Feed::Plain(rx),
        }
    }

    /// Relay `upstream`'s body. It ends cleanly only when the upstream's
    /// framing says the body is complete; a connection cut short, broken
    /// framing, or [`STREAM_IDLE`] without a byte end it with a
    /// [`StreamCut`].
    pub fn pump(upstream: Upstream) -> Self {
        Self::pump_guarded(upstream, None)
    }

    pub fn pump_guarded(mut upstream: Upstream, guard: Option<crate::idle::ActivityGuard>) -> Self {
        let (tx, rx) = mpsc::channel::<Result<Bytes, StreamCut>>(1);
        tokio::spawn(async move {
            let _guard = guard;
            loop {
                tokio::select! {
                    _ = tx.closed() => break,
                    next = upstream.next_chunk(STREAM_IDLE) => match next {
                        Ok(piece) => {
                            if tx.send(Ok(Bytes::from(piece))).await.is_err() {
                                break;
                            }
                        }
                        Err(BodyEnd::Complete) => break,
                        Err(BodyEnd::Truncated) => {
                            let _ = tx.send(Err(StreamCut(TRUNCATED))).await;
                            break;
                        }
                        Err(BodyEnd::Idle) => {
                            let _ = tx.send(Err(StreamCut("no data from the upstream for 600 s"))).await;
                            break;
                        }
                    },
                }
            }
            // Dropping `upstream` closes the connection to the workload, and
            // dropping `_guard` records stream completion for idle tracking.
        });
        SseBody {
            feed: Feed::Relay(rx),
        }
    }
}

impl http_body::Body for SseBody {
    type Data = Bytes;
    type Error = StreamCut;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, StreamCut>>> {
        match &mut self.feed {
            Feed::Plain(rx) => rx
                .poll_recv(cx)
                .map(|piece| piece.map(|data| Ok(Frame::data(data)))),
            Feed::Relay(rx) => rx
                .poll_recv(cx)
                .map(|piece| piece.map(|item| item.map(Frame::data))),
        }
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
    let url = format!("http://{}{health_path}", host_port(host, port));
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

    /// True while a cold start for `profile` is currently in flight.
    pub fn is_in_flight(&self, profile: &str) -> bool {
        self.lock().flights.contains_key(profile)
    }

    /// Drop any cached `ready` target for `profile` (called after the idle
    /// reaper stops the service so a concurrent request will cold-start again).
    pub fn invalidate(&self, profile: &str) {
        self.lock().ready.remove(profile);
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
                self.app.idle.touch(&self.profile);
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
        // An agent lists the name (not alive), or the profile went away
        // since `handle` looked: the release's 503.
        return Ok(Err(error_reply(
            503,
            format!("no agent advertises profile: {profile_name}"),
        )));
    };
    // C82 (#25): an unknown stored default_device is refused, not run as
    // "gpu"; a 503 like the other auto-spawn refusals (the client's request
    // is fine, the profile is not).
    if let Some(reason) = placement::stored_device_error(None, &profile_h.to_serde(), profile_name)?
    {
        return Ok(Err(error_reply(
            503,
            format!("auto-spawn declined: {reason}"),
        )));
    }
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
        pick = find_shared_join(app, &name, &profile, None, None).await?;
        if let Some(p) = &pick {
            resolved_model = Some(p.model_path.clone());
        }
    }
    if pick.is_none()
        && let Some(alias) = opt(&profile, "model_alias")?
    {
        pick = pick_placement_via_alias(app, alias, &profile, None)?;
        if let Some(p) = &pick {
            resolved_model = Some(p.model_path.clone());
        }
        if pick.is_none() && opt(&profile, "default_model")?.is_none() {
            match placement::diagnose_alias_miss(app, alias, &profile, None)? {
                placement::AliasPlacementMiss::NotInCatalog => {}
                placement::AliasPlacementMiss::Unsized { reason } => {
                    return Ok(Err(error_reply(
                        503,
                        format!("auto-spawn declined: {reason}"),
                    )));
                }
                placement::AliasPlacementMiss::NoLiveNode { unavailable } => {
                    return Ok(Err(placement::alias_unavailable_reply(
                        profile_name,
                        alias,
                        &unavailable,
                        None,
                        true,
                    )));
                }
                miss @ placement::AliasPlacementMiss::InsufficientVram { .. } => {
                    return Ok(Err(placement::alias_insufficient_vram_reply(
                        profile_name,
                        alias,
                        &miss,
                        None,
                        true,
                    )));
                }
                miss @ placement::AliasPlacementMiss::InsufficientRam { .. } => {
                    return Ok(Err(placement::alias_insufficient_ram_reply(
                        profile_name,
                        alias,
                        &miss,
                        None,
                        true,
                    )));
                }
            }
        }
    }
    if pick.is_none() {
        let Some(default_model) = opt(&profile, "default_model")?.cloned() else {
            return Ok(Err(no_model_reply(app, profile_name, &profile)?));
        };
        resolved_model = Some(default_model.clone());
        match pick_placement(app, &default_model, &profile, None)? {
            Err((status, message)) => return Ok(Err(error_reply(status, message))),
            Ok(found) => pick = found,
        }
    }
    let Some(pick) = pick else {
        return Ok(Err(placement::path_no_capacity_reply(
            app,
            profile_name,
            resolved_model.as_ref(),
            &profile,
            None,
            true,
        )?));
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
    let detail = match alias {
        Some(a) => format!(
            "alias '{}' not in any node's catalog and no default_model",
            concat(a)
        ),
        None => "profile has no model_alias and no default_model".to_owned(),
    };
    let mut body = serde_json::Map::new();
    body.insert(
        "error".into(),
        Value::String(format!(
            "no running service for profile {profile_name} and no model resolvable ({detail})"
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
        Ok(response) if !rpc::is_2xx(&response) => Err(crate::proxies::relay(response)),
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
        headers: Default::default(),
    };
    let mut sent_port = None;
    let reply = placement::spawn_reporting_port(app, &request, &mut sent_port).await?;
    if !(200..300).contains(&reply.status) {
        return Ok(Err(reply));
    }
    let svc = hjson::parse_str(&reply.body).map_err(Internal)?.to_serde();
    let node_id = field(&svc, "node_id")?.clone();
    // C78 (#44): v0.9.7 reads `svc.port` and throws (500) when the reply
    // has none, after the agent has started the service.
    let Some(port) = pinned_spawn_port(&svc, sent_port, profile) else {
        return Ok(Err(error_reply(
            502,
            format!(
                "auto-spawn: the agent on node {} accepted the spawn of {profile_name} but its \
                 reply names no port, and neither the request nor the profile sets one; the \
                 service may be running: check GET /services",
                concat(&node_id)
            ),
        )));
    };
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

/// The port a pinned auto-spawn waits on (C78, #44): the agent reply's
/// `port`; else the port the agent binds by its own rule (v0.9.7 and Rust
/// agents alike): the one the CP sent, else the inlined profile's
/// `default_port` (an unpinned auto-spawn always waits on the port it
/// sent); else none.
fn pinned_spawn_port(svc: &Value, sent_port: Option<Value>, profile: &Value) -> Option<Value> {
    let usable = |p: &&Value| !p.is_null();
    svc.get("port")
        .filter(usable)
        .cloned()
        .or(sent_port)
        .or_else(|| profile.get("default_port").filter(usable).cloned())
}

/// `auto_spawn_local`: declaration-driven placement, then wait on the
/// declared health path for the declared startup timeout.
async fn auto_spawn_local(
    app: &Arc<App>,
    profile_name: &str,
    profile_h: HValue,
    profile: &Value,
) -> HResult<Spawned> {
    let lp = match pick_placement_local(app, profile, None)? {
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

    /// A raw HTTP workload that answers one request with `script`, then
    /// closes the connection. Its waits run on the test's (paused) clock,
    /// so a 70 s gap costs no wall time. It is reached over the in-process
    /// transport (`client::memory`), not loopback TCP: under a paused
    /// clock, kernel socket readiness races tokio's auto-advance (macOS,
    /// CI run 51398324141), an in-memory pipe cannot.
    pub(crate) async fn scripted_workload(script: Vec<Act>) -> Target {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut listener = crate::client::memory::Listener::bind();
        let port = listener.port;
        tokio::spawn(async move {
            let mut socket = listener.accept().await;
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
            host: crate::client::memory::HOST.into(),
            port: json!(port),
        }
    }

    /// A target nothing listens on (in memory): refused at once.
    pub(crate) fn refusing_workload() -> Target {
        Target {
            host: crate::client::memory::HOST.into(),
            port: json!(crate::client::memory::free_port()),
        }
    }

    /// A loopback TCP port nothing listens on, for real-clock checks.
    pub(crate) fn refusing_loopback() -> Target {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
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
        assert_eq!(s("/v1/llama/"), (String::new(), "/".into()));
        assert_eq!(s("/v1/llama//x"), (String::new(), "/x".into()));
    }

    /// C77 (#40): a query straight after the profile is not part of its
    /// name; it goes upstream on `/`. v0.9.7 names the profile "chat?x=1".
    #[test]
    fn a_query_after_the_profile_is_forwarded_c77() {
        let s = |p: &str| split_target(p);
        assert_eq!(s("/v1/llama/chat?x=1"), ("chat".into(), "/?x=1".into()));
        assert_eq!(s("/v1/llama/chat?a=/b"), ("chat".into(), "/?a=/b".into()));
        assert_eq!(s("/v1/llama/chat?"), ("chat".into(), "/?".into()));
        assert_eq!(s("/v1/llama/?x=1"), (String::new(), "/?x=1".into()));
        assert_eq!(s("/v1/llama/c/d?e=f"), ("c".into(), "/d?e=f".into()));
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

    fn header_map(pairs: &[(&str, &[u8])]) -> axum::http::HeaderMap {
        let mut map = axum::http::HeaderMap::new();
        for (name, value) in pairs {
            map.append(
                axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                axum::http::HeaderValue::from_bytes(value).unwrap(),
            );
        }
        map
    }

    fn target(host: &str, port: u16) -> Target {
        Target {
            host: host.into(),
            port: json!(port),
        }
    }

    /// C77 (#43): the client's end-to-end fields go upstream in order;
    /// hop-by-hop ones, Host, Expect and the CP's credential do not, and
    /// the CP adds no Origin or User-Agent of its own.
    #[test]
    fn client_headers_are_forwarded_without_hop_by_hop_or_the_cp_secret_c77() {
        let client = header_map(&[
            ("host", b"cp.lan:8765"),
            ("user-agent", b"openai-python/1.0"),
            ("accept", b"text/event-stream"),
            ("x-custom", b"y\xff"),
            ("authorization", b"Bearer s3cret"),
            ("x-api-key", b"s3cret"),
            ("cookie", b"a=1; _auth_token=s3cret; b=2"),
            ("connection", b"keep-alive, X-Drop"),
            ("x-drop", b"gone"),
            ("keep-alive", b"timeout=5"),
            ("te", b"trailers"),
            ("trailer", b"x"),
            ("upgrade", b"h2c"),
            ("proxy-authorization", b"Basic eA=="),
            ("proxy-connection", b"keep-alive"),
            ("transfer-encoding", b"chunked"),
            ("content-length", b"99"),
            ("expect", b"100-continue"),
            ("content-type", b"application/json; charset=utf-8"),
            ("x-custom", b"second"),
        ]);
        let head = proxy_request_head(
            "POST",
            "/v1/x?a=1",
            &target("10.0.0.5", 18080),
            &client,
            7,
            "s3cret",
        );
        assert_eq!(
            String::from_utf8_lossy(&head),
            "POST /v1/x?a=1 HTTP/1.1\r\nHost: 10.0.0.5:18080\r\nuser-agent: openai-python/1.0\r\n\
             accept: text/event-stream\r\nx-custom: y\u{fffd}\r\nx-custom: second\r\n\
             cookie: a=1; b=2\r\ncontent-type: application/json; charset=utf-8\r\n\
             Connection: close\r\nContent-Length: 7\r\n"
        );
        // Header bytes pass as sent.
        assert!(contains(&head, b"x-custom: y\xff\r\n"));
        assert!(!contains(&head, b"s3cret"));
        for gone in [
            "origin",
            "hemlock",
            "pragma",
            "x-drop",
            "keep-alive",
            "upgrade",
            "proxy",
            "expect",
        ] {
            assert!(
                !String::from_utf8_lossy(&head)
                    .to_ascii_lowercase()
                    .contains(gone),
                "{gone}"
            );
        }
        // Authorization is the CP's field: never forwarded, whether or not
        // it holds the secret, and with no secret set; an upstream key goes
        // as X-Api-Key. Without a secret only `_auth_token` cookies stay.
        for secret in ["s3cret", ""] {
            let client = header_map(&[
                ("authorization", b"Bearer sk-upstream"),
                ("x-api-key", b"sk-upstream"),
                ("cookie", b"_auth_token=old; a=1"),
            ]);
            let head = proxy_request_head("GET", "/", &target("h", 1), &client, 0, secret);
            assert_eq!(
                String::from_utf8_lossy(&head),
                "GET / HTTP/1.1\r\nHost: h:1\r\nx-api-key: sk-upstream\r\ncookie: a=1\r\n\
                 Connection: close\r\n",
                "{secret:?}"
            );
        }
        // A cookie without CP parts passes as sent.
        let plain = header_map(&[("cookie", b"a=1;b=2")]);
        let head = proxy_request_head("GET", "/", &target("h", 1), &plain, 0, "s3cret");
        assert!(contains(&head, b"cookie: a=1;b=2\r\n"));
        // Any spelling of the secret stays with the CP; a cookie that is
        // only the secret goes entirely.
        for (name, value) in [
            ("authorization", &b"bearer s3cret"[..]),
            ("authorization", b"Bearer s3cret "),
            ("cookie", b"_auth_token=s3cret"),
            ("x-auth-token", b"s3cret"),
        ] {
            let head = proxy_request_head(
                "GET",
                "/",
                &target("h", 1),
                &header_map(&[(name, value)]),
                0,
                "s3cret",
            );
            assert_eq!(
                String::from_utf8_lossy(&head),
                "GET / HTTP/1.1\r\nHost: h:1\r\nConnection: close\r\n",
                "{name}"
            );
        }
        // No client type: the release's JSON label, only when there is a
        // body. A framed empty body keeps its explicit zero length.
        let none = axum::http::HeaderMap::new();
        let head = String::from_utf8(proxy_request_head(
            "POST",
            "/c",
            &target("::1", 5),
            &none,
            2,
            "",
        ))
        .unwrap();
        assert_eq!(
            head,
            "POST /c HTTP/1.1\r\nHost: [::1]:5\r\nContent-Type: application/json\r\n\
             Connection: close\r\nContent-Length: 2\r\n"
        );
        let framed = header_map(&[("content-length", b"0")]);
        let head = String::from_utf8(proxy_request_head(
            "POST",
            "/c",
            &target("h", 5),
            &framed,
            0,
            "",
        ))
        .unwrap();
        assert_eq!(
            head,
            "POST /c HTTP/1.1\r\nHost: h:5\r\nConnection: close\r\nContent-Length: 0\r\n"
        );
        assert_eq!(host_port("10.0.0.5", &json!(18080)), "10.0.0.5:18080");
        assert_eq!(host_port("::1", &json!(18080)), "[::1]:18080");
        assert_eq!(host_port("[::1]", &json!(18080)), "[::1]:18080");
    }

    /// C77 (#37): the upstream's end-to-end fields come back, in order;
    /// hop-by-hop ones, Content-Length and CORS do not.
    #[test]
    fn upstream_headers_are_relayed_without_hop_by_hop_c77() {
        let pairs = |v: &[(&str, &str)]| -> Vec<(String, String)> {
            v.iter()
                .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
                .collect()
        };
        let upstream = pairs(&[
            ("Content-Type", "text/plain; charset=utf-8"),
            ("Content-Length", "10"),
            ("Connection", "close, X-Hop"),
            ("X-Hop", "1"),
            ("Keep-Alive", "timeout=5"),
            ("Transfer-Encoding", "chunked"),
            ("Trailer", "X"),
            ("Upgrade", "h2c"),
            ("Proxy-Authenticate", "Basic"),
            ("Access-Control-Allow-Origin", "*"),
            ("X-Upstream", "1"),
            ("Server", "llama.cpp"),
            ("Set-Cookie", "a=1"),
            ("Set-Cookie", "b=2"),
        ]);
        assert_eq!(
            relayed_headers(&upstream),
            pairs(&[
                ("Content-Type", "text/plain; charset=utf-8"),
                ("X-Upstream", "1"),
                ("Server", "llama.cpp"),
                ("Set-Cookie", "a=1"),
                ("Set-Cookie", "b=2"),
            ])
        );
    }

    fn header<'a>(reply: &'a Reply, name: &str) -> Option<&'a str> {
        reply
            .headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// C77 (#37, #39): buffered and streamed answers keep the upstream's
    /// status, type and bytes (NULs included); v0.9.7 labels them
    /// application/json or text/event-stream and cuts at the first NUL.
    #[tokio::test]
    async fn answers_keep_the_upstream_status_type_and_bytes_c77() {
        let target = scripted_workload(vec![Act::Send(
            b"HTTP/1.1 201 Created\r\nContent-Type: text/plain\r\nX-Up: 1\r\n\
              Content-Length: 7\r\n\r\nab\0c\xffde",
        )])
        .await;
        let reply = fwd(&target, "/x", "POST", b"{}").await;
        assert_eq!(reply.status, 201);
        assert!(reply.passthrough);
        assert_eq!(header(&reply, "content-type"), Some("text/plain"));
        assert_eq!(header(&reply, "x-up"), Some("1"));
        assert_eq!(header(&reply, "content-length"), None);
        assert_eq!(reply.raw.as_deref(), Some(&b"ab\0c\xffde"[..]));
        // A JSON 400 to a stream request is a JSON 400, and a 204 has no
        // type at all.
        for (answer, status, kind) in [
            (
                &b"HTTP/1.1 400 Bad\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}"[..],
                400,
                Some("application/json"),
            ),
            (&b"HTTP/1.1 204 No Content\r\n\r\n"[..], 204, None),
        ] {
            let target = scripted_workload(vec![Act::Send(answer)]).await;
            let reply = fwd(&target, "/x", "POST", br#"{"stream":true}"#).await;
            assert_eq!(reply.status, status);
            assert_eq!(header(&reply, "content-type"), kind);
            assert_eq!(header(&reply, "cache-control"), Some("no-cache"));
            let (got, cut) = frames_and_end(reply, tokio::time::Instant::now()).await;
            assert_eq!(cut, None);
            let body: String = got.into_iter().map(|(_, d)| d).collect();
            assert_eq!(body, if status == 400 { "{}" } else { "" });
        }
    }

    /// C77 (#38): a buffered body cut short is a 502 in the CP's error
    /// shape; a cut stream ends with a StreamCut (the client connection is
    /// aborted). v0.9.7 passes both on as complete.
    #[tokio::test]
    async fn a_truncated_upstream_body_is_not_passed_as_complete_c77() {
        for cut in [
            &b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\npartial"[..],
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n",
        ] {
            let target = scripted_workload(vec![Act::Send(cut)]).await;
            let reply = fwd(&target, "/c", "POST", b"{}").await;
            assert_eq!(reply.status, 502);
            let url = format!("http://{}:{}/c", target.host, concat(&target.port));
            assert_eq!(
                serde_json::from_str::<Value>(&reply.body).unwrap(),
                json!({"error": format!("llama-server at {url} sent an incomplete response: {TRUNCATED}")})
            );
        }
        let target = scripted_workload(vec![Act::Send(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
              Transfer-Encoding: chunked\r\n\r\n9\r\ndata: 0\n\n\r\n",
        )])
        .await;
        let reply = fwd(&target, "/c", "POST", br#"{"stream":true}"#).await;
        assert_eq!(reply.status, 200);
        let (got, cut) = frames_and_end(reply, tokio::time::Instant::now()).await;
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].1, "data: 0\n\n");
        assert_eq!(cut, Some(StreamCut(TRUNCATED)));
        // A close-delimited stream ends with the connection: complete.
        let target = scripted_workload(vec![Act::Send(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: 0\n\n",
        )])
        .await;
        let reply = fwd(&target, "/c", "POST", br#"{"stream":true}"#).await;
        let (_, cut) = frames_and_end(reply, tokio::time::Instant::now()).await;
        assert_eq!(cut, None);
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
            "connection: close\r\nUser-Agent: witchgrid-cp/1.0\r\nAccept: text/event-stream, application/json, */*\r\nContent-Type"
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

    /// Every frame of a streamed reply with its arrival time after `start`,
    /// and how the body ended (`None`: cleanly).
    async fn frames_and_end(
        reply: Reply,
        start: tokio::time::Instant,
    ) -> (Vec<(Duration, String)>, Option<StreamCut>) {
        let mut body = reply.stream.expect("a streamed reply");
        let mut out = Vec::new();
        while let Some(frame) =
            std::future::poll_fn(|cx| http_body::Body::poll_frame(Pin::new(&mut body), cx)).await
        {
            match frame {
                Ok(frame) => {
                    let data = frame.into_data().unwrap();
                    out.push((start.elapsed(), String::from_utf8_lossy(&data).into_owned()));
                }
                Err(cut) => return (out, Some(cut)),
            }
        }
        (out, None)
    }

    /// The frames of a stream that must end cleanly.
    async fn frames(reply: Reply, start: tokio::time::Instant) -> Vec<(Duration, String)> {
        let (out, cut) = frames_and_end(reply, start).await;
        assert_eq!(cut, None, "{out:?}");
        out
    }

    /// No client headers, no secret.
    fn bare() -> Client<'static> {
        static EMPTY: std::sync::LazyLock<axum::http::HeaderMap> =
            std::sync::LazyLock::new(Default::default);
        Client {
            headers: &EMPTY,
            secret: "",
        }
    }

    async fn fwd(target: &Target, suffix: &str, method: &str, body: &[u8]) -> Reply {
        forward(target, suffix, method, body, &bare()).await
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
        let reply = fwd(&target, "/completion", "POST", br#"{"prompt":"p"}"#).await;
        assert_eq!(reply.status, 200);
        assert_eq!(reply.raw.as_deref(), Some(&br#"{"content":"x"}"#[..]));
        assert_eq!(secs(start.elapsed()), 25);
        // Just inside the budget still succeeds.
        let target = scripted_workload(vec![
            Act::Wait(Duration::from_secs(599)),
            Act::Send(OK_BODY),
        ])
        .await;
        let reply = fwd(&target, "/completion", "POST", b"{}").await;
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
            let reply = fwd(&target, "/c", "POST", body).await;
            assert_eq!(secs(start.elapsed()), 600, "{failure}");
            assert_eq!(reply.status, 502);
            assert!(reply.stream.is_none());
            let url = format!("http://{}:{}/c", target.host, concat(&target.port));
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
        let reply = fwd(&target, "/c", "POST", b"{}").await;
        assert_eq!(secs(start.elapsed()), 600);
        assert_eq!(reply.status, 502);
        assert!(reply.body.ends_with(&format!("{BUFFERED_FAILURE}\"}}")));
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_connection_is_still_an_immediate_502() {
        // On the paused clock, over the in-memory transport: nothing in the
        // proxy waits after a refused connect (no retry, no backoff, not
        // the 20 s UPSTREAM_CONNECT, not the 600 s budget).
        let target = super::fake_workload::refusing_workload();
        for (body, failure) in [
            (&b"{}"[..], BUFFERED_FAILURE),
            (&br#"{"stream":true}"#[..], STREAM_FAILURE),
        ] {
            let start = tokio::time::Instant::now();
            let reply = fwd(&target, "/c", "POST", body).await;
            assert_eq!(reply.status, 502);
            assert!(
                reply.body.ends_with(&format!("{failure}\"}}")),
                "{}",
                reply.body
            );
            assert_eq!(start.elapsed(), Duration::ZERO);
        }
    }

    #[tokio::test]
    async fn a_refused_loopback_connection_is_an_immediate_502_in_real_time() {
        // The same over a real closed loopback port, on the real clock (a
        // paused clock races kernel readiness, see client::memory): the
        // kernel's refusal is answered well inside one second, far below
        // the 20 s connect bound a retry or backoff loop would run into.
        let target = super::fake_workload::refusing_loopback();
        for body in [&b"{}"[..], &br#"{"stream":true}"#[..]] {
            let start = std::time::Instant::now();
            let reply = fwd(&target, "/c", "POST", body).await;
            assert_eq!(reply.status, 502);
            assert!(
                start.elapsed() < Duration::from_secs(1),
                "{:?}",
                start.elapsed()
            );
        }
    }

    #[test]
    fn the_upstream_deadlines_are_the_c61_values() {
        // The paused-clock tests above assert elapsed times against these
        // production constants: 600 s for headers, a buffered exchange and
        // a stream gap (v0.9.7: 20 s and 60 s), 20 s to connect.
        assert_eq!(UPSTREAM_HEADERS, Duration::from_secs(600));
        assert_eq!(BUFFERED_TOTAL, Duration::from_secs(600));
        assert_eq!(STREAM_IDLE, Duration::from_secs(600));
        assert_eq!(UPSTREAM_CONNECT, Duration::from_secs(20));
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
        let reply = fwd(&target, "/completion", "POST", br#"{"stream":true}"#).await;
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
    async fn a_stream_is_aborted_after_600_s_without_a_chunk() {
        let target = scripted_workload(vec![
            Act::Send(SSE_HEAD),
            Act::Send(b"data: 0\n\n"),
            Act::Wait(Duration::from_secs(700)),
            Act::Send(b"data: late\n\n"),
        ])
        .await;
        let start = tokio::time::Instant::now();
        let reply = fwd(&target, "/completion", "POST", br#"{"stream":true}"#).await;
        assert_eq!(reply.status, 200);
        let (got, cut) = frames_and_end(reply, start).await;
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].1, "data: 0\n\n");
        // The body ended at the idle deadline, as incomplete (C77, #38).
        assert_eq!(secs(start.elapsed()), 600);
        assert!(cut.is_some());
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

    #[test]
    fn pinned_spawn_port_recovers_the_port_the_agent_binds_c78() {
        let profile = json!({"default_port": 18080});
        // The reply's port wins.
        assert_eq!(
            pinned_spawn_port(
                &json!({"id": "s", "port": 19000}),
                Some(json!(19500)),
                &profile
            ),
            Some(json!(19000))
        );
        // No (or a null) port in the reply: the port the CP sent.
        for svc in [json!({"id": "s"}), json!({"id": "s", "port": null})] {
            assert_eq!(
                pinned_spawn_port(&svc, Some(json!(19500)), &profile),
                Some(json!(19500))
            );
            // Nothing sent: the agent binds the profile's default_port.
            assert_eq!(pinned_spawn_port(&svc, None, &profile), Some(json!(18080)));
            // Nothing to go on: the caller answers 502, never 500.
            assert_eq!(pinned_spawn_port(&svc, None, &json!({})), None);
            assert_eq!(
                pinned_spawn_port(&svc, None, &json!({"default_port": null})),
                None
            );
        }
    }
}
