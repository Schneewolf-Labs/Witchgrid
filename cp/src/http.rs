//! Request dispatch reproducing v0.9.7 `cp/http_server.hml::dispatch`.
//!
//! The release matches the *raw request target* (path plus any query
//! string) against its route table: first exact `(method, path)` routes,
//! then prefix routes, in table order. A method mismatch is a 404, not a
//! 405. Auth runs only after a route matched. Dashboard pages and assets
//! match on the path alone (C87, #63; see [`find_route`]). The table is the release's
//! full route table; every route has a Rust handler.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderValue, Request, Response, StatusCode};

use crate::App;
use crate::auth::{self, Tier};
use crate::hval::Internal;

/// Bodies above this size are refused before dispatch. The release reads
/// any Content-Length; agents' register payloads are far below this.
pub const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

/// A protected route whose `Authorization` header does not pass reads at
/// most this much while looking for the `_auth_token` body fallback. The
/// fallback needs fewer than `auth::BODY_TOKEN_LIMIT` characters of the
/// body before its first NUL (`c_string`), and every character of a
/// lossy UTF-8 decode spans at most 4 bytes, so no body whose pre-NUL part
/// is longer than 4 × that limit can authenticate.
const TOKEN_SCAN_BYTES: usize = 4 * auth::BODY_TOKEN_LIMIT;

#[derive(Debug)]
pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
    /// Raw bytes sent instead of `body` (inference passthrough).
    pub raw: Option<Vec<u8>>,
    /// A streamed body (`write_response`'s `stream_upstream` branch).
    pub stream: Option<crate::llama::SseBody>,
    /// `stream` is the `/events` feed (`handle_events` preamble headers).
    pub events: bool,
    /// `headers` are an inference upstream's own (already without
    /// hop-by-hop and framing fields) and are sent as they are: no default
    /// content type is added (C77, #37).
    pub passthrough: bool,
}

impl Reply {
    pub fn json(status: u16, body: impl Into<String>) -> Self {
        Reply {
            status,
            headers: Vec::new(),
            body: body.into(),
            raw: None,
            stream: None,
            events: false,
            passthrough: false,
        }
    }

    /// An inference upstream's answer relayed with its own status and
    /// headers (C77, #37): `body` is buffered bytes or a stream.
    pub fn upstream(status: u16, headers: Vec<(String, String)>, body: UpstreamBody) -> Self {
        let (raw, stream) = match body {
            UpstreamBody::Bytes(bytes) => (Some(bytes), None),
            UpstreamBody::Stream(stream) => (None, Some(stream)),
        };
        Reply {
            headers,
            raw,
            stream,
            passthrough: true,
            ..Self::json(status, "")
        }
    }

    /// A buffered passthrough body, sent byte for byte.
    pub fn bytes(status: u16, body: Vec<u8>) -> Self {
        Reply {
            raw: Some(body),
            ..Self::json(status, "")
        }
    }

    /// A close-terminated stream: `content-type: text/event-stream`,
    /// `connection: close`, `cache-control: no-cache`, no length.
    pub fn stream(status: u16, body: crate::llama::SseBody) -> Self {
        Reply {
            stream: Some(body),
            ..Self::json(status, "")
        }
    }

    /// The `/events` stream: 200 with the release's SSE preamble headers.
    pub fn event_stream(body: crate::llama::SseBody) -> Self {
        Reply {
            stream: Some(body),
            events: true,
            ..Self::json(200, "")
        }
    }

    pub fn value(status: u16, value: &serde_json::Value) -> Self {
        Self::json(status, value.to_string())
    }

    pub fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_owned(), value.into()));
        self
    }

    fn internal() -> Self {
        Self::json(500, r#"{"error":"internal"}"#)
    }

    fn not_found() -> Self {
        Self::json(404, r#"{"error":"not found"}"#)
    }
}

/// An inference upstream's body as relayed: buffered, or streamed.
pub enum UpstreamBody {
    Bytes(Vec<u8>),
    Stream(crate::llama::SseBody),
}

pub struct Req {
    pub method: String,
    /// Raw request target, including any query string, as the release sees it.
    pub path: String,
    pub authorization: Option<String>,
    /// The body as text (invalid UTF-8 replaced), for the JSON routes.
    pub body: String,
    /// The body bytes as received, for the inference passthrough. Other
    /// routes get only the bytes before the first NUL, as in the release;
    /// the inference route gets them all (C77, #39).
    pub raw: Vec<u8>,
    /// The request header fields, for the inference passthrough (C77,
    /// #43); empty for every other route and for synthesized requests.
    pub headers: axum::http::HeaderMap,
}

/// The request target without its query string: everything before the
/// first `?` (C79, #21). Routes match the raw target as in v0.9.7, but a
/// name or id taken from a path segment never includes the query (v0.9.7
/// makes `/resolve/p?x=1` resolve the alias `p?x=1`).
pub fn path_only(target: &str) -> &str {
    target.split_once('?').map_or(target, |(path, _)| path)
}

/// The query string of the target with its leading `?`, or `""`.
pub fn query_of(target: &str) -> &str {
    target.find('?').map_or("", |at| &target[at..])
}

impl Req {
    /// [`path_only`] of this request's target (C79, #21).
    pub fn route_path(&self) -> &str {
        path_only(&self.path)
    }

    /// [`query_of`] this request's target.
    pub fn query(&self) -> &str {
        query_of(&self.path)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Handler {
    Register,
    ListNodes,
    PatchNode,
    DeleteNode,
    NodeSubresource,
    Health,
    ListServices,
    StopService,
    Resolve,
    Ready,
    Spawn,
    KillUnmanaged,
    ServiceLog,
    ListProfiles,
    CreateProfile,
    GetProfile,
    UpdateProfile,
    DeleteProfile,
    ListAliases,
    UpsertAlias,
    DeleteAlias,
    ModelDelete,
    ScanDirs,
    PlacementPreview,
    Llama,
    OpenAiModels,
    OpenAiProxy,
    GetLayout,
    PlanLayout,
    ApplyLayout,
    LayoutRun,
    ListSettings,
    GetConfig,
    UpdateSettings,
    ListCapabilities,
    ListCatalog,
    Distribute,
    HfSearch,
    HfFiles,
    HfCard,
    HfDiscover,
    PullHf,
    ListTransfers,
    Metrics,
    Events,
    State,
    CreateBench,
    ListBench,
    GetBench,
    Mcp,
    McpGet,
    /// A dashboard page or static asset (`html_response`, asset handlers).
    Page,
    UiNodes,
    UiServices,
    UiLayout,
    UiProfiles,
    UiCapabilities,
    UiCatalog,
    UiBench,
    UiTransfers,
    UiMissing,
    UiStats,
    /// `GET /ui/targets` (C91, #61; not in the release table).
    UiTargets,
    /// `POST /api/idle/touch/{profile}`: direct-client activity heartbeat.
    IdleTouch,
    /// `GET /api/idle`: inspect idle timeouts and active request windows.
    IdleStatus,
    /// `GET /api/reservations` (optional `?node_id=...`).
    ListReservations,
    /// `POST /api/reservations/{id}/renew`.
    RenewReservation,
    /// `DELETE /api/reservations/{id}`.
    DeleteReservation,
}

pub struct Route {
    pub method: &'static str,
    pub path: &'static str,
    pub prefix: bool,
    pub tier: Tier,
    pub handler: Handler,
}

const fn route(method: &'static str, path: &'static str, tier: Tier, handler: Handler) -> Route {
    Route {
        method,
        path,
        prefix: false,
        tier,
        handler,
    }
}

const fn prefix(method: &'static str, path: &'static str, tier: Tier, handler: Handler) -> Route {
    Route {
        method,
        path,
        prefix: true,
        tier,
        handler,
    }
}

use Handler::*;
use Tier::{Control, Inference, Public, Read};

/// The v0.9.7 route table, in release order (`cp/cp.hml::main`).
pub const ROUTES: &[Route] = &[
    route("POST", "/register", Control, Register),
    route("GET", "/nodes", Read, ListNodes),
    prefix("PATCH", "/api/nodes/", Control, PatchNode),
    prefix("DELETE", "/api/nodes/", Control, DeleteNode),
    prefix("*", "/api/nodes/", Control, NodeSubresource),
    route("GET", "/healthz", Public, Health),
    route("GET", "/metrics", Read, Metrics),
    route("POST", "/mcp", Control, Mcp),
    route("GET", "/mcp", Control, McpGet),
    route("POST", "/services", Control, Spawn),
    route("GET", "/services", Control, ListServices),
    route("POST", "/services/stop", Control, StopService),
    route("POST", "/unmanaged/kill", Control, KillUnmanaged),
    prefix("GET", "/services/log/", Read, ServiceLog),
    prefix("GET", "/resolve/", Read, Resolve),
    route("GET", "/", Public, Page),
    route("GET", "/catalog", Public, Page),
    route("GET", "/transfers", Public, Page),
    route("GET", "/profiles", Public, Page),
    route("GET", "/bench", Public, Page),
    route("GET", "/utilities", Public, Page),
    route("GET", "/deploy", Public, Page),
    route("GET", "/settings", Public, Page),
    route("GET", "/assets/styles.css", Public, Page),
    route("GET", "/assets/dashboard.js", Public, Page),
    route("GET", "/assets/logo.svg", Public, Page),
    route("GET", "/assets/vendor/pico.min.css", Public, Page),
    route("GET", "/assets/vendor/htmx.min.js", Public, Page),
    route("GET", "/assets/vendor/alpine.min.js", Public, Page),
    route("GET", "/ui/nodes", Read, UiNodes),
    route("GET", "/ui/services", Read, UiServices),
    route("GET", "/ui/layout", Read, UiLayout),
    route("GET", "/ui/profiles", Read, UiProfiles),
    route("GET", "/ui/capabilities", Read, UiCapabilities),
    route("GET", "/events", Read, Events),
    route("GET", "/api/state", Read, State),
    prefix("GET", "/api/ready/", Read, Ready),
    route("GET", "/api/capabilities", Read, ListCapabilities),
    route("GET", "/api/profiles", Read, ListProfiles),
    route("POST", "/api/profiles", Control, CreateProfile),
    route("GET", "/api/settings", Read, ListSettings),
    route("GET", "/api/config", Read, GetConfig),
    route("PUT", "/api/settings", Control, UpdateSettings),
    route("GET", "/api/profile-aliases", Read, ListAliases),
    route("PUT", "/api/profile-aliases", Control, UpsertAlias),
    prefix("DELETE", "/api/profile-aliases/", Control, DeleteAlias),
    prefix("GET", "/api/profiles/", Read, GetProfile),
    prefix("PUT", "/api/profiles/", Control, UpdateProfile),
    prefix("DELETE", "/api/profiles/", Control, DeleteProfile),
    route("GET", "/api/catalog", Read, ListCatalog),
    route("GET", "/ui/catalog", Read, UiCatalog),
    route("POST", "/models/distribute", Control, Distribute),
    route("POST", "/models/delete", Control, ModelDelete),
    route("POST", "/api/scan-dirs", Control, ScanDirs),
    route("POST", "/api/hf/search", Control, HfSearch),
    route("POST", "/api/hf/files", Control, HfFiles),
    route("POST", "/api/hf/card", Control, HfCard),
    route("POST", "/api/hf/discover", Control, HfDiscover),
    route("POST", "/models/pull_hf", Control, PullHf),
    route("POST", "/api/placement_preview", Read, PlacementPreview),
    route("GET", "/api/layout", Read, GetLayout),
    route("POST", "/api/layout/plan", Read, PlanLayout),
    route("POST", "/api/layout/apply", Control, ApplyLayout),
    prefix("GET", "/api/layout/runs/", Read, LayoutRun),
    route("GET", "/api/transfers", Read, ListTransfers),
    route("POST", "/api/bench", Control, CreateBench),
    route("GET", "/api/bench", Read, ListBench),
    prefix("GET", "/api/bench/", Read, GetBench),
    route("GET", "/ui/bench", Read, UiBench),
    route("GET", "/ui/transfers", Read, UiTransfers),
    route("GET", "/ui/missing", Read, UiMissing),
    route("GET", "/ui/stats", Read, UiStats),
    // C91 (#61): the live nodes the dashboard's pickers offer as targets.
    route("GET", "/ui/targets", Read, UiTargets),
    route("GET", "/api/idle", Read, IdleStatus),
    prefix("POST", "/api/idle/touch/", Inference, IdleTouch),
    prefix("GET", "/api/reservations", Read, ListReservations),
    prefix("POST", "/api/reservations/", Control, RenewReservation),
    prefix("DELETE", "/api/reservations/", Control, DeleteReservation),
    route("GET", "/v1/models", Inference, OpenAiModels),
    route("POST", "/v1/chat/completions", Inference, OpenAiProxy),
    route("POST", "/v1/completions", Inference, OpenAiProxy),
    route("POST", "/v1/embeddings", Inference, OpenAiProxy),
    prefix("*", crate::llama::LLAMA_PREFIX, Inference, Llama),
];

/// Exact routes first, then prefix routes, each in table order.
///
/// Dashboard pages and static assets ([`Handler::Page`]) match on the path
/// before the query, so `/profiles?prefill_alias=x` is the profiles page
/// and the page's own script reads the query (C87, #63; v0.9.7 matches the
/// raw target and answers 404). Every other route still matches the raw
/// target, as in v0.9.7.
pub fn find_route(method: &str, path: &str) -> Option<&'static Route> {
    let method_match = |r: &Route| r.method == method || r.method == "*";
    let exact = |r: &Route| {
        if r.handler == Page {
            r.path == path_only(path)
        } else {
            r.path == path
        }
    };
    ROUTES
        .iter()
        .find(|r| !r.prefix && method_match(r) && exact(r))
        .or_else(|| {
            ROUTES
                .iter()
                .find(|r| r.prefix && method_match(r) && path.starts_with(r.path))
        })
}

pub async fn dispatch(app: &Arc<App>, req: &Req) -> Reply {
    let Some(route) = find_route(&req.method, &req.path) else {
        return Reply::not_found();
    };
    if let Some(denied) = auth::check(
        &app.config.auth,
        route.tier,
        req.authorization.as_deref(),
        &req.body,
    ) {
        return denied;
    }
    let result: Result<Reply, Internal> = match route.handler {
        Register => crate::registry::register(app, req),
        ListNodes => crate::registry::list_nodes(app),
        PatchNode => crate::registry::patch_node(app, req),
        DeleteNode => {
            let rest = req
                .route_path()
                .get("/api/nodes/".len()..)
                .unwrap_or_default();
            if rest.contains('/') {
                crate::proxies::node_subresource(app, req).await
            } else {
                crate::registry::delete_node(app, req)
            }
        }
        NodeSubresource => {
            let rest = req
                .route_path()
                .strip_prefix("/api/nodes/")
                .unwrap_or_default();
            if let Some(node_id) = rest.strip_suffix("/reservations")
                && !node_id.is_empty()
                && !node_id.contains('/')
            {
                match req.method.as_str() {
                    "GET" => crate::reservations::list_reservations_for(app, node_id),
                    "POST" => {
                        Box::pin(crate::reservations::create_reservation(app, node_id, req)).await
                    }
                    _ => Ok(Reply::not_found()),
                }
            } else {
                crate::proxies::node_subresource(app, req).await
            }
        }
        Health => Ok(crate::registry::health()),
        ListServices => crate::services::list_services(app).await,
        StopService => crate::services::stop_service(app, req).await,
        Resolve => crate::services::resolve(app, req).await,
        Ready => crate::services::ready(app, req).await,
        IdleTouch => crate::idle::touch_route(app, req),
        IdleStatus => crate::idle::status_route(app),
        ListReservations => crate::reservations::list_reservations(app, req),
        RenewReservation => crate::reservations::renew_reservation(app, req),
        DeleteReservation => crate::reservations::delete_reservation(app, req),
        Spawn => Box::pin(crate::placement::spawn(app, req)).await,
        KillUnmanaged => crate::proxies::kill_unmanaged(app, req).await,
        ServiceLog => crate::proxies::service_log(app, req).await,
        ListProfiles => crate::profiles::list_profiles(app),
        CreateProfile => crate::profiles::create_profile(app, req),
        GetProfile => crate::profiles::get_profile(app, req),
        UpdateProfile => crate::profiles::update_profile(app, req),
        DeleteProfile => crate::profiles::delete_profile(app, req).await,
        ListAliases => crate::profiles::list_aliases(app),
        UpsertAlias => crate::profiles::upsert_alias(app, req),
        DeleteAlias => crate::profiles::delete_alias(app, req),
        ModelDelete => crate::proxies::model_delete(app, req).await,
        ScanDirs => crate::proxies::scan_dirs(app, req).await,
        PlacementPreview => crate::placement::preview(app, req),
        Llama => Box::pin(crate::llama::handle(app, req)).await,
        OpenAiModels => crate::llama::openai_models(app),
        OpenAiProxy => Box::pin(crate::llama::handle_openai(app, req)).await,
        GetLayout => crate::layout_api::get_layout(app).await,
        PlanLayout => Box::pin(crate::layout_api::plan(app, req)).await,
        ApplyLayout => Box::pin(crate::layout_api::apply(app, req)).await,
        LayoutRun => crate::layout_api::get_run(app, req),
        ListSettings => crate::settings::list_settings(app),
        GetConfig => crate::settings::get_config(app),
        UpdateSettings => crate::settings::update_settings(app, req),
        ListCapabilities => crate::models::list_capabilities(app).await,
        ListCatalog => crate::models::list_catalog(app),
        Distribute => Box::pin(crate::models::distribute(app, req)).await,
        HfSearch => crate::hf::search(app, req).await,
        HfFiles => crate::hf::files(app, req).await,
        HfCard => crate::hf::card(app, req).await,
        HfDiscover => crate::hf::discover(app, req).await,
        PullHf => Box::pin(crate::hf::pull_hf(app, req)).await,
        ListTransfers => crate::models::list_transfers(app).await,
        Metrics => crate::metrics::handle(app),
        Events => Ok(crate::events::handle_events(app)),
        State => crate::events::handle_state(app).await,
        CreateBench => crate::bench::create(app, req),
        ListBench => crate::bench::list(app),
        GetBench => crate::bench::get(app, req),
        Mcp => Box::pin(crate::mcp::handle(app, req)).await,
        McpGet => Ok(crate::mcp::handle_get()),
        Page => crate::dashboard::static_page(route.path)
            .ok_or_else(|| Internal(format!("no embedded asset for {}", route.path))),
        UiNodes => crate::ui::nodes(app).await,
        UiServices => crate::ui::services(app).await,
        UiLayout => crate::ui::layout(app),
        UiProfiles => crate::ui::profiles(app),
        UiCapabilities => crate::ui::capabilities(app).await,
        UiCatalog => crate::ui::catalog(app),
        UiBench => crate::ui::bench(app),
        UiTransfers => crate::ui::transfers(app).await,
        UiMissing => crate::ui::missing(app),
        UiStats => crate::ui::stats(app).await,
        UiTargets => crate::registry::ui_targets(app),
    };
    result.unwrap_or_else(|Internal(error)| {
        eprintln!("[error] {} {}: {}", req.method, req.path, error);
        Reply::internal()
    })
}

/// How far [`read_body`] got.
enum BodyRead {
    /// The whole body, at most the limit.
    Done(Vec<u8>),
    /// More than the limit; the bytes read so far (limit + 1 or more).
    Over(Vec<u8>),
    /// The client's body stream failed.
    Failed,
}

/// Append the rest of `body` to `buf` while `buf` stays within `limit`.
async fn read_body(body: &mut Body, mut buf: Vec<u8>, limit: usize) -> BodyRead {
    use http_body::Body as _;
    loop {
        if buf.len() > limit {
            return BodyRead::Over(buf);
        }
        let frame = std::future::poll_fn(|cx| std::pin::Pin::new(&mut *body).poll_frame(cx)).await;
        match frame {
            None => return BodyRead::Done(buf),
            Some(Err(_)) => return BodyRead::Failed,
            Some(Ok(frame)) => {
                if let Ok(data) = frame.into_data() {
                    buf.extend_from_slice(&data);
                }
            }
        }
    }
}

fn too_large() -> Reply {
    Reply::json(413, r#"{"error":"request body too large or unreadable"}"#)
}

/// Read the body only as far as the route and its auth need (review r31
/// M3): the route and the `Authorization` header are decided first, from
/// the request line and headers. A protected request without a passing
/// bearer cannot be refused from its headers alone, because v0.9.7 admits
/// a body `_auth_token` (rust-cp PARITY "Auth"; `cp_parity.py` Auth sends
/// one); its body read is bounded instead, 4 MiB rather than 32 MiB.
/// - No route: the 404 at once, the body unread (the release's answer for
///   any body). The connection's lingering close (`server::Lingering`)
///   drains what the client still sends, so the answer is not lost to a
///   reset; this used to read up to 64 KiB first, which a client could
///   stall (C65).
/// - Open tier or a passing bearer: up to 32 MiB as before (413 past it).
/// - Otherwise only the `_auth_token` fallback can admit the request, so
///   at most `TOKEN_SCAN_BYTES` are read before deciding; a body admitted
///   by its token is then read on up to 32 MiB. The 401 for a body past
///   32 MiB used to be a 413; every outcome for smaller bodies (the
///   `cp_parity.py` Auth cases) is unchanged.
///
/// Every read here is also bounded in time by the server's body deadline
/// (`server::body_deadline`, C65): a body that has not fully arrived in
/// time fails the read, and the client gets a 408 instead of the 413 or
/// 401 this function returns.
async fn read_request_body(
    app: &App,
    route: Option<&Route>,
    authorization: Option<&str>,
    body: &mut Body,
) -> Result<Vec<u8>, Reply> {
    let Some(route) = route else {
        return Err(Reply::not_found());
    };
    if auth::check(&app.config.auth, route.tier, authorization, "").is_none() {
        return match read_body(body, Vec::new(), MAX_BODY_BYTES).await {
            BodyRead::Done(bytes) => Ok(bytes),
            BodyRead::Over(_) | BodyRead::Failed => Err(too_large()),
        };
    }
    let prefix = match read_body(body, Vec::new(), TOKEN_SCAN_BYTES).await {
        // dispatch makes the auth decision on the whole body.
        BodyRead::Done(bytes) => return Ok(bytes),
        BodyRead::Failed => return Err(too_large()),
        BodyRead::Over(prefix) => prefix,
    };
    // The inference route's body is not cut at a NUL (C77, #39), so its
    // token is looked for in the whole body, which past the scan cap has
    // too many characters to be admitted.
    let head = if keeps_nul(route) {
        &prefix[..]
    } else {
        crate::llama::c_string(&prefix)
    };
    if head.len() == prefix.len()
        || auth::check(
            &app.config.auth,
            route.tier,
            authorization,
            &String::from_utf8_lossy(head),
        )
        .is_some()
    {
        return Err(auth::unauthorized());
    }
    match read_body(body, prefix, MAX_BODY_BYTES).await {
        BodyRead::Done(bytes) => Ok(bytes),
        BodyRead::Over(_) | BodyRead::Failed => Err(too_large()),
    }
}

/// The inference route takes its body as bytes, NULs included (C77, #39);
/// every other route sees only the bytes before the first NUL.
fn keeps_nul(route: &Route) -> bool {
    route.handler == Llama
}

/// Axum fallback: adapt a hyper request to the release request model.
pub async fn entry(app: Arc<App>, request: Request<Body>) -> Response<Body> {
    let method = request.method().as_str().to_owned();
    let path = request.uri().path_and_query().map_or_else(
        || request.uri().path().to_owned(),
        |p| p.as_str().to_owned(),
    );
    let authorization = request
        .headers()
        .get("authorization")
        .map(|v| String::from_utf8_lossy(v.as_bytes()).trim().to_owned());
    let route = find_route(&method, &path);
    let binary = route.is_some_and(keeps_nul);
    let (parts, mut body) = request.into_parts();
    let headers = if binary {
        parts.headers
    } else {
        Default::default()
    };
    let reply = match read_request_body(&app, route, authorization.as_deref(), &mut body).await {
        Ok(mut bytes) => {
            // `parse_request` turns the body into a Hemlock string, which
            // ends at the first NUL byte: every route but the inference
            // proxy sees only the bytes before it (rust-cp difference 11,
            // matched; the proxy's C77, #39).
            if !binary {
                let kept = crate::llama::c_string(&bytes).len();
                bytes.truncate(kept);
            }
            let req = Req {
                method,
                path,
                authorization,
                body: String::from_utf8_lossy(&bytes).into_owned(),
                raw: bytes,
                headers,
            };
            dispatch(&app, &req).await
        }
        Err(reply) => reply,
    };
    into_response(reply)
}

/// `write_response`: JSON content type for non-empty bodies unless the
/// handler set one, explicit length, and `connection: close`.
pub fn into_response(reply: Reply) -> Response<Body> {
    let status = StatusCode::from_u16(reply.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    if reply.passthrough {
        // An inference upstream's answer: its status and headers as sent
        // (C77, #37); hyper frames the body.
        let mut builder = Response::builder().status(status);
        for (name, value) in &reply.headers {
            if let (Ok(name), Ok(value)) = (
                axum::http::HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_str(value),
            ) {
                builder = builder.header(name, value);
            }
        }
        let builder = builder.header("connection", "close");
        let body = match (reply.stream, reply.raw) {
            (Some(stream), _) => Body::new(stream),
            (None, raw) => Body::from(raw.unwrap_or_default()),
        };
        return builder.body(body).unwrap_or_else(|_| internal_response());
    }
    if reply.events
        && let Some(stream) = reply.stream
    {
        let built = Response::builder()
            .status(status)
            .header("content-type", "text/event-stream")
            .header("cache-control", "no-cache")
            .header("connection", "keep-alive")
            .header("x-accel-buffering", "no")
            .body(Body::new(stream));
        return built.unwrap_or_else(|_| internal_response());
    }
    if let Some(stream) = reply.stream {
        let built = Response::builder()
            .status(status)
            .header("content-type", "text/event-stream")
            .header("connection", "close")
            .header("cache-control", "no-cache")
            .body(Body::new(stream));
        return built.unwrap_or_else(|_| internal_response());
    }
    if let Some(raw) = reply.raw {
        let mut builder = Response::builder().status(status);
        if !raw.is_empty() {
            builder = builder.header("content-type", "application/json");
        }
        return builder
            .header("connection", "close")
            .body(Body::from(raw))
            .unwrap_or_else(|_| internal_response());
    }
    let mut builder = Response::builder().status(status);
    let has_type = reply
        .headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("content-type"));
    if !reply.body.is_empty() && !has_type {
        builder = builder.header("content-type", "application/json");
    }
    for (name, value) in &reply.headers {
        if let Ok(value) = HeaderValue::from_str(value) {
            builder = builder.header(name.as_str(), value);
        }
    }
    let builder = builder.header("connection", "close");
    builder
        .body(Body::from(reply.body))
        .unwrap_or_else(|_| internal_response())
}

fn internal_response() -> Response<Body> {
    let mut response = Response::new(Body::from(r#"{"error":"internal"}"#));
    *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_before_prefix_and_raw_target_matching() {
        let r = find_route("GET", "/services").unwrap();
        assert_eq!(r.handler, ListServices);
        assert_eq!(
            find_route("POST", "/services/stop").unwrap().handler,
            StopService
        );
        // The query string is part of the release match target (API
        // routes; pages match on the path alone, C87).
        assert!(find_route("GET", "/nodes?x=1").is_none());
        assert!(find_route("POST", "/nodes").is_none());
        assert!(find_route("GET", "/resolve").is_none());
        assert_eq!(find_route("GET", "/resolve/").unwrap().handler, Resolve);
        assert_eq!(
            find_route("PATCH", "/api/nodes/a").unwrap().handler,
            PatchNode
        );
        assert_eq!(
            find_route("GET", "/api/nodes/a").unwrap().handler,
            NodeSubresource
        );
        assert_eq!(find_route("GET", "/healthz").unwrap().tier, Public);
        assert_eq!(find_route("GET", "/services").unwrap().tier, Control);
        assert_eq!(find_route("GET", "/api/ready/x").unwrap().tier, Read);
        assert_eq!(find_route("DELETE", "/v1/llama/x").unwrap().tier, Inference);
    }

    /// C79 (#21): names and ids come from the path before the query.
    #[test]
    fn the_query_is_split_off_the_path_c79() {
        assert_eq!(path_only("/resolve/p?x=1"), "/resolve/p");
        assert_eq!(query_of("/resolve/p?x=1"), "?x=1");
        assert_eq!(path_only("/api/nodes/n1?a=/b?c"), "/api/nodes/n1");
        assert_eq!(query_of("/api/nodes/n1?a=/b?c"), "?a=/b?c");
        assert_eq!(path_only("/resolve/p"), "/resolve/p");
        assert_eq!(query_of("/resolve/p"), "");
        assert_eq!(path_only("/resolve/p?"), "/resolve/p");
        assert_eq!(query_of("/resolve/p?"), "?");
        // Routing still matches the raw target, as in v0.9.7.
        assert!(find_route("GET", "/nodes?x=1").is_none());
        assert_eq!(
            find_route("GET", "/resolve/p?x=1").unwrap().handler,
            Resolve
        );
    }

    /// C87 (#63): pages and assets match on the path before the query, so
    /// the editor's `/profiles?prefill_alias=…` links reach the page; API
    /// and fragment routes still match the raw target; unknown paths stay
    /// unmatched with or without a query.
    #[test]
    fn pages_match_the_path_before_the_query_c87() {
        for (path, _, _) in crate::dashboard::STATIC {
            for target in [
                format!("{path}?x=1"),
                format!("{path}?"),
                format!("{path}?prefill_alias=a/b?c"),
            ] {
                let route = find_route("GET", &target).unwrap();
                assert_eq!((route.handler, route.path), (Page, path), "{target}");
                assert_eq!(route.tier, Public, "{target}");
            }
            assert!(find_route("POST", &format!("{path}?x=1")).is_none());
        }
        for unknown in [
            "/nope?x=1",
            "/profiles/x?y=1",
            "/profilesx?y",
            "/profiles/?prefill_alias=x",
            "?x=1",
        ] {
            assert!(find_route("GET", unknown).is_none(), "{unknown}");
        }
        for api in [
            "/nodes?x=1",
            "/api/profiles?x=1",
            "/ui/profiles?x=1",
            "/metrics?x=1",
            "/healthz?x=1",
        ] {
            assert!(find_route("GET", api).is_none(), "{api}");
        }
    }

    #[test]
    fn models_settings_and_hf_routes_keep_release_tiers() {
        for (method, path, tier, handler) in [
            ("GET", "/api/settings", Read, ListSettings),
            ("PUT", "/api/settings", Control, UpdateSettings),
            ("GET", "/api/config", Read, GetConfig),
            ("GET", "/api/capabilities", Read, ListCapabilities),
            ("GET", "/api/catalog", Read, ListCatalog),
            ("POST", "/models/distribute", Control, Distribute),
            ("POST", "/api/hf/search", Control, HfSearch),
            ("POST", "/api/hf/files", Control, HfFiles),
            ("POST", "/api/hf/card", Control, HfCard),
            ("POST", "/api/hf/discover", Control, HfDiscover),
            ("POST", "/models/pull_hf", Control, PullHf),
            ("GET", "/api/transfers", Read, ListTransfers),
            ("GET", "/metrics", Read, Metrics),
            ("GET", "/events", Read, Events),
            ("GET", "/api/state", Read, State),
            ("POST", "/api/bench", Control, CreateBench),
            ("GET", "/api/bench", Read, ListBench),
            ("GET", "/api/bench/x", Read, GetBench),
            ("GET", "/api/bench/", Read, GetBench),
            ("POST", "/mcp", Control, Mcp),
            ("GET", "/mcp", Control, McpGet),
        ] {
            let route = find_route(method, path).unwrap();
            assert_eq!(
                (route.tier, route.handler),
                (tier, handler),
                "{method} {path}"
            );
        }
        assert!(find_route("POST", "/api/settings").is_none());
        assert!(find_route("PUT", "/api/bench").is_none());
        assert!(find_route("PUT", "/mcp").is_none());
        assert!(find_route("GET", "/mcp?x=1").is_none());
        assert!(find_route("GET", "/metrics?x=1").is_none());
        assert_eq!(find_route("GET", "/ui/bench").unwrap().handler, UiBench);
        assert_eq!(find_route("GET", "/catalog").unwrap().handler, Page);
        assert_eq!(find_route("GET", "/ui/catalog").unwrap().handler, UiCatalog);
        assert_eq!(find_route("GET", "/ui/catalog").unwrap().tier, Read);
        assert_eq!(
            find_route("GET", "/ui/transfers").unwrap().handler,
            UiTransfers
        );
        assert_eq!(find_route("GET", "/ui/transfers").unwrap().tier, Read);
        assert_eq!(find_route("GET", "/assets/logo.svg").unwrap().tier, Public);
        assert_eq!(find_route("GET", "/").unwrap().tier, Public);
        assert_eq!(find_route("GET", "/ui/targets").unwrap().handler, UiTargets);
        assert_eq!(find_route("GET", "/ui/targets").unwrap().tier, Read);
        assert_eq!(
            find_route("POST", "/api/idle/touch/kintsugi-v2")
                .unwrap()
                .handler,
            IdleTouch
        );
        assert_eq!(
            find_route("POST", "/api/idle/touch/kintsugi-v2")
                .unwrap()
                .tier,
            Inference
        );
        assert_eq!(
            find_route("DELETE", "/api/nodes/mac-mini").unwrap().handler,
            DeleteNode
        );
        assert_eq!(
            find_route("DELETE", "/api/nodes/mac-mini").unwrap().tier,
            Control
        );
        assert_eq!(find_route("GET", "/api/idle").unwrap().handler, IdleStatus);
        assert_eq!(find_route("GET", "/api/idle").unwrap().tier, Read);
        assert_eq!(
            find_route("GET", "/v1/models").unwrap().handler,
            OpenAiModels
        );
        assert_eq!(find_route("GET", "/v1/models").unwrap().tier, Inference);
        for ep in ["/v1/chat/completions", "/v1/completions", "/v1/embeddings"] {
            let route = find_route("POST", ep).unwrap();
            assert_eq!(route.handler, OpenAiProxy, "{ep}");
            assert_eq!(route.tier, Inference, "{ep}");
        }
        assert_eq!(
            find_route("GET", "/api/reservations").unwrap().handler,
            ListReservations
        );
        assert_eq!(
            find_route("GET", "/api/reservations?node_id=spark")
                .unwrap()
                .handler,
            ListReservations
        );
        assert_eq!(find_route("GET", "/api/reservations").unwrap().tier, Read);
        assert_eq!(
            find_route("POST", "/api/reservations/res-1/renew")
                .unwrap()
                .handler,
            RenewReservation
        );
        assert_eq!(
            find_route("POST", "/api/reservations/res-1/renew")
                .unwrap()
                .tier,
            Control
        );
        assert_eq!(
            find_route("DELETE", "/api/reservations/res-1")
                .unwrap()
                .handler,
            DeleteReservation
        );
        assert_eq!(
            find_route("DELETE", "/api/reservations/res-1")
                .unwrap()
                .tier,
            Control
        );
        // 70 base routes + 3 vendored frontend assets (`/assets/vendor/*`)
        // + idle routes (`POST /api/idle/touch/*`, `GET /api/idle`)
        // + `DELETE /api/nodes/*` + 4 OpenAI root endpoints (`/v1/models`,
        // `/v1/chat/completions`, `/v1/completions`, `/v1/embeddings`)
        // + 3 reservation routes (`GET /api/reservations`,
        // `POST /api/reservations/*`, `DELETE /api/reservations/*`).
        assert_eq!(ROUTES.len(), 83);
        for (path, _, _) in crate::dashboard::STATIC {
            let route = find_route("GET", path).unwrap();
            assert_eq!(route.handler, Page, "{path}");
            assert_eq!(route.tier, Public, "{path}");
        }
    }

    /// A request body that yields `chunks`, then either ends or stays
    /// pending forever (a client that stopped sending).
    struct Drip {
        chunks: std::collections::VecDeque<Vec<u8>>,
        ends: bool,
    }

    impl http_body::Body for Drip {
        type Data = axum::body::Bytes;
        type Error = std::convert::Infallible;
        fn poll_frame(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
            match self.chunks.pop_front() {
                Some(chunk) => {
                    std::task::Poll::Ready(Some(Ok(http_body::Frame::data(chunk.into()))))
                }
                None if self.ends => std::task::Poll::Ready(None),
                None => std::task::Poll::Pending,
            }
        }
    }

    fn secret_app() -> Arc<App> {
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
        App::new(config, db)
    }

    /// `entry` for one request; None when it is still waiting after 5 s.
    async fn answer(
        app: &Arc<App>,
        method: &str,
        path: &str,
        bearer: Option<&str>,
        chunks: Vec<Vec<u8>>,
        ends: bool,
    ) -> Option<(u16, String)> {
        let mut builder = Request::builder().method(method).uri(path);
        if let Some(token) = bearer {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        let body = Body::new(Drip {
            chunks: chunks.into(),
            ends,
        });
        let request = builder.body(body).unwrap();
        let response =
            tokio::time::timeout(Duration::from_secs(5), entry(Arc::clone(app), request))
                .await
                .ok()?;
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        Some((status, String::from_utf8(bytes.to_vec()).unwrap()))
    }

    use std::time::Duration;

    /// Review r31 M3: route and header auth are decided before the body.
    #[tokio::test]
    async fn route_and_auth_are_decided_before_the_body_is_read() {
        let app = secret_app();
        let unauthorized = (401, r#"{"error":"unauthorized"}"#.to_owned());
        let stalled = vec![vec![b'{'; 1024]];
        assert_eq!(
            answer(&app, "POST", "/x", None, stalled.clone(), true)
                .await
                .map(|r| r.0),
            Some(404)
        );
        // An unmatched route answers 404 (not 413) without reading the
        // body, even one that never finishes (C65).
        let big = vec![vec![b'x'; 65537]];
        assert_eq!(
            answer(&app, "POST", "/x", None, big, false)
                .await
                .map(|r| r.0),
            Some(404)
        );
        // An authorized client's body is still awaited (no early answer).
        assert_eq!(
            answer(
                &app,
                "POST",
                "/register",
                Some("s3cret"),
                stalled.clone(),
                false
            )
            .await,
            None
        );
        // A protected route without a passing bearer may still be admitted
        // by `_auth_token` (the release accepts it), so its body is awaited
        // too, but only up to TOKEN_SCAN_BYTES (see the next test).
        assert_eq!(
            answer(
                &app,
                "POST",
                "/register",
                Some("wrong"),
                stalled.clone(),
                false
            )
            .await,
            None
        );
        assert_eq!(
            answer(&app, "POST", "/register", None, vec![], true).await,
            Some(unauthorized)
        );
        // Open tiers read the body as before.
        assert_eq!(
            answer(&app, "GET", "/healthz", None, vec![], true)
                .await
                .map(|r| r.0),
            Some(200)
        );
    }

    /// The `_auth_token` fallback keeps the release semantics around the
    /// token scan cap.
    #[tokio::test]
    async fn body_token_fallback_around_the_scan_cap() {
        let app = secret_app();
        let reg = br#"{"node_id":"n","hostname":"h","_auth_token":"s3cret"}"#.to_vec();
        // A small body authenticates by token.
        assert_eq!(
            answer(&app, "POST", "/register", None, vec![reg.clone()], true)
                .await
                .map(|r| r.0),
            Some(200)
        );
        // Bytes after a NUL are not part of the body: a token before it
        // still admits a body far past the scan cap (read on to 32 MiB).
        let tail = vec![b'x'; TOKEN_SCAN_BYTES + 10];
        let chunks = vec![reg.clone(), vec![0], tail.clone()];
        assert_eq!(
            answer(&app, "POST", "/register", None, chunks, true)
                .await
                .map(|r| r.0),
            Some(200)
        );
        // Past 32 MiB in total it is the 413, as before.
        let chunks = vec![reg.clone(), vec![0], vec![b'x'; MAX_BODY_BYTES]];
        assert_eq!(
            answer(&app, "POST", "/register", None, chunks, true)
                .await
                .map(|r| r.0),
            Some(413)
        );
        // Without a NUL in the first 4 MiB + 1 bytes the body has at least
        // BODY_TOKEN_LIMIT characters: 401 at the cap, the rest unread.
        let mut long = reg[..reg.len() - 1].to_vec();
        long.extend_from_slice(br#","pad":""#);
        long.resize(TOKEN_SCAN_BYTES + 1, b'p');
        assert_eq!(
            answer(&app, "POST", "/register", None, vec![long], false)
                .await
                .map(|r| r.0),
            Some(401)
        );
        // Just under the character limit the token is honoured (multi-byte
        // characters: 3 bytes each, so this is more than 1 MiB of bytes).
        let mut wide = reg[..reg.len() - 1].to_vec();
        wide.extend_from_slice(br#","pad":""#);
        let room = auth::BODY_TOKEN_LIMIT - 1 - wide.len() - 2;
        wide.extend("\u{20ac}".repeat(room).as_bytes());
        wide.extend_from_slice(br#""}"#);
        assert!(wide.len() > auth::BODY_TOKEN_LIMIT);
        assert_eq!(
            answer(&app, "POST", "/register", None, vec![wide], true)
                .await
                .map(|r| r.0),
            Some(200)
        );
    }
}
