//! Request dispatch reproducing v0.9.7 `cp/http_server.hml::dispatch`.
//!
//! The release matches the *raw request target* (path plus any query
//! string) against its route table: first exact `(method, path)` routes,
//! then prefix routes, in table order. A method mismatch is a 404, not a
//! 405. Auth runs only after a route matched. The table is the release's
//! full route table; every route has a Rust handler.

use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{HeaderValue, Request, Response, StatusCode};

use crate::App;
use crate::auth::{self, Tier};
use crate::hval::Internal;

/// Bodies above this size are refused before dispatch. The release reads
/// any Content-Length; agents' register payloads are far below this.
pub const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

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

pub struct Req {
    pub method: String,
    /// Raw request target, including any query string, as the release sees it.
    pub path: String,
    pub authorization: Option<String>,
    /// The body as text (invalid UTF-8 replaced), for the JSON routes.
    pub body: String,
    /// The body bytes as received, for the inference passthrough.
    pub raw: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Handler {
    Register,
    ListNodes,
    PatchNode,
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
    prefix("*", crate::llama::LLAMA_PREFIX, Inference, Llama),
];

/// Exact routes first, then prefix routes, each in table order.
pub fn find_route(method: &str, path: &str) -> Option<&'static Route> {
    let method_match = |r: &Route| r.method == method || r.method == "*";
    ROUTES
        .iter()
        .find(|r| !r.prefix && method_match(r) && r.path == path)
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
        NodeSubresource => crate::proxies::node_subresource(app, req).await,
        Health => Ok(crate::registry::health()),
        ListServices => crate::services::list_services(app).await,
        StopService => crate::services::stop_service(app, req).await,
        Resolve => crate::services::resolve(app, req).await,
        Ready => crate::services::ready(app, req).await,
        Spawn => crate::placement::spawn(app, req).await,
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
        Llama => crate::llama::handle(app, req).await,
        GetLayout => crate::layout_api::get_layout(app).await,
        PlanLayout => crate::layout_api::plan(app, req).await,
        ApplyLayout => crate::layout_api::apply(app, req).await,
        LayoutRun => crate::layout_api::get_run(app, req),
        ListSettings => crate::settings::list_settings(app),
        GetConfig => crate::settings::get_config(app),
        UpdateSettings => crate::settings::update_settings(app, req),
        ListCapabilities => crate::models::list_capabilities(app).await,
        ListCatalog => crate::models::list_catalog(app),
        Distribute => crate::models::distribute(app, req).await,
        HfSearch => crate::hf::search(app, req).await,
        HfFiles => crate::hf::files(app, req).await,
        HfCard => crate::hf::card(app, req).await,
        HfDiscover => crate::hf::discover(app, req).await,
        PullHf => crate::hf::pull_hf(app, req).await,
        ListTransfers => crate::models::list_transfers(app).await,
        Metrics => crate::metrics::handle(app),
        Events => Ok(crate::events::handle_events(app)),
        State => crate::events::handle_state(app).await,
        CreateBench => crate::bench::create(app, req),
        ListBench => crate::bench::list(app),
        GetBench => crate::bench::get(app, req),
        Mcp => crate::mcp::handle(app, req).await,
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
    };
    result.unwrap_or_else(|Internal(error)| {
        eprintln!("[error] {} {}: {}", req.method, req.path, error);
        Reply::internal()
    })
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
    let reply = match to_bytes(request.into_body(), MAX_BODY_BYTES).await {
        Ok(bytes) => {
            // `parse_request` turns the body into a Hemlock string, which
            // ends at the first NUL byte: every route sees only the bytes
            // before it (rust-cp difference 11, matched).
            let bytes = crate::llama::c_string(&bytes);
            let req = Req {
                method,
                path,
                authorization,
                body: String::from_utf8_lossy(bytes).into_owned(),
                raw: bytes.to_vec(),
            };
            dispatch(&app, &req).await
        }
        Err(_) => Reply::json(413, r#"{"error":"request body too large or unreadable"}"#),
    };
    into_response(reply)
}

/// `write_response`: JSON content type for non-empty bodies unless the
/// handler set one, explicit length, and `connection: close`.
pub fn into_response(reply: Reply) -> Response<Body> {
    let status = StatusCode::from_u16(reply.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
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
        // The query string is part of the release match target.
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
        assert!(find_route("GET", "/?x=1").is_none());
        // The release table's 69 routes, every one served (no 501 handler).
        assert_eq!(ROUTES.len(), 69);
        for (path, _, _) in crate::dashboard::STATIC {
            assert_eq!(find_route("GET", path).unwrap().handler, Page, "{path}");
        }
    }
}
