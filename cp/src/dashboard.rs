//! Dashboard pages, static assets and `/ui/*` fragment renderers,
//! following v0.9.7 `cp/dashboard.hml` and the page/asset handlers of
//! `cp/cp.hml`.
//!
//! Pages and assets: the release serves `cp/embedded_assets.hml`, which
//! `scripts/embed_assets.sh` generates from `dashboard/*` and
//! `assets/logo.svg`; the repository files are embedded here with
//! `include_bytes!`. They are the v0.9.7 bytes except where C91 (#61, #62)
//! and C94 changed them: node pickers that offer only accepted targets
//! (`GET /ui/targets`), live panels with a `wg-refresh` trigger, and an
//! `/events` stream closed on `pagehide` (C94). Both digests are pinned in
//! the tests. No templating or bearer injection.
//!
//! Fragments: the renderers below are ports of the release's string
//! concatenation over Hemlock values ([`HValue`]): `"" + v` spelling
//! (`hjson::concat_float` for floats), `/` always dividing as `f64`, typed
//! `i32` declarations truncating, and the runtime's throws (missing field,
//! null comparison, a string method on a non-string), which make the whole
//! fragment a 500 as in the release.
//!
//! Safety deviations (rust-cp PARITY.md differences 29–31), each identical
//! to the release for ordinary values:
//! - the release interpolates some values raw (ports, pids, GPU indexes,
//!   versions, core counts): a string there is HTML-escaped ([`raw`]);
//! - values inside single-quoted JavaScript strings in `onclick`
//!   attributes are only HTML-escaped by the release, and the browser
//!   decodes `&#39;` back to `'` before running the handler, so an agent-
//!   or operator-controlled `'` breaks out of the string; here `\`, `'`
//!   and line breaks are JavaScript-escaped first ([`js`], [`js_num`]);
//! - a catalog `source_url` becomes a link only for `http(s)://` URLs
//!   (the release links any scheme, `javascript:` included).
//!
//! Fixed release defects (rust-agent/DEVIATIONS.md C55-C59): where the
//! release throws on one malformed agent or profile value and so fails the
//! whole fleet view, these renderers draw a placeholder ([`EMPTY_DASH`])
//! for a missing value and a minimal card for a node whose report still
//! cannot be drawn. Present, well-formed values render as in the release.

use crate::config::{AGENT_PREFIX, DRIFT_REFERENCE_VERSION, LEGACY_RUST_AGENT_PREFIX, VERSION};
use crate::hjson::{HValue, concat_float};
use crate::hrt::{self, Item};
use crate::http::Reply;

pub type R<T> = Result<T, String>;

// ── pages and assets ─────────────────────────────────────────────────

pub const INDEX_HTML: &[u8] = include_bytes!("../../dashboard/index.html");
pub const CATALOG_HTML: &[u8] = include_bytes!("../../dashboard/catalog.html");
pub const TRANSFERS_HTML: &[u8] = include_bytes!("../../dashboard/transfers.html");
pub const PROFILES_HTML: &[u8] = include_bytes!("../../dashboard/profiles.html");
pub const BENCH_HTML: &[u8] = include_bytes!("../../dashboard/bench.html");
pub const DEPLOY_HTML: &[u8] = include_bytes!("../../dashboard/deploy.html");
pub const SETTINGS_HTML: &[u8] = include_bytes!("../../dashboard/settings.html");
pub const STYLES_CSS: &[u8] = include_bytes!("../../dashboard/styles.css");
pub const DASHBOARD_JS: &[u8] = include_bytes!("../../dashboard/dashboard.js");
pub const LOGO_SVG: &[u8] = include_bytes!("../../assets/logo.svg");
pub const PICO_MIN_CSS: &[u8] = include_bytes!("../../dashboard/vendor/pico.min.css");
pub const HTMX_MIN_JS: &[u8] = include_bytes!("../../dashboard/vendor/htmx.min.js");
pub const ALPINE_MIN_JS: &[u8] = include_bytes!("../../dashboard/vendor/alpine.min.js");

/// `ASSET_CACHE`.
pub const ASSET_CACHE: &str = "public, max-age=60";
pub const HTML: &str = "text/html; charset=utf-8";

/// One static route: `(path, body, content type)`.
pub const STATIC: [(&str, &[u8], &str); 14] = [
    ("/", INDEX_HTML, HTML),
    ("/catalog", CATALOG_HTML, HTML),
    ("/transfers", TRANSFERS_HTML, HTML),
    ("/profiles", PROFILES_HTML, HTML),
    ("/bench", BENCH_HTML, HTML),
    ("/utilities", BENCH_HTML, HTML),
    ("/deploy", DEPLOY_HTML, HTML),
    ("/settings", SETTINGS_HTML, HTML),
    ("/assets/styles.css", STYLES_CSS, "text/css; charset=utf-8"),
    (
        "/assets/dashboard.js",
        DASHBOARD_JS,
        "application/javascript; charset=utf-8",
    ),
    ("/assets/logo.svg", LOGO_SVG, "image/svg+xml"),
    (
        "/assets/vendor/pico.min.css",
        PICO_MIN_CSS,
        "text/css; charset=utf-8",
    ),
    (
        "/assets/vendor/htmx.min.js",
        HTMX_MIN_JS,
        "application/javascript; charset=utf-8",
    ),
    (
        "/assets/vendor/alpine.min.js",
        ALPINE_MIN_JS,
        "application/javascript; charset=utf-8",
    ),
];

/// `html_response` / `handle_dashboard_css|js` / `handle_logo`.
pub fn static_page(path: &str) -> Option<Reply> {
    STATIC
        .iter()
        .find(|(p, _, _)| *p == path)
        .map(|(_, body, content_type)| {
            Reply::json(200, String::from_utf8_lossy(body).into_owned())
                .header("content-type", *content_type)
                .header("cache-control", ASSET_CACHE)
        })
}

/// A rendered fragment.
pub fn fragment(body: String) -> Reply {
    Reply::json(200, body).header("content-type", HTML)
}

// ── Hemlock value helpers ────────────────────────────────────────────

/// `v.k`: throws for a non-object or a missing member.
pub fn get<'a>(v: &'a HValue, k: &str) -> R<&'a HValue> {
    match v {
        HValue::Obj(_) => v.get(k).ok_or_else(|| format!("Object has no field '{k}'")),
        other => Err(hrt::property_error(k, hrt::type_name(other))),
    }
}

/// `v?.k` (a null member reads as absent).
pub fn opt<'a>(v: &'a HValue, k: &str) -> R<Option<&'a HValue>> {
    hrt::opt(v, k)
}

/// `v?.k` on a possibly absent receiver.
pub fn opt2<'a>(v: Option<&'a HValue>, k: &str) -> R<Option<&'a HValue>> {
    match v {
        Some(v) => opt(v, k),
        None => Ok(None),
    }
}

/// A for-in item used as a value: a rune has no properties.
pub fn value(item: &Item) -> R<&HValue> {
    match item {
        Item::Value(v) => Ok(v),
        Item::Rune(_) => Err(hrt::property_error("?", "rune")),
    }
}

/// `v.length`.
pub fn len(v: &HValue) -> R<i64> {
    match v {
        HValue::Str(s) => Ok(hrt::len(s)),
        HValue::Arr(items) => Ok(items.len() as i64),
        HValue::Obj(_) => Err("Object has no field 'length'".into()),
        other => Err(hrt::property_error("length", hrt::type_name(other))),
    }
}

/// `v[i]` for an index known to be in range of `len(v)`.
pub fn index(v: &HValue, i: usize) -> R<HValue> {
    match v {
        HValue::Arr(items) => items
            .get(i)
            .cloned()
            .ok_or_else(|| "index out of bounds".into()),
        HValue::Str(s) => s
            .chars()
            .nth(i)
            .map(|c| HValue::Str(c.to_string()))
            .ok_or_else(|| "index out of bounds".into()),
        other => Err(format!("cannot index {}", hrt::type_name(other))),
    }
}

/// `v.keys()` on an object (duplicates included, in order).
pub fn keys(v: &HValue) -> R<Vec<String>> {
    match v {
        HValue::Obj(fields) => Ok(fields.iter().map(|(k, _)| k.clone()).collect()),
        other => Err(hrt::method_error("keys", other)),
    }
}

/// `s.method(...)` receiver: a string, else the runtime's throw.
pub fn string<'a>(v: &'a HValue, method: &str) -> R<&'a str> {
    match v {
        HValue::Str(s) => Ok(s),
        other => Err(hrt::method_error(method, other)),
    }
}

/// `"" + v`.
pub fn cat(v: &HValue) -> String {
    v.concat_text()
}

/// Hemlock truthiness for `if (v)`.
pub fn truthy(v: Option<&HValue>) -> bool {
    match v {
        None | Some(HValue::Null) => false,
        Some(HValue::Bool(b)) => *b,
        Some(HValue::Int(i)) => *i != 0,
        Some(HValue::Float(f)) => *f != 0.0,
        Some(HValue::Str(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// `v == "text"`.
pub fn is(v: Option<&HValue>, text: &str) -> bool {
    matches!(v, Some(HValue::Str(s)) if s == text)
}

/// A number for arithmetic and comparisons; anything else throws.
pub fn num(v: &HValue) -> R<f64> {
    match v {
        HValue::Int(i) => Ok(*i as f64),
        HValue::Float(f) => Ok(*f),
        other => Err(format!(
            "cannot compare '{}' and 'i32'",
            hrt::type_name(other)
        )),
    }
}

/// `f64(v)`.
pub fn to_f64(v: &HValue) -> R<f64> {
    match v {
        HValue::Int(i) => Ok(*i as f64),
        HValue::Float(f) => Ok(*f),
        HValue::Bool(b) => Ok(f64::from(u8::from(*b))),
        HValue::Str(s) => crate::hval::c_number_text(s)
            .parse::<f64>()
            .map_err(|_| format!("Cannot parse '{s}' as integer")),
        _ => Err("Cannot convert type to target type".into()),
    }
}

/// `i32(v)` (and a typed `i32` declaration): truncation toward zero.
pub fn to_i32(v: &HValue) -> R<i64> {
    match v {
        HValue::Int(i) => Ok(*i),
        HValue::Float(f) => Ok(f.trunc() as i64),
        HValue::Str(s) => {
            let t = crate::hval::c_number_text(s);
            t.parse::<i64>()
                .or_else(|_| t.parse::<f64>().map(|f| f.trunc() as i64))
                .map_err(|_| format!("Cannot parse '{s}' as integer"))
        }
        HValue::Bool(b) => Ok(i64::from(*b)),
        _ => Err("Cannot convert type to target type".into()),
    }
}

/// `"" + f` for an `f64` result.
pub fn fcat(f: f64) -> String {
    concat_float(f)
}

// ── escaping ─────────────────────────────────────────────────────────

/// `esc` on text.
pub fn esc_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// `esc(v)`: null is empty, anything else `"" + v` escaped.
pub fn esc(v: Option<&HValue>) -> String {
    match v {
        None | Some(HValue::Null) => String::new(),
        Some(v) => esc_str(&cat(v)),
    }
}

/// A value the release interpolates unescaped. Numbers, booleans and null
/// print as the release prints them; text is escaped (safety deviation).
pub fn raw(v: &HValue) -> String {
    match v {
        HValue::Str(_) | HValue::Arr(_) | HValue::Obj(_) => esc_str(&cat(v)),
        other => cat(other),
    }
}

/// Text for a single-quoted JavaScript string inside an HTML attribute:
/// the release's `esc`, after JavaScript-escaping `\`, `'` and line
/// breaks (safety deviation; identical for values without them).
pub fn js_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c => out.push(c),
        }
    }
    esc_str(&out)
}

/// [`js_str`] of `"" + v` (null is empty, as `esc` makes it).
pub fn js(v: Option<&HValue>) -> String {
    match v {
        None | Some(HValue::Null) => String::new(),
        Some(v) => js_str(&cat(v)),
    }
}

/// A value the release writes raw into JavaScript code (a port or pid
/// argument): numbers, booleans and null as the release; anything else
/// as a quoted, escaped JavaScript string (safety deviation).
pub fn js_num(v: &HValue) -> String {
    match v {
        HValue::Str(_) | HValue::Arr(_) | HValue::Obj(_) => format!("'{}'", js_str(&cat(v))),
        other => cat(other),
    }
}

/// An `href` the release would write: only `http://` and `https://` URLs
/// (safety deviation; the release links any scheme).
pub fn safe_href(url: &str) -> Option<String> {
    let lower = url.trim().to_ascii_lowercase();
    (lower.starts_with("http://") || lower.starts_with("https://")).then(|| esc_str(url))
}

// ── shared formatting ────────────────────────────────────────────────

/// `fmt_mb(mb)` of a value.
pub fn fmt_mb(mb: &HValue) -> R<String> {
    Ok(fmt_mb_f(to_f64(mb)?))
}

/// `fmt_mb` of an `f64`.
pub fn fmt_mb_f(n: f64) -> String {
    if n >= 1024.0 {
        let tenths = (n * 10.0 / 1024.0).trunc() as i64;
        let whole = tenths / 10;
        let frac = tenths - whole * 10;
        return format!("{whole}.{frac} GB");
    }
    format!("{} MB", n.trunc() as i64)
}

/// `util_class(free, total)`.
pub fn util_class(free: &HValue, total: &HValue) -> R<&'static str> {
    if num(total)? <= 0.0 {
        return Ok("warn");
    }
    let pct = (to_f64(free)? / to_f64(total)?) * 100.0;
    Ok(if pct >= 50.0 {
        "ok"
    } else if pct >= 15.0 {
        "warn"
    } else {
        "err"
    })
}

/// `temp_class(t)`.
pub fn temp_class(t: Option<&HValue>) -> R<&'static str> {
    let Some(t) = t.filter(|t| **t != HValue::Null) else {
        return Ok("ok");
    };
    let t = num(t)?;
    Ok(if t < 65.0 {
        "ok"
    } else if t < 83.0 {
        "warn"
    } else {
        "err"
    })
}

const TEMP_SCALE_C: i64 = 100;

/// `render_sparkline(values, total, kind)`.
pub fn sparkline(values: &HValue, total: &HValue, kind: &str) -> R<String> {
    if *values == HValue::Null || len(values)? < 2 {
        return Ok(format!(
            "<div class=\"spark-wrap\"><svg class=\"spark spark-{kind}\" viewBox=\"0 0 200 24\" preserveAspectRatio=\"none\"><line class=\"axis\" x1=\"0\" y1=\"23.5\" x2=\"200\" y2=\"23.5\"/></svg></div>"
        ));
    }
    let (w, h) = (200_i64, 24_i64);
    let n = len(values)?;
    let mut denom = to_f64(total)?;
    if denom <= 0.0 {
        denom = 1.0;
    }
    let mut path = String::new();
    for i in 0..n {
        let x = (i as f64 * (w - 2) as f64) / (n - 1) as f64 + 1.0;
        let v = to_f64(&index(values, i as usize)?)?;
        let frac = (v / denom).clamp(0.0, 1.0);
        let y = h as f64 - (frac * (h - 2) as f64) - 1.0;
        let (xi, yi) = (x.trunc() as i64, y.trunc() as i64);
        if i == 0 {
            path = format!("M{xi},{yi}");
        } else {
            path.push_str(&format!(" L{xi},{yi}"));
        }
    }
    let area = format!("{path} L{},{} L1,{} Z", w - 1, h - 1, h - 1);
    Ok(format!(
        "<div class=\"spark-wrap\"><svg class=\"spark spark-{kind}\" viewBox=\"0 0 {w} {h}\" preserveAspectRatio=\"none\"><line class=\"axis\" x1=\"0\" y1=\"{h}\" x2=\"{w}\" y2=\"{h}\"/><path class=\"area\" d=\"{area}\"/><path class=\"line\" d=\"{path}\"/></svg></div>"
    ))
}

/// `a.join(sep)`.
pub fn join(v: &HValue, sep: &str) -> R<String> {
    match v {
        HValue::Arr(items) => Ok(items.iter().map(cat).collect::<Vec<_>>().join(sep)),
        other => Err(hrt::method_error("join", other)),
    }
}

/// The `GPU 0,1` device label built from a service's `gpus`.
fn gpu_label(gused: &HValue) -> R<String> {
    let mut label = "GPU".to_owned();
    let n = len(gused)?;
    if n > 0 {
        label = "GPU ".to_owned();
        for gi in 0..n {
            if gi > 0 {
                label.push(',');
            }
            label.push_str(&raw(&index(gused, gi as usize)?));
        }
    }
    Ok(label)
}

/// The basename of a model path (`split("/")`, last non-empty part).
fn basename(mp: &HValue) -> R<String> {
    let text = string(mp, "split")?;
    match text.rsplit('/').next() {
        Some(tail) if !tail.is_empty() => Ok(tail.to_owned()),
        _ => Ok(text.to_owned()),
    }
}

const EMPTY_DASH: &str = "<span class=\"empty\">—</span>";

/// A value that is present and not null.
fn present(v: Option<&HValue>) -> Option<&HValue> {
    v.filter(|v| **v != HValue::Null)
}

/// `{prefix8(id)}…`, or a placeholder for an id the release could not
/// shorten (missing, null or not a string; C56/C57).
fn short_id(id: Option<&HValue>) -> String {
    match present(id) {
        Some(HValue::Str(s)) => format!("{}…", esc_str(&hrt::substr(s, 0, 8))),
        Some(other) => format!("{}…", esc_str(&hrt::substr(&cat(other), 0, 8))),
        None => EMPTY_DASH.to_owned(),
    }
}

/// The model basename cell: a placeholder when `model_path` is missing or
/// not a path the release could split (C56/C57).
fn model_name(mp: Option<&HValue>) -> String {
    match present(mp).map(basename) {
        Some(Ok(name)) => format!("<code>{}</code>", esc_str(&name)),
        _ => EMPTY_DASH.to_owned(),
    }
}

// ── /ui/stats ────────────────────────────────────────────────────────

/// `compute_stats()` result; the `i64`-typed sums are already truncated.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Stats {
    pub nodes: i64,
    pub nodes_live: i64,
    pub total_gpus: i64,
    pub vram_free_mb: i64,
    pub vram_total_mb: i64,
    pub catalog_models: i64,
    pub catalog_total_mb: i64,
    pub services_running: i64,
}

/// `render_stats(stats)`.
pub fn render_stats(s: &Stats) -> String {
    let mut vram_pct = 0;
    if s.vram_total_mb > 0 {
        vram_pct = ((s.vram_free_mb as f64 * 100.0) / s.vram_total_mb as f64).trunc() as i64;
    }
    format!(
        "<div class=\"stats\"><div class=\"stat\"><p class=\"stat-label\">nodes live</p><p class=\"stat-value\">{}<span class=\"unit\">/ {}</span></p></div><div class=\"stat\"><p class=\"stat-label\">GPUs</p><p class=\"stat-value\">{}</p></div><div class=\"stat\"><p class=\"stat-label\">VRAM free</p><p class=\"stat-value\">{}<span class=\"unit\">{}%</span></p></div><div class=\"stat\"><p class=\"stat-label\">catalog</p><p class=\"stat-value\">{}<span class=\"unit\">{}</span></p></div><div class=\"stat\"><p class=\"stat-label\">services</p><p class=\"stat-value\">{}</p></div></div>",
        s.nodes_live,
        s.nodes,
        s.total_gpus,
        fmt_mb_f(s.vram_free_mb as f64),
        vram_pct,
        s.catalog_models,
        fmt_mb_f(s.catalog_total_mb as f64),
        s.services_running,
    )
}

/// A JSON number that is finite (not a string, bool, null or overflowed
/// float).
pub fn is_finite_number(v: &HValue) -> bool {
    match v {
        HValue::Int(_) => true,
        HValue::Float(f) => f.is_finite(),
        _ => false,
    }
}

/// `total = total + v` into an `i64`-typed variable.
pub fn add_i64(total: i64, v: &HValue) -> R<i64> {
    match v {
        HValue::Int(i) => Ok(total.wrapping_add(*i)),
        HValue::Float(f) => Ok((total as f64 + f).trunc() as i64),
        other => Err(format!("cannot add 'i64' and '{}'", hrt::type_name(other))),
    }
}

// ── /ui/nodes ────────────────────────────────────────────────────────

/// One `nodes_for_dashboard` entry.
#[derive(Debug, Clone)]
pub struct DashNode {
    pub node_id: HValue,
    pub hostname: HValue,
    pub role: HValue,
    pub hardware: HValue,
    pub age_seconds: HValue,
    /// `row?.state ?? "active"`.
    pub state: HValue,
    pub runtime: HValue,
    pub auto_restart: Option<bool>,
    pub agent_version: HValue,
    pub reservations: Vec<HValue>,
}

/// Per-node sample series (`samples_for_dashboard`).
#[derive(Debug, Clone)]
pub struct Samples {
    pub gpu: Vec<(String, HValue)>,
    pub gpu_power: Vec<(String, HValue)>,
    pub gpu_temp: Vec<(String, HValue)>,
    pub ram: HValue,
    pub cpu_temp: HValue,
    pub disk: Vec<(String, HValue)>,
}

impl Default for Samples {
    fn default() -> Self {
        Samples {
            gpu: Vec::new(),
            gpu_power: Vec::new(),
            gpu_temp: Vec::new(),
            ram: HValue::Arr(Vec::new()),
            cpu_temp: HValue::Arr(Vec::new()),
            disk: Vec::new(),
        }
    }
}

fn series<'a>(map: &'a [(String, HValue)], key: &str) -> &'a HValue {
    map.iter()
        .find(|(k, _)| k == key)
        .map_or(&HValue::Null, |(_, v)| v)
}

/// One `node_unmanaged_procs` row as `unmanaged_by_node` builds it.
#[derive(Debug, Clone)]
pub struct Unmanaged {
    pub pid: HValue,
    pub process_name: HValue,
    pub vram_mb: HValue,
    pub owner_name: HValue,
    pub owner_uid: HValue,
    pub ports: HValue,
    pub cmdline: HValue,
}

/// `{ gpu_index_str → [proc] }` in first-seen order.
pub type UnmanagedByGpu = Vec<(String, Vec<Unmanaged>)>;

/// What `render_nodes` reads for one node.
pub struct NodeView<'a> {
    pub node: &'a DashNode,
    pub samples: &'a Samples,
    pub unmanaged: Option<&'a UnmanagedByGpu>,
    pub services: Option<&'a [HValue]>,
}

fn node_card(v: &NodeView<'_>, stale_seconds: i64) -> R<String> {
    let n = v.node;
    let stale = num(&n.age_seconds)? > stale_seconds as f64;
    let age_class = if stale {
        "node-card-age stale"
    } else {
        "node-card-age"
    };
    let hw = if n.hardware == HValue::Null {
        HValue::Obj(Vec::new())
    } else {
        n.hardware.clone()
    };
    let state = &n.state;
    let state_class = if is(Some(state), "draining") {
        "badge-state-draining"
    } else if is(Some(state), "disabled") {
        "badge-state-disabled"
    } else {
        "badge-state-active"
    };
    let id_js = js(Some(&n.node_id));
    let (ar_badge, ar_btn) = match n.auto_restart {
        Some(true) => (
            "<span class=\"badge badge-state-active\" title=\"dead services are respawned automatically\">⟳ auto</span>".to_owned(),
            format!("<button class=\"row-action\" onclick=\"toggleAutoRestart('{id_js}',false)\" title=\"stop auto-restarting this node's services\">disable auto-restart</button>"),
        ),
        Some(false) => (
            "<span class=\"badge badge-state-disabled\" title=\"dead services are NOT respawned\">⟳ manual</span>".to_owned(),
            format!("<button class=\"row-action\" onclick=\"toggleAutoRestart('{id_js}',true)\" title=\"respawn this node's services automatically on crash/reboot\">enable auto-restart</button>"),
        ),
        None => (String::new(), String::new()),
    };
    let mut runtime_line = String::new();
    if let Some(lv) = opt(&n.runtime, "llama_server")? {
        let version = opt(lv, "version")?
            .cloned()
            .unwrap_or(HValue::Str("?".into()));
        let hash = opt(lv, "build_hash")?
            .cloned()
            .unwrap_or(HValue::Str("?".into()));
        runtime_line = format!(
            "<span class=\"id\">llama-server {} <span class=\"meta\">({})</span></span>",
            esc(Some(&version)),
            esc(Some(&hash))
        );
    }
    let av = &n.agent_version;
    let (agent_line, drift_badge) = if *av == HValue::Null {
        (
            "<span class=\"id\">agent <span class=\"meta\">— update to report version</span></span>".to_owned(),
            "<span class=\"badge badge-state-draining\" title=\"this node runs an agent too old to report its version — roll the latest agent\">agent: update</span>".to_owned(),
        )
    } else {
        let line = format!("<span class=\"id\">agent {}</span>", esc(Some(av)));
        let reference = drift_reference(av);
        let drift = if is(Some(av), &reference) {
            String::new()
        } else {
            format!(
                "<span class=\"badge badge-state-draining\" title=\"agent {} ≠ control plane {} — version drift\">drift: agent {}</span>",
                esc(Some(av)),
                esc_str(&reference),
                esc(Some(av))
            )
        };
        (line, drift)
    };
    let res_badge = if n.reservations.is_empty() {
        String::new()
    } else if n.reservations.len() == 1 {
        let owner = opt(&n.reservations[0], "owner").ok().flatten();
        let reason = opt(&n.reservations[0], "reason").ok().flatten();
        let title = match reason {
            Some(r) => format!("reserved by {}: {}", esc(owner), esc(Some(r))),
            None => format!("reserved by {}", esc(owner)),
        };
        format!(
            "<span class=\"badge badge-state-draining\" title=\"{title}\">reserved · {}</span>",
            esc(owner)
        )
    } else {
        format!(
            "<span class=\"badge badge-state-draining\" title=\"{} active reservations\">reserved ({})</span>",
            n.reservations.len(),
            n.reservations.len()
        )
    };
    let mut html = format!(
        "<details class=\"node-card\" open data-detail-key=\"node-{}\"><summary class=\"node-card-head\"><span class=\"node-card-chevron\">›</span><div class=\"node-card-id\"><strong>{}</strong><span class=\"id\">{} · {}</span>{runtime_line}{agent_line}</div><div class=\"node-card-status\"><span class=\"badge {state_class}\">{}</span>{res_badge}{ar_badge}{drift_badge}<span class=\"{age_class}\">{}s ago</span></div></summary><div class=\"node-card-hw\">",
        esc(Some(&n.node_id)),
        esc(Some(&n.node_id)),
        esc(Some(&n.hostname)),
        esc(Some(&n.role)),
        esc(Some(state)),
        raw(&n.age_seconds),
    );

    let bundle = v.samples;
    let cpu_cores = opt(&hw, "cpu_cores")?;
    if let Some(cores) = cpu_cores {
        let plural =
            if matches!(cores, HValue::Int(1)) || matches!(cores, HValue::Float(f) if *f == 1.0) {
                ""
            } else {
                "s"
            };
        html.push_str(&format!(
            "<div class=\"hw-row hw-row-cpu\"><span class=\"hw-name\">CPU</span><span class=\"hw-fill\">{} core{plural}</span></div>",
            raw(cores)
        ));
        if let Some(cpu_temp) = opt(&hw, "cpu_temp_c")? {
            let mut pct = (to_f64(cpu_temp)? / TEMP_SCALE_C as f64) * 100.0;
            if pct > 100.0 {
                pct = 100.0;
            }
            let kind = temp_class(Some(cpu_temp))?;
            html.push_str(&format!(
                "<div class=\"hw-row hw-row-sub\"><span class=\"hw-name\">↳ temp</span><div class=\"gpu-bar\"><div class=\"bar-{kind}\" style=\"width: {}%;\"></div></div><span class=\"gpu-mem\">{} °C</span></div>",
                fcat(pct),
                raw(cpu_temp)
            ));
            html.push_str(&sparkline(
                &bundle.cpu_temp,
                &HValue::Int(TEMP_SCALE_C),
                kind,
            )?);
        }
    }

    let ram_total = opt(&hw, "ram_total_mb")?;
    let ram_free = opt(&hw, "ram_free_mb")?;
    if let Some(total) = ram_total
        && num(total)? > 0.0
    {
        let mut pct = 0.0;
        if let Some(free) = ram_free {
            pct = (to_f64(free)? / to_f64(total)?) * 100.0;
        }
        let free = ram_free.unwrap_or(&HValue::Null);
        let kind = util_class(free, total)?;
        html.push_str(&format!(
            "<div class=\"hw-row\"><span class=\"hw-name\">RAM</span><div class=\"gpu-bar\"><div class=\"bar-{kind}\" style=\"width: {}%;\"></div></div><span class=\"gpu-mem\">{} /<br>{}</span></div>",
            fcat(pct),
            fmt_mb(free)?,
            fmt_mb(total)?
        ));
        html.push_str(&sparkline(&bundle.ram, total, kind)?);
    }

    let empty = HValue::Arr(Vec::new());
    let gpus = opt(&hw, "gpus")?.unwrap_or(&empty);
    let gpu_items = hrt::for_in(gpus)?;
    for item in &gpu_items {
        let g = value(item)?;
        let free = get(g, "free_mb")?;
        let total = get(g, "total_mb")?;
        let pct = (to_f64(free)? / to_f64(total)?) * 100.0;
        let kind = util_class(free, total)?;
        let key = cat(get(g, "index")?);
        let series_vals = series(&bundle.gpu, &key);
        html.push_str(&format!(
            "<div class=\"hw-row\"><span class=\"hw-name\">GPU {} <span class=\"meta\">{}</span></span><div class=\"gpu-bar\"><div class=\"bar-{kind}\" style=\"width: {}%;\"></div></div><span class=\"gpu-mem\">{} /<br>{}</span></div>",
            raw(get(g, "index")?),
            // A GPU without `name` draws an empty name (C56).
            esc(g.get("name")),
            fcat(pct),
            fmt_mb(free)?,
            fmt_mb(total)?
        ));
        html.push_str(&sparkline(series_vals, total, kind)?);
        if let (Some(draw), Some(limit)) = (opt(g, "power_draw_w")?, opt(g, "power_limit_w")?)
            && num(limit)? > 0.0
        {
            let mut pct = (num(draw)? / num(limit)?) * 100.0;
            if pct > 100.0 {
                pct = 100.0;
            }
            let headroom = (num(limit)? - num(draw)?).trunc() as i64;
            let limit_i = to_i32(limit)?;
            let kind = util_class(&HValue::Int(headroom), &HValue::Int(limit_i))?;
            html.push_str(&format!(
                "<div class=\"hw-row hw-row-sub\"><span class=\"hw-name\">↳ power</span><div class=\"gpu-bar\"><div class=\"bar-{kind}\" style=\"width: {}%;\"></div></div><span class=\"gpu-mem\">{} W /<br>{} W</span></div>",
                fcat(pct),
                to_i32(draw)?,
                limit_i
            ));
            html.push_str(&sparkline(
                series(&bundle.gpu_power, &key),
                &HValue::Int(limit_i),
                kind,
            )?);
        }
        if let Some(temp) = opt(g, "temp_c")? {
            let mut pct = (to_f64(temp)? / TEMP_SCALE_C as f64) * 100.0;
            if pct > 100.0 {
                pct = 100.0;
            }
            let kind = temp_class(Some(temp))?;
            html.push_str(&format!(
                "<div class=\"hw-row hw-row-sub\"><span class=\"hw-name\">↳ temp</span><div class=\"gpu-bar\"><div class=\"bar-{kind}\" style=\"width: {}%;\"></div></div><span class=\"gpu-mem\">{} °C</span></div>",
                fcat(pct),
                raw(temp)
            ));
            html.push_str(&sparkline(
                series(&bundle.gpu_temp, &key),
                &HValue::Int(TEMP_SCALE_C),
                kind,
            )?);
        }
    }

    let disks = opt(&hw, "disks")?.unwrap_or(&empty);
    let disk_items = hrt::for_in(disks)?;
    for item in &disk_items {
        let d = value(item)?;
        // A disk without `role` is drawn as a scan dir (C56).
        let role_badge = if is(d.get("role"), "canonical") {
            " <span class=\"badge badge-canonical\">canonical</span>"
        } else {
            " <span class=\"badge badge-scan\">scan</span>"
        };
        let free = get(d, "free_mb")?;
        let total = get(d, "total_mb")?;
        let kind = util_class(free, total)?;
        let mut pct = 0.0;
        if num(total)? > 0.0 {
            pct = (to_f64(free)? / to_f64(total)?) * 100.0;
        }
        let path = get(d, "path")?;
        html.push_str(&format!(
            "<div class=\"hw-row\"><span class=\"hw-name\">disk {role_badge} <code class=\"meta\">{}</code></span><div class=\"gpu-bar\"><div class=\"bar-{kind}\" style=\"width: {}%;\"></div></div><span class=\"gpu-mem\">{} /<br>{}</span></div>",
            esc(Some(path)),
            fcat(pct),
            fmt_mb(free)?,
            fmt_mb(total)?
        ));
        html.push_str(&sparkline(series(&bundle.disk, &cat(path)), total, kind)?);
    }

    if cpu_cores.is_none() && ram_total.is_none() && len(gpus)? == 0 && len(disks)? == 0 {
        html.push_str("<span class=\"empty\">—</span>");
    }
    html.push_str("</div>");

    let no_services: &[HValue] = &[];
    let node_svcs = v.services.unwrap_or(no_services);
    let mut um_flat: Vec<(i64, &Unmanaged)> = Vec::new();
    if let Some(groups) = v.unmanaged {
        for (key, procs) in groups {
            let gidx = to_i32(&HValue::Str(key.clone()))?;
            for u in procs {
                um_flat.push((gidx, u));
            }
        }
    }
    if !n.reservations.is_empty() || !node_svcs.is_empty() || !um_flat.is_empty() {
        html.push_str("<div class=\"node-card-procs\">");
        if !n.reservations.is_empty() {
            html.push_str("<div class=\"proc-head\">reservations</div>");
            for r in &n.reservations {
                html.push_str(&node_reservation(r));
            }
        }
        if !node_svcs.is_empty() {
            html.push_str("<div class=\"proc-head\">services</div>");
            for s in node_svcs {
                html.push_str(&node_service(s, &n.node_id));
            }
        }
        if !um_flat.is_empty() {
            html.push_str("<div class=\"proc-head\">unmanaged</div>");
            for (gidx, u) in um_flat {
                html.push_str(&unmanaged_proc(gidx, u, &n.node_id)?);
            }
        }
        html.push_str("</div>");
    }
    html.push_str(&format!(
        "<div class=\"node-card-actions\"><button class=\"row-action\" onclick=\"editNode('{id_js}','{}')\">options</button>{ar_btn}</div></details>\n",
        js(Some(state))
    ));
    Ok(html)
}

/// One active reservation row in a node card.
fn node_reservation(r: &HValue) -> String {
    let field = |k: &str| opt(r, k).ok().flatten();
    let id = field("id");
    let owner = field("owner");
    let reason = field("reason");
    let job_id = field("job_id");
    let rem = field("remaining_seconds");
    let scope = match field("gpus") {
        Some(gpus @ HValue::Arr(_)) => gpu_label(gpus).unwrap_or_else(|_| "GPU".to_owned()),
        _ => "whole node".to_owned(),
    };
    let mut detail = String::new();
    if let Some(reason) = reason {
        detail.push_str(&format!(
            " <span class=\"meta\">{}</span>",
            esc(Some(reason))
        ));
    }
    if let Some(job) = job_id {
        detail.push_str(&format!(" <code class=\"meta\">{}</code>", esc(Some(job))));
    }
    let ttl_html = match rem {
        Some(v) => format!("<span class=\"meta\">{}s left</span>", raw(v)),
        None => String::new(),
    };
    format!(
        "<div class=\"proc-row\"><span class=\"badge badge-state-draining\">{}</span><strong class=\"proc-name\">{}</strong>{detail}{ttl_html}<span class=\"proc-actions\"><button class=\"row-action row-action-danger\" onclick=\"releaseReservation('{}')\">release</button></span></div>",
        esc_str(&scope),
        esc(owner),
        js(id),
    )
}

/// One listed service in a node card. Never fails (C56/C57): a missing
/// `id`, `profile`, `port` or `model_path`, or a value of the wrong type
/// there, is drawn as a placeholder; present, well-formed values render as
/// in the release.
fn node_service(s: &HValue, node_id: &HValue) -> String {
    let field = |k: &str| opt(s, k).ok().flatten();
    let (mut alive_cls, mut alive_txt) = ("alive-no", "dead");
    if truthy(field("alive")) {
        (alive_cls, alive_txt) = ("alive-yes", "live");
    } else if is(field("state"), "failed") {
        alive_txt = "failed";
    }
    let empty_text = HValue::Str(String::new());
    let dev = field("device").unwrap_or(&empty_text);
    let dev_badge = if is(Some(dev), "gpu") {
        let none = HValue::Arr(Vec::new());
        let gused = field("gpus").unwrap_or(&none);
        format!(
            "<span class=\"badge badge-state-active\">{}</span>",
            gpu_label(gused).unwrap_or_else(|_| "GPU".to_owned())
        )
    } else if is(Some(dev), "cpu") {
        "<span class=\"badge\">CPU</span>".to_owned()
    } else {
        String::new()
    };
    let mp = field("model_path").unwrap_or(&empty_text);
    let model = match basename(mp) {
        Ok(model) => esc_str(&model),
        Err(_) => EMPTY_DASH.to_owned(),
    };
    let id = s.get("id");
    let profile = present(s.get("profile"));
    let sid = js(id);
    let prof = js(profile);
    let nid = js(Some(node_id));
    let port = s.get("port");
    let host = field("agent_host").cloned().unwrap_or(empty_text.clone());
    let binary = field("binary")
        .cloned()
        .unwrap_or(HValue::Str("llama-server".into()));
    let connect_js = format!(
        "event.preventDefault();event.stopPropagation();showConnect('{sid}','{prof}','{nid}','{}',{},'{}')",
        js(Some(&host)),
        js_num(port.unwrap_or(&HValue::Null)),
        js(Some(&binary))
    );
    let pid = field("pid").cloned().unwrap_or(HValue::Int(0));
    let started = field("started_at")
        .cloned()
        .unwrap_or(HValue::Str("—".into()));
    let device_cell = if dev_badge.is_empty() {
        "<span class=\"meta\">—</span>".to_owned()
    } else {
        dev_badge.clone()
    };
    let name = profile.map_or_else(|| EMPTY_DASH.to_owned(), |p| esc(Some(p)));
    let port_text = port.map_or_else(|| "—".to_owned(), |p| format!(":{}", raw(p)));
    let id_text = short_id(id);
    let mp_text = match mp {
        HValue::Str(_) => esc(Some(mp)),
        _ => EMPTY_DASH.to_owned(),
    };
    format!(
        "<details class=\"proc-item\"><summary class=\"proc-summary\"><span class=\"proc-dot {alive_cls}\">●</span><strong class=\"proc-name\">{name}</strong>{dev_badge}<code class=\"proc-port\">{port_text}</code><code class=\"proc-model\">{model}</code><button class=\"row-action proc-connect\" onclick=\"{connect_js}\">connect</button><span class=\"proc-chevron\">›</span></summary><div class=\"detail-grid\"><div><span class=\"dk\">id</span><code>{id_text}</code></div><div><span class=\"dk\">pid</span><code>{}</code></div><div><span class=\"dk\">device</span>{device_cell}</div><div><span class=\"dk\">port</span><code>{port_text}</code></div><div><span class=\"dk\">state</span><span class=\"{alive_cls}\">{alive_txt}</span></div><div><span class=\"dk\">started</span><span class=\"meta\">{}</span></div><div class=\"detail-wide\"><span class=\"dk\">model</span><code>{mp_text}</code></div><div class=\"detail-wide svc-actions\"><button class=\"row-action\" onclick=\"showServiceLog('{sid}','{prof}','{nid}')\">logs</button><button class=\"row-action row-action-danger\" onclick=\"stopService('{sid}','{prof}','{nid}')\">stop</button></div></div></details>",
        raw(&pid),
        esc(Some(&started)),
    )
}

fn unmanaged_proc(gidx: i64, u: &Unmanaged, node_id: &HValue) -> R<String> {
    let q = HValue::Str("?".into());
    let owner = if u.owner_name == HValue::Null {
        &q
    } else {
        &u.owner_name
    };
    let pname = if u.process_name == HValue::Null {
        &q
    } else {
        &u.process_name
    };
    let gpu_badge = if gidx >= 0 {
        format!("<span class=\"badge badge-state-active\">GPU {gidx}</span>")
    } else {
        String::new()
    };
    let mut port_str = String::new();
    let n_ports = len(&u.ports)?;
    for pi in 0..n_ports {
        if pi > 0 {
            port_str.push_str(", ");
        }
        port_str.push(':');
        port_str.push_str(&cat(&index(&u.ports, pi as usize)?));
    }
    let port_badge = if port_str.is_empty() {
        String::new()
    } else {
        format!("<code class=\"proc-port\">{}</code>", esc_str(&port_str))
    };
    let vram = fmt_mb(&u.vram_mb)?;
    let gpu_cell = if gpu_badge.is_empty() {
        "<span class=\"meta\">—</span>".to_owned()
    } else {
        gpu_badge.clone()
    };
    let port_cell = if port_str.is_empty() {
        "—".to_owned()
    } else {
        esc_str(&port_str)
    };
    let uid = if u.owner_uid != HValue::Null && num(&u.owner_uid)? >= 0.0 {
        format!(" <span class=\"meta\">(uid {})</span>", raw(&u.owner_uid))
    } else {
        String::new()
    };
    let has_cmdline = u.cmdline != HValue::Null && !is(Some(&u.cmdline), "");
    let cmdline_cell = if has_cmdline {
        esc(Some(&u.cmdline))
    } else {
        "—".to_owned()
    };
    let adopt = if hrt::find(string(pname, "find")?, "llama-server") >= 0 && has_cmdline {
        format!(
            "<button class=\"row-action\" onclick=\"adoptUnmanaged(this)\" data-node=\"{}\" data-cmdline=\"{}\">adopt as profile</button>",
            esc(Some(node_id)),
            esc(Some(&u.cmdline))
        )
    } else {
        String::new()
    };
    Ok(format!(
        "<details class=\"proc-item proc-unmanaged\"><summary class=\"proc-summary\"><span class=\"proc-tag\">unmanaged</span><strong class=\"proc-name\">{}</strong>{gpu_badge}{port_badge}<span class=\"meta proc-model\">{} · {vram}</span><span class=\"proc-chevron\">›</span></summary><div class=\"detail-grid\"><div><span class=\"dk\">gpu</span>{gpu_cell}</div><div><span class=\"dk\">port</span><code>{port_cell}</code></div><div><span class=\"dk\">pid</span><code>{}</code></div><div><span class=\"dk\">owner</span>{}{uid}</div><div><span class=\"dk\">vram</span>{vram}</div><div class=\"detail-wide\"><span class=\"dk\">cmdline</span><code>{cmdline_cell}</code></div><div class=\"detail-wide svc-actions\">{adopt}<button class=\"row-action row-action-danger\" onclick=\"killUnmanaged('{}',{})\">kill</button></div></div></details>",
        esc(Some(pname)),
        esc(Some(owner)),
        raw(&u.pid),
        esc(Some(owner)),
        js(Some(node_id)),
        js_num(&u.pid),
    ))
}

/// `render_nodes(...)`.
pub fn render_nodes(views: &[NodeView<'_>], stale_seconds: i64) -> R<String> {
    if views.is_empty() {
        return Ok("<p class=\"empty\">No nodes registered.</p>".into());
    }
    let mut html = "<div class=\"node-cards\">\n".to_owned();
    for v in views {
        // One node's unreadable report never fails the fleet view (C56).
        let card = node_card(v, stale_seconds).unwrap_or_else(|_| unreadable_card(v.node));
        html.push_str(&card);
    }
    html.push_str("</div>");
    Ok(html)
}

/// The card of a node whose report `node_card` cannot draw (for example a
/// GPU without `free_mb`): its identity, a notice and the options button.
fn unreadable_card(n: &DashNode) -> String {
    let id_js = js(Some(&n.node_id));
    format!(
        "<details class=\"node-card\" open data-detail-key=\"node-{}\"><summary class=\"node-card-head\"><span class=\"node-card-chevron\">›</span><div class=\"node-card-id\"><strong>{}</strong><span class=\"id\">{} · {}</span></div><div class=\"node-card-status\"><span class=\"badge badge-state-draining\">unreadable report</span></div></summary><div class=\"node-card-hw\"><span class=\"empty\">— this node's hardware or service report could not be drawn</span></div><div class=\"node-card-actions\"><button class=\"row-action\" onclick=\"editNode('{id_js}','{}')\">options</button></div></details>\n",
        esc(Some(&n.node_id)),
        esc(Some(&n.node_id)),
        esc(Some(&n.hostname)),
        esc(Some(&n.role)),
        js(Some(&n.state)),
    )
}

// ── /ui/catalog ──────────────────────────────────────────────────────

/// The distribute/pull control shared by the catalog and missing rows.
fn pull_control(prefix: &str, alias: &HValue, options: &str, extra: &str, label: &str) -> String {
    let id_safe = esc(Some(alias)).replace('.', "-");
    let id_js = js(Some(alias)).replace('.', "-");
    format!(
        "<div class=\"distribute-row\"><select id=\"{prefix}-{id_safe}\">{options}</select><button class=\"secondary\" onclick=\"let s=document.getElementById('{prefix}-{id_js}');if(!s.value){{return;}}fetch('/models/distribute',{{method:'POST',headers:{{'content-type':'application/json'}},body:JSON.stringify({{alias:'{}',target_node:s.value{extra}}})}}).then(r=>r.json()).then(d=>alert(d.error?('error: '+d.error):('queued '+d.transfer_id+' on '+d.target_node)));\">{label}</button></div>",
        js(Some(alias))
    )
}

/// `render_catalog(catalog_data, all_nodes)`; `all_nodes` are node ids.
pub fn render_catalog(catalog: &HValue, all_nodes: &[HValue]) -> R<String> {
    let entries = hrt::for_in(catalog)?;
    if len(catalog)? == 0 {
        return Ok("<p class=\"empty\">No models in any node's catalog. Set <code>WITCHGRID_MODEL_DIR</code> on an agent and restart it.</p>".into());
    }
    let mut html = "<table>\n<thead><tr><th>alias</th><th>size</th><th>arch</th><th>on nodes</th><th>source</th><th>distribute</th></tr></thead>\n<tbody>\n".to_owned();
    for item in &entries {
        let e = value(item)?;
        let mut name_subline = String::new();
        if let Some(name) = opt(e, "general_name")?
            && len(name)? > 0
        {
            name_subline = format!("<br><span class=\"id\">{}</span>", esc(Some(name)));
        }
        let mut nodes_html = String::new();
        let mut on_set: Vec<String> = Vec::new();
        for on in hrt::for_in(get(e, "on_nodes")?)? {
            let on = value(&on)?;
            let node = get(on, "node_id")?;
            on_set.push(cat(node));
            nodes_html.push_str(&format!(
                "<div class=\"catalog-node\"><strong>{}</strong> <code class=\"meta\">{}</code></div>",
                esc(Some(node)),
                esc(Some(get(on, "path")?))
            ));
        }
        let mut source_html = EMPTY_DASH.to_owned();
        if let Some(url) = opt(e, "source_url")?
            && len(url)? > 0
            && let Some(href) = safe_href(&cat(url))
        {
            source_html = format!("<a href=\"{href}\" target=\"_blank\">link</a>");
        }
        let alias = get(e, "alias")?;
        let candidates: Vec<&HValue> = all_nodes
            .iter()
            .filter(|n| !on_set.contains(&cat(n)))
            .collect();
        let mut dist_html = EMPTY_DASH.to_owned();
        if !candidates.is_empty() {
            let mut opts = "<option value=\"\">target node…</option>".to_owned();
            for c in candidates {
                opts.push_str(&format!(
                    "<option value=\"{}\">{}</option>",
                    esc(Some(c)),
                    esc(Some(c))
                ));
            }
            dist_html = pull_control("tgt", alias, &opts, "", "pull");
        }
        html.push_str(&format!(
            "<tr><td><code>{}</code>{name_subline}</td><td>{}</td><td>{}</td><td>{nodes_html}</td><td>{source_html}</td><td>{dist_html}</td></tr>\n",
            esc(Some(alias)),
            fmt_mb(get(e, "size_mb")?)?,
            esc(Some(get(e, "architecture")?)),
        ));
    }
    html.push_str("</tbody></table>");
    Ok(html)
}

// ── /ui/transfers ────────────────────────────────────────────────────

/// The bytes cell of a transfer: `done / total (pct%)`, `done`, or a
/// placeholder when neither size is a positive number.
fn transfer_bytes(t: &HValue) -> R<String> {
    let total = t.get("bytes_total");
    let done = t.get("bytes_downloaded");
    if let Some(total) = total
        && num(total)? > 0.0
    {
        let done = done.ok_or("Object has no field 'bytes_downloaded'")?;
        let pct = (to_f64(done)? / to_f64(total)?) * 100.0;
        return Ok(format!(
            "{} / {} <span class=\"meta\">({}%)</span>",
            fmt_mb_f(num(done)? / 1_048_576.0),
            fmt_mb_f(num(total)? / 1_048_576.0),
            pct.trunc() as i64
        ));
    }
    if let Some(done) = done
        && num(done)? > 0.0
    {
        return Ok(fmt_mb_f(num(done)? / 1_048_576.0));
    }
    Ok(EMPTY_DASH.to_owned())
}

/// One `render_transfers` row, or `None` for an entry that is not an
/// object (a character of a string listing).
///
/// Never fails (C59): the release throws on a transfer without
/// `source_kind`, `status`, `bytes_total` or `bytes_downloaded`; here a
/// missing kind is the unknown-source `?`, a missing status a placeholder,
/// and sizes that are missing or not numbers the empty bytes cell.
fn transfer_row(t: &HValue) -> Option<String> {
    if !matches!(t, HValue::Obj(_)) {
        return None;
    }
    let empty = HValue::Str(String::new());
    let text = |k: &str| opt(t, k).ok().flatten().unwrap_or(&empty);
    let kind = t.get("source_kind");
    let mut source_label = "?".to_owned();
    if is(kind, "peer") {
        source_label = format!(
            "<span class=\"badge badge-scan\">peer</span> <code class=\"meta\">{}</code>",
            esc(Some(text("source_url")))
        );
    } else if is(kind, "huggingface") {
        source_label = format!(
            "<span class=\"badge badge-canonical\">HF</span> <code>{}</code> <span class=\"meta\">/</span> <code>{}</code>",
            esc(Some(text("hf_repo"))),
            esc(Some(text("hf_file")))
        );
    }
    let status = t.get("status");
    let status_class = if is(status, "error") {
        "alive-no"
    } else if is(status, "downloading") || is(status, "queued") {
        ""
    } else {
        "alive-yes"
    };
    let mut status_html = match status {
        Some(status) => format!(
            "<span class=\"{status_class}\">{}</span>",
            esc(Some(status))
        ),
        None => EMPTY_DASH.to_owned(),
    };
    if is(status, "error")
        && let Some(HValue::Str(error)) = opt(t, "error").ok().flatten()
    {
        status_html.push_str(&format!(
            "<br><span class=\"meta\">{}</span>",
            esc_str(&hrt::substr(error, 0, 200))
        ));
    }
    let bytes_html = transfer_bytes(t).unwrap_or_else(|_| EMPTY_DASH.to_owned());
    Some(format!(
        "<tr><td><code>{}</code></td><td><strong>{}</strong></td><td>{source_label}</td><td>{status_html}</td><td>{bytes_html}</td><td><span class=\"meta\">{}</span></td></tr>\n",
        esc(t.get("alias")),
        esc(t.get("node_id")),
        esc(t.get("started_at")),
    ))
}

/// `render_transfers(transfers_data)`.
pub fn render_transfers(items: &[Item]) -> R<String> {
    if items.is_empty() {
        return Ok("<p class=\"empty\">No transfers yet. Use the <em>distribute</em> button on a catalog row to start one.</p>".into());
    }
    let mut html = "<table>\n<thead><tr><th>alias</th><th>node</th><th>source</th><th>status</th><th>bytes</th><th>started</th></tr></thead>\n<tbody>\n".to_owned();
    for item in items {
        if let Item::Value(t) = item
            && let Some(row) = transfer_row(t)
        {
            html.push_str(&row);
        }
    }
    html.push_str("</tbody></table>");
    Ok(html)
}

// ── /ui/missing ──────────────────────────────────────────────────────

/// One `missing_models` row.
pub struct Missing {
    pub alias: HValue,
    pub profiles: Vec<HValue>,
    pub known_sources: HValue,
}

/// `render_missing(missing_data, all_nodes)`.
pub fn render_missing(missing: &[Missing], all_nodes: &[HValue]) -> R<String> {
    if missing.is_empty() {
        return Ok("<p class=\"empty\">All profiles' aliases resolve. ✓</p>".into());
    }
    let mut html = "<table>\n<thead><tr><th>alias</th><th>used by</th><th>known source</th><th>fetch</th></tr></thead>\n<tbody>\n".to_owned();
    for m in missing {
        let profs = m
            .profiles
            .iter()
            .map(|p| format!("<code>{}</code>", esc(Some(p))))
            .collect::<Vec<_>>()
            .join(", ");
        let mut src_html = "<span class=\"empty\">— no source declared</span>".to_owned();
        let mut can_fetch = false;
        if let Some(hf) = opt(&m.known_sources, "hf")?
            && len(hf)? > 0
        {
            let h = index(hf, 0)?;
            src_html = format!(
                "<span class=\"badge badge-canonical\">HF</span> <code>{}</code> <span class=\"meta\">/</span> <code>{}</code>",
                esc(Some(get(&h, "repo")?)),
                esc(Some(get(&h, "file")?))
            );
            can_fetch = true;
        }
        let mut fetch_html = EMPTY_DASH.to_owned();
        if can_fetch && !all_nodes.is_empty() {
            let mut opts = "<option value=\"\">target…</option>".to_owned();
            for n in all_nodes {
                opts.push_str(&format!(
                    "<option value=\"{}\">{}</option>",
                    esc(Some(n)),
                    esc(Some(n))
                ));
            }
            fetch_html = pull_control(
                "miss",
                &m.alias,
                &opts,
                ",source_kind:'huggingface'",
                "pull from HF",
            );
        }
        html.push_str(&format!(
            "<tr><td><code>{}</code></td><td>{profs}</td><td>{src_html}</td><td>{fetch_html}</td></tr>\n",
            esc(Some(&m.alias))
        ));
    }
    html.push_str("</tbody></table>");
    Ok(html)
}

// ── /ui/services ─────────────────────────────────────────────────────

fn share_badge(s: &HValue) -> R<String> {
    let sh = opt(s, "shared")?;
    let role = opt2(sh, "role")?;
    let none = HValue::Arr(Vec::new());
    if is(role, "server") {
        let members = opt2(sh, "members")?.unwrap_or(&none);
        let mut names = Vec::new();
        for m in hrt::for_in(members)? {
            let m = value(&m)?;
            names.push(format!(
                "{}:{}",
                esc_str(&cat(get(m, "profile")?)),
                raw(get(m, "port")?)
            ));
        }
        let adapters = join(opt2(sh, "adapters")?.unwrap_or(&none), ", ")?;
        let q = HValue::Str("?".into());
        let slots = opt2(sh, "slots")?.unwrap_or(&q);
        let ctx = opt2(sh, "ctx_per_slot")?.unwrap_or(&q);
        let count = len(members)?;
        return Ok(format!(
            " <span class=\"badge badge-state-active\" title=\"{}\">shared · {count} member{}</span><div class=\"meta\" style=\"font-size:0.8em\">{}</div>",
            esc_str(&format!(
                "shared base, adapters: {adapters}; {} slots x {} ctx",
                cat(slots),
                cat(ctx)
            )),
            if count == 1 { "" } else { "s" },
            names.join(", ")
        ));
    }
    if is(role, "member") {
        let empty = HValue::Str(String::new());
        let q = HValue::Str("?".into());
        let key = opt2(sh, "key")?.unwrap_or(&empty);
        let port = opt2(sh, "server_port")?.unwrap_or(&q);
        let adapters = opt2(sh, "adapters")?.unwrap_or(&none);
        let adapter = if len(adapters)? > 0 {
            join(adapters, ", ")?
        } else {
            "none (base)".to_owned()
        };
        let group = opt2(sh, "group")?
            .cloned()
            .unwrap_or(HValue::Str("shared".into()));
        return Ok(format!(
            " <span class=\"badge\" title=\"{}\">↳ {}</span>",
            esc_str(&format!(
                "served by shared server {} on 127.0.0.1:{}; adapter: {adapter}",
                cat(key),
                cat(port)
            )),
            esc_str(&cat(&group))
        ));
    }
    Ok(String::new())
}

/// The `profile edited since spawn` badge, or nothing.
fn stale_badge(s: &HValue, live: &HValue) -> R<String> {
    let live_profile = match s.get("profile") {
        Some(HValue::Str(name)) => live.get(name).filter(|p| **p != HValue::Null),
        _ => None,
    };
    if let (Some(lp), Some(pv)) = (live_profile, opt(s, "profile_version")?) {
        let lv = get(lp, "__version")?;
        if num(lv)? > num(pv)? {
            return Ok(format!(
                " <span class=\"badge badge-state-draining\" title=\"profile edited since spawn (live v{} > running v{}); restart for new args\">stale v{} → v{}</span>",
                raw(lv),
                raw(pv),
                raw(pv),
                raw(lv)
            ));
        }
    }
    Ok(String::new())
}

/// One `render_services` row. Never fails (C57): a missing `alive`,
/// `profile`, `port`, `model_path` or `id`, or a value of the wrong type
/// there, is drawn as a placeholder (or no badge); present, well-formed
/// values render as in the release.
fn service_row(s: &HValue, live: &HValue) -> String {
    let (mut alive_class, mut alive_text) = ("alive-no", "✗ dead");
    if truthy(s.get("alive")) {
        (alive_class, alive_text) = ("alive-yes", "● live");
    } else if is(opt(s, "state").ok().flatten(), "failed") {
        alive_text = "✗ failed";
    }
    let profile = s.get("profile");
    let stale_badge = stale_badge(s, live).unwrap_or_default();
    let id = s.get("id");
    let node_id = s.get("node_id");
    let args = format!("'{}','{}','{}'", js(id), js(profile), js(node_id));
    let empty = HValue::Str(String::new());
    let dev = opt(s, "device").ok().flatten().unwrap_or(&empty);
    let dev_badge = if is(Some(dev), "gpu") {
        let none = HValue::Arr(Vec::new());
        let gpus = opt(s, "gpus").ok().flatten().unwrap_or(&none);
        format!(
            "<span class=\"badge badge-state-active\">{}</span>",
            gpu_label(gpus).unwrap_or_else(|_| "GPU".to_owned())
        )
    } else if is(Some(dev), "cpu") {
        "<span class=\"badge\">CPU</span>".to_owned()
    } else {
        "<span class=\"meta\">—</span>".to_owned()
    };
    let share = share_badge(s).unwrap_or_default();
    let name = profile.map_or_else(|| EMPTY_DASH.to_owned(), |p| esc(Some(p)));
    let port = s.get("port").map_or_else(
        || EMPTY_DASH.to_owned(),
        |p| format!("<code>{}</code>", raw(p)),
    );
    format!(
        "<tr><td><strong>{name}</strong>{stale_badge}{share}</td><td>{}</td><td>{dev_badge}</td><td>{port}</td><td class=\"{alive_class}\">{alive_text}</td><td>{}</td><td class=\"id\">{}</td><td class=\"row-actions\"><button class=\"row-action\" onclick=\"showServiceLog({args})\">logs</button> <button class=\"row-action row-action-danger\" onclick=\"stopService({args})\">stop</button></td></tr>\n",
        esc(node_id),
        model_name(s.get("model_path")),
        short_id(id),
    )
}

/// `render_services(services_data, live_profiles, unreachable)`.
pub fn render_services(services: &[HValue], live: &HValue, unreachable: &[String]) -> R<String> {
    let mut warn = String::new();
    if !unreachable.is_empty() {
        let names: Vec<String> = unreachable.iter().map(|n| esc_str(n)).collect();
        warn = format!(
            "<p class=\"warn\">No answer from {}; their services aren't listed. Retrying on the next refresh.</p>\n",
            names.join(", ")
        );
    }
    if services.is_empty() {
        if !warn.is_empty() {
            return Ok(warn);
        }
        return Ok("<p class=\"empty\">No services running. POST /services to spawn.</p>".into());
    }
    let mut html = format!(
        "{warn}<table>\n<thead><tr><th>profile</th><th>node</th><th>device</th><th>port</th><th>alive</th><th>model</th><th>id</th><th></th></tr></thead>\n<tbody>\n"
    );
    for s in services {
        html.push_str(&service_row(s, live));
    }
    html.push_str("</tbody></table>");
    Ok(html)
}

// ── /ui/capabilities ─────────────────────────────────────────────────

fn field<'a>(v: &'a HValue, key: &str) -> &'a HValue {
    v.get(key).unwrap_or(&HValue::Null)
}

fn render_local_services(decls: &HValue) -> R<String> {
    let names = keys(decls)?;
    let mut html = format!(
        "<details style=\"margin-bottom:0.5rem\"><summary><code>local</code> — {} declared service{}</summary>",
        names.len(),
        if names.len() == 1 { "" } else { "s" }
    );
    if names.is_empty() {
        html.push_str("<p class=\"empty\">None declared (WITCHGRID_LOCAL_SERVICES).</p></details>");
        return Ok(html);
    }
    html.push_str("<table style=\"margin-top:0.5rem\"><thead><tr><th>service</th><th>port</th><th>VRAM</th><th>health</th><th>program</th><th>description</th></tr></thead><tbody>");
    let empty = HValue::Str(String::new());
    for name in &names {
        let d = field(decls, name);
        let pick = |key: &str, default: &HValue| -> R<String> {
            Ok(esc_str(&cat(opt(d, key)?.unwrap_or(default))))
        };
        html.push_str(&format!(
            "<tr><td><code>{}</code></td><td>{}</td><td>{} MB</td><td><code>{}</code></td><td><code>{}</code></td><td style=\"font-size:0.85em\">{}</td></tr>",
            esc_str(name),
            pick("port", &empty)?,
            pick("vram_mb", &HValue::Int(0))?,
            pick("health_path", &empty)?,
            pick("program", &empty)?,
            pick("description", &empty)?,
        ));
    }
    html.push_str("</tbody></table></details>");
    Ok(html)
}

/// `render_capabilities(caps_data)`.
pub fn render_capabilities(caps: &HValue) -> R<String> {
    let nodes = keys(caps)?;
    if nodes.is_empty() {
        return Ok("<p class=\"empty\">No agents have reported capabilities yet.</p>".into());
    }
    let mut html = String::new();
    for node in &nodes {
        html.push_str(&format!(
            "<h3 style=\"margin-top:1.25rem;font-size:1em\">{}</h3>",
            esc_str(node)
        ));
        let binaries = field(caps, node);
        let bnames = keys(binaries)?;
        if bnames.is_empty() {
            html.push_str("<p class=\"empty\">No binaries introspected.</p>");
            continue;
        }
        for b in &bnames {
            let flags = field(binaries, b);
            if b == "local" {
                html.push_str(&render_local_services(flags)?);
                continue;
            }
            let fnames = keys(flags)?;
            html.push_str(&format!(
                "<details style=\"margin-bottom:0.5rem\"><summary><code>{}</code> — {} flags</summary><table style=\"margin-top:0.5rem\"><thead><tr><th>flag</th><th>aliases</th><th>value</th><th>description</th></tr></thead><tbody>",
                esc_str(b),
                fnames.len()
            ));
            for flag_name in &fnames {
                let f = field(flags, flag_name);
                let longs = get(f, "longs")?;
                let mut aliases = String::new();
                let n = len(longs)?;
                for i in 1..n.max(1) {
                    if i > 1 {
                        aliases.push(' ');
                    }
                    aliases.push_str(&format!(
                        "<code>{}</code>",
                        esc(Some(&index(longs, i as usize)?))
                    ));
                }
                let short = get(f, "short")?;
                let short_str = if *short == HValue::Null {
                    String::new()
                } else {
                    format!("<code>{}</code> ", esc(Some(short)))
                };
                let val = get(f, "value")?;
                let value_str = if *val == HValue::Null {
                    String::new()
                } else {
                    format!("<code>{}</code>", esc(Some(val)))
                };
                let primary = if n > 0 {
                    index(longs, 0)?
                } else {
                    return Err("index out of bounds".into());
                };
                html.push_str(&format!(
                    "<tr><td>{short_str}<code>{}</code></td><td>{aliases}</td><td>{value_str}</td><td style=\"font-size:0.85em\">{}</td></tr>",
                    esc(Some(&primary)),
                    esc(Some(get(f, "description")?)),
                ));
            }
            html.push_str("</tbody></table></details>");
        }
    }
    Ok(html)
}

// ── /ui/profiles ─────────────────────────────────────────────────────

/// A legacy top-level profile key, else the same setting in `intent`.
fn setting<'a>(p: &'a HValue, legacy: &str, intent: &[&str]) -> Option<&'a HValue> {
    if let Some(v) = p.get(legacy) {
        return Some(v);
    }
    let settings = present(opt(p, "intent").ok().flatten())?;
    intent
        .iter()
        .find_map(|k| present(opt(settings, k).ok().flatten()))
}

/// `<code>{text}</code>`, or a placeholder.
fn code_or_dash(v: Option<&HValue>, text: impl Fn(&HValue) -> String) -> String {
    v.map_or_else(
        || EMPTY_DASH.to_owned(),
        |v| format!("<code>{}</code>", text(v)),
    )
}

/// `render_profiles(profiles_data)`. Every profile is drawn (C55): the
/// release reads the pre-v0.7 top-level `context`, `kv_type` and
/// `default_port` and throws when one is missing, which every intent-only
/// profile is; here `context` and the KV type fall back to `intent`
/// (`context`, `kv_cache_k`/`kv_cache_v`) and a setting found nowhere is a
/// placeholder. Present legacy keys render as in the release.
pub fn render_profiles(profiles: &HValue) -> R<String> {
    let names = keys(profiles)?;
    if names.is_empty() {
        return Ok("<p class=\"empty\">No agents reachable, no profiles to show.</p>".into());
    }
    let mut html = "<table>\n<thead><tr><th>profile</th><th>context</th><th>kv</th><th>default port</th><th>model</th><th></th></tr></thead>\n<tbody>\n".to_owned();
    for name in &names {
        let p = field(profiles, name);
        let key = |k: &str| opt(p, k).ok().flatten();
        let mut model_cell = EMPTY_DASH.to_owned();
        if let Some(alias) = key("model_alias") {
            model_cell = format!(
                "<span class=\"alive-yes\">✓</span> <code>{}</code> <span class=\"meta\">(catalog)</span>",
                esc(Some(alias))
            );
            if let Some(fallback) = key("default_model") {
                model_cell.push_str(&format!(
                    "<br><span class=\"meta\">fallback: <code>{}</code></span>",
                    esc(Some(fallback))
                ));
            }
        } else if let Some(model) = key("default_model") {
            model_cell = format!(
                "<span class=\"alive-yes\">✓</span> <code>{}</code>",
                esc(Some(model))
            );
        }
        let version_badge = match key("__version") {
            Some(v) => format!(" <span class=\"meta\">v{}</span>", raw(v)),
            None => String::new(),
        };
        let name_js = js_str(name);
        html.push_str(&format!(
            "<tr><td><strong>{}</strong>{version_badge}</td><td>{}</td><td>{}</td><td>{}</td><td>{model_cell}</td><td class=\"row-actions\"><button class=\"row-action\" onclick=\"editProfile('{name_js}')\">edit</button> <button class=\"row-action row-action-danger\" onclick=\"deleteProfile('{name_js}')\">delete</button></td></tr>\n",
            esc_str(name),
            code_or_dash(setting(p, "context", &["context"]), raw),
            code_or_dash(setting(p, "kv_type", &["kv_cache_k", "kv_cache_v"]), |v| esc(Some(v))),
            code_or_dash(p.get("default_port"), raw),
        ));
    }
    html.push_str("</tbody></table>");
    Ok(html)
}

// ── /ui/bench ────────────────────────────────────────────────────────

/// `render_bench(rows)`.
pub fn render_bench(rows: &[HValue]) -> R<String> {
    if rows.is_empty() {
        return Ok("<p class=\"empty\">No bench runs yet. Submit one above.</p>".into());
    }
    let mut html = "<table>\n<thead><tr><th>node</th><th>profile</th><th>build</th><th>n×rep</th><th>ttft</th><th>tok/s</th><th>total</th><th>status</th><th>started</th></tr></thead>\n<tbody>\n".to_owned();
    for r in rows {
        let status = get(r, "status")?;
        let status_class = if is(Some(status), "complete") {
            "alive-yes"
        } else if is(Some(status), "error") {
            "alive-no"
        } else {
            ""
        };
        let mut status_html = format!(
            "<span class=\"{status_class}\">{}</span>",
            esc(Some(status))
        );
        if is(Some(status), "error")
            && let Some(error) = opt(r, "error")?
        {
            status_html.push_str(&format!(
                "<br><span class=\"meta\">{}</span>",
                esc_str(&hrt::substr(string(error, "substr")?, 0, 200))
            ));
        }
        let ttft = match opt(r, "ttft_ms_median")? {
            Some(v) => format!("<code>{} ms</code>", to_i32(v)?),
            None => EMPTY_DASH.to_owned(),
        };
        let tps = match opt(r, "tok_per_sec_median")? {
            Some(v) => {
                let centi = (num(v)? * 100.0).trunc() as i64;
                let whole = centi / 100;
                let frac = centi - whole * 100;
                let frac_str = if frac < 10 {
                    format!("0{frac}")
                } else {
                    frac.to_string()
                };
                format!("<code>{whole}.{frac_str} t/s</code>")
            }
            None => EMPTY_DASH.to_owned(),
        };
        let total = match opt(r, "total_ms_median")? {
            Some(v) => format!("<code>{} ms</code>", to_i32(v)?),
            None => EMPTY_DASH.to_owned(),
        };
        let build = match opt(r, "build_hash")? {
            Some(v) => format!("<code>{}</code>", esc(Some(v))),
            None => EMPTY_DASH.to_owned(),
        };
        html.push_str(&format!(
            "<tr><td><strong>{}</strong></td><td><code>{}</code></td><td>{build}</td><td><code>{}×{}</code></td><td>{ttft}</td><td>{tps}</td><td>{total}</td><td>{status_html}</td><td><span class=\"meta\">{}</span></td></tr>\n",
            esc(Some(get(r, "node_id")?)),
            esc(Some(get(r, "profile_name")?)),
            raw(get(r, "n_predict")?),
            raw(get(r, "repetitions")?),
            esc(Some(get(r, "started_at")?)),
        ));
    }
    html.push_str("</tbody></table>");
    Ok(html)
}

// ── /ui/layout ───────────────────────────────────────────────────────

/// `i32(w * 10.0) / 10.0`, printed.
fn tenth(w: f64) -> String {
    fcat((w * 10.0).trunc() / 10.0)
}

/// `render_layout(view)`; each entry is `(node_id, gpus)`.
pub fn render_layout(view: &[(HValue, Vec<HValue>)]) -> R<String> {
    if view.is_empty() {
        return Ok("<p class=\"empty\">No GPU nodes reporting measurements.</p>".into());
    }
    let mut html = "<div class=\"layout-view\">\n".to_owned();
    let zero = HValue::Int(0);
    for (node_id, gpus) in view {
        html.push_str(&format!(
            "<div class=\"layout-node\"><h3>{}</h3>\n",
            esc(Some(node_id))
        ));
        if gpus.is_empty() {
            html.push_str("<p class=\"meta\">no GPUs</p>");
        }
        for g in gpus {
            let total = to_i32(opt(g, "total_mb")?.unwrap_or(&zero))?;
            if total <= 0 {
                continue;
            }
            let used = to_i32(opt(g, "used_mb")?.unwrap_or(&zero))?;
            let gidx = raw(get(g, "index")?);
            html.push_str(&format!(
                "<div class=\"layout-row\"><div class=\"layout-label\">GPU {gidx}<span class=\"meta\"> {} / {}</span></div><div class=\"layout-bar\" role=\"img\" aria-label=\"GPU {gidx} {used} of {total} MB used\">",
                fmt_mb_f(used as f64),
                fmt_mb_f(total as f64)
            ));
            let none = HValue::Arr(Vec::new());
            let mut ci = 0;
            for s in hrt::for_in(opt(g, "services")?.unwrap_or(&none))? {
                let s = value(&s)?;
                let mb = to_i32(opt(s, "mb")?.unwrap_or(&zero))?;
                if mb <= 0 {
                    continue;
                }
                let w = mb as f64 * 100.0 / total as f64;
                let mut name = cat(get(s, "profile")?);
                if let Some(members) = opt(s, "members")?
                    && len(members)? > 0
                {
                    name = format!("{name} ({})", join(members, ", ")?);
                }
                let tip = format!("{name} :{} — {mb} MB", cat(get(s, "port")?));
                html.push_str(&format!(
                    "<div class=\"layout-seg seg-{}\" style=\"width:{}%\" title=\"{}\"><span>{}</span></div>",
                    ci % 6,
                    tenth(w),
                    esc_str(&tip),
                    esc_str(&name)
                ));
                ci += 1;
            }
            let other = to_i32(opt(g, "other_mb")?.unwrap_or(&zero))?;
            if other > 0 {
                let w = other as f64 * 100.0 / total as f64;
                html.push_str(&format!(
                    "<div class=\"layout-seg seg-other\" style=\"width:{}%\" title=\"other processes + driver: {other} MB\"><span>other</span></div>",
                    tenth(w)
                ));
            }
            html.push_str(&format!(
                "</div><div class=\"layout-free meta\">{} free</div></div>\n",
                fmt_mb_f((total - used) as f64)
            ));
        }
        html.push_str("</div>\n");
    }
    html.push_str("</div>");
    Ok(html)
}

/// The `agent_version` `/ui/nodes` expects from a node, so a node reporting
/// anything else gets the drift badge (C88, #70). Agents report
/// `witchgrid-agent/<semver>` (or `witchgrid-rust-agent/<semver>` from early
/// builds); both are versioned with this CP so they are expected at `VERSION`.
/// Any other value is a v0.9.7-line agent and is expected at the legacy
/// release string.
pub fn drift_reference(agent_version: &HValue) -> String {
    match agent_version {
        HValue::Str(v) if v.starts_with(AGENT_PREFIX) => {
            format!("{AGENT_PREFIX}{VERSION}")
        }
        HValue::Str(v) if v.starts_with(LEGACY_RUST_AGENT_PREFIX) => {
            format!("{LEGACY_RUST_AGENT_PREFIX}{VERSION}")
        }
        _ => DRIFT_REFERENCE_VERSION.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hjson::parse_str;

    fn h(text: &str) -> HValue {
        parse_str(text).unwrap()
    }

    #[test]
    fn served_assets_are_valid_utf8_and_have_no_external_cdns() {
        for (path, body, content_type) in STATIC {
            assert!(!body.is_empty(), "{path} is empty");
            let text = std::str::from_utf8(body).expect("static asset must be valid UTF-8");
            let page = static_page(path).unwrap_or_else(|| panic!("missing static route {path}"));
            assert!(
                page.headers
                    .iter()
                    .any(|(k, v)| k == "content-type" && v == content_type),
                "{path} content-type mismatch"
            );
            if content_type == HTML {
                assert!(
                    !text.contains("cdn.jsdelivr.net") && !text.contains("unpkg.com"),
                    "{path} must use vendored /assets/vendor/* instead of external CDNs"
                );
                assert!(text.contains("/assets/vendor/pico.min.css"), "{path}");
                assert!(text.contains("/assets/vendor/htmx.min.js"), "{path}");
                assert!(text.contains("/assets/vendor/alpine.min.js"), "{path}");
            }
        }
        for vendor in [
            "/assets/vendor/pico.min.css",
            "/assets/vendor/htmx.min.js",
            "/assets/vendor/alpine.min.js",
        ] {
            assert!(static_page(vendor).is_some(), "missing {vendor}");
        }
        assert!(static_page("/nope").is_none());
    }

    #[test]
    fn live_panels_refresh_on_a_custom_trigger_c91() {
        // #62: htmx 2.0.4 fires a `load` trigger once at element init and
        // registers no listener, so v0.9.7's htmx.trigger(panel, 'load')
        // requested nothing. Every panel the scripts refresh declares
        // `wg-refresh` next to its load and 30 s poll, and the scripts fire
        // that event (dashboard_browser.py checks the requests it makes).
        let text = |b: &[u8]| std::str::from_utf8(b).unwrap().to_owned();
        let js = text(DASHBOARD_JS);
        let deploy = text(DEPLOY_HTML);
        for source in [&js, &deploy] {
            assert!(!source.contains("htmx.trigger(panel, 'load')"));
            assert!(!source.contains("htmx.trigger(el, 'load')"));
        }
        assert!(js.contains("window.htmx.trigger(panel, 'wg-refresh');"));
        // refreshLivePanels, stopService, toggleAutoRestart, killUnmanaged.
        assert_eq!(js.matches("wgRefreshPanel(panel); }").count(), 3);
        assert!(js.contains(".forEach((el) => { try { wgRefreshPanel(el); } catch (e) {} });"));
        assert!(deploy.contains("if (panel && window.htmx) wgRefreshPanel(panel);"));
        let mut panels = 0;
        for (path, body, content_type) in STATIC {
            if content_type != HTML {
                continue;
            }
            let page = text(body);
            for panel in ["/ui/services", "/ui/nodes", "/ui/stats"] {
                let open = format!("<div hx-get=\"{panel}\"");
                for (at, _) in page.match_indices(&open) {
                    let tag = &page[at..at + page[at..].find('>').unwrap()];
                    assert!(
                        tag.contains("hx-trigger=\"load, every 30s, wg-refresh\""),
                        "{path} {tag}"
                    );
                    panels += 1;
                }
            }
        }
        // /ui/stats on six pages (bench twice: /bench and /utilities), plus
        // /ui/nodes and /ui/services on / and /ui/services on /deploy.
        assert_eq!(panels, 10);
    }

    #[test]
    fn node_pickers_offer_only_live_targets_c91() {
        // #61: every node picker filters its GET /nodes listing through
        // wgLiveTargets (GET /ui/targets: the nodes the CP accepts as spawn
        // or as pull targets) after
        // its own v0.9.7 filter, which dropped only `disabled` nodes or
        // none (kept, so a 401 body fails where it did).
        let text = |b: &[u8]| std::str::from_utf8(b).unwrap().to_owned();
        let js = text(DASHBOARD_JS);
        // Progressive: the /nodes fallback is shown at once and the
        // /ui/targets answer refines it, so a /ui/targets that never
        // answers leaves the picker filled, not empty.
        assert!(js.contains("return fetch('/ui/targets')"));
        assert!(
            js.contains("if (!Array.isArray(nodes)) { show(nodes); return Promise.resolve(); }")
        );
        assert!(
            js.contains("show(nodes.filter(n => usable(n.state || 'active') && n.agent_url));")
        );
        assert!(js.contains("show(nodes.filter(n => ok.has(n.node_id)));"));
        assert!(js.contains(
            "wgLiveTargets((await nr.json()).filter(n => (n.state || 'active') !== 'disabled'), 'spawn', (v) => { this.nodes = v; });"
        ));
        assert!(text(DEPLOY_HTML).contains(
            "wgLiveTargets(n.filter(x => (x.state || 'active') !== 'disabled'), 'spawn', (v) => { this.nodes = v; });"
        ));
        assert!(
            text(BENCH_HTML)
                .contains("wgLiveTargets(await r1.json(), 'spawn', (v) => { this.nodes = v; });")
        );
        let catalog = text(CATALOG_HTML);
        assert!(catalog.contains(
            "wgLiveTargets((await r.json()).filter(n => (n.state || 'active') !== 'disabled'), 'pull', (v) => { this.nodes = v; });"
        ));
        assert!(
            catalog.contains("wgLiveTargets(this.nodes, 'pull', (v) => { this.targets = v; });")
        );
        assert!(catalog.contains("return this.targets.map(n => n.node_id)"));
        // The scan-dirs picker (where a node looks for models, not a
        // target) still lists every node.
        assert!(catalog.contains("if (rn.ok) { this.nodes = await rn.json();"));
    }

    #[test]
    fn escaping_matches_the_release_for_ordinary_values() {
        assert_eq!(
            esc_str(r#"<a href="x">'&'</a>"#),
            "&lt;a href=&quot;x&quot;&gt;&#39;&amp;&#39;&lt;/a&gt;"
        );
        assert_eq!(esc(None), "");
        assert_eq!(esc(Some(&HValue::Null)), "");
        assert_eq!(esc(Some(&HValue::Int(5))), "5");
        assert_eq!(esc(Some(&h("1.5"))), "1.5");
        // Identical to the release's esc for ids without \ ' or newlines.
        for id in ["box-1", "gpu_a.b", "x\"y<z>", "é"] {
            assert_eq!(js_str(id), esc_str(id));
        }
        // Safety deviations.
        assert_eq!(js_str("x');alert(1);//"), "x\\&#39;);alert(1);//");
        assert_eq!(js_str("a\\b\nc"), "a\\\\b\\nc");
        assert_eq!(raw(&HValue::Int(18080)), "18080");
        assert_eq!(raw(&h("2.5")), "2.5");
        assert_eq!(raw(&HValue::Bool(true)), "true");
        assert_eq!(raw(&HValue::Str("<b>".into())), "&lt;b&gt;");
        assert_eq!(js_num(&HValue::Int(7)), "7");
        assert_eq!(js_num(&HValue::Str("1);x(".into())), "'1);x('");
        assert_eq!(
            safe_href("https://hf.co/x?a=1&b"),
            Some("https://hf.co/x?a=1&amp;b".into())
        );
        assert_eq!(safe_href(" JavaScript:alert(1)"), None);
        assert_eq!(safe_href("HTTP://x"), Some("HTTP://x".into()));
    }

    #[test]
    fn numbers_print_like_hemlock() {
        assert_eq!(fmt_mb_f(1023.9), "1023 MB");
        assert_eq!(fmt_mb_f(1024.0), "1.0 GB");
        assert_eq!(fmt_mb_f(24000.0), "23.4 GB");
        assert_eq!(fmt_mb_f(-5.7), "-5 MB");
        assert_eq!(fmt_mb(&HValue::Str("2048".into())).unwrap(), "2.0 GB");
        assert!(fmt_mb(&HValue::Null).is_err());
        assert_eq!(fcat(50.0), "50.0");
        assert_eq!(fcat(100.0 / 3.0), "33.3333333333333");
        assert_eq!(tenth(12.345), "12.3");
        assert_eq!(tenth(50.0), "50.0");
        assert_eq!(
            util_class(&HValue::Int(5), &HValue::Int(0)).unwrap(),
            "warn"
        );
        assert_eq!(
            util_class(&HValue::Int(60), &HValue::Int(100)).unwrap(),
            "ok"
        );
        assert_eq!(
            util_class(&HValue::Int(20), &HValue::Int(100)).unwrap(),
            "warn"
        );
        assert_eq!(
            util_class(&HValue::Int(10), &HValue::Int(100)).unwrap(),
            "err"
        );
        assert!(util_class(&HValue::Null, &HValue::Int(100)).is_err());
        assert_eq!(temp_class(None).unwrap(), "ok");
        assert_eq!(temp_class(Some(&HValue::Int(70))).unwrap(), "warn");
        assert_eq!(temp_class(Some(&HValue::Int(90))).unwrap(), "err");
        assert_eq!(add_i64(1, &h("2.9")).unwrap(), 3);
        assert!(add_i64(1, &HValue::Str("x".into())).is_err());
    }

    #[test]
    fn sparklines_scale_and_clamp() {
        let flat = sparkline(&h("[5]"), &HValue::Int(10), "ok").unwrap();
        assert!(flat.contains("y1=\"23.5\""));
        let line = sparkline(&h("[0, 5, 10, 20]"), &HValue::Int(10), "warn").unwrap();
        assert!(line.contains("d=\"M1,23 L67,12 L133,1 L199,1\""), "{line}");
        assert!(line.contains("d=\"M1,23 L67,12 L133,1 L199,1 L199,23 L1,23 Z\""));
        assert!(line.contains("y1=\"24\""));
        let zero_total = sparkline(&h("[1, 1]"), &HValue::Int(0), "err").unwrap();
        assert!(zero_total.contains("M1,1 L199,1"), "{zero_total}");
    }

    #[test]
    fn fragments_escape_and_render_empty_states() {
        assert_eq!(
            render_profiles(&h("{}")).unwrap(),
            "<p class=\"empty\">No agents reachable, no profiles to show.</p>"
        );
        assert_eq!(
            render_bench(&[]).unwrap(),
            "<p class=\"empty\">No bench runs yet. Submit one above.</p>"
        );
        assert_eq!(
            render_transfers(&[]).unwrap(),
            "<p class=\"empty\">No transfers yet. Use the <em>distribute</em> button on a catalog row to start one.</p>"
        );
        assert_eq!(
            render_capabilities(&h("{}")).unwrap(),
            "<p class=\"empty\">No agents have reported capabilities yet.</p>"
        );
        assert_eq!(
            render_layout(&[]).unwrap(),
            "<p class=\"empty\">No GPU nodes reporting measurements.</p>"
        );
        assert_eq!(
            render_missing(&[], &[]).unwrap(),
            "<p class=\"empty\">All profiles' aliases resolve. ✓</p>"
        );
        assert_eq!(
            render_services(&[], &h("{}"), &["a<b".into()]).unwrap(),
            "<p class=\"warn\">No answer from a&lt;b; their services aren't listed. Retrying on the next refresh.</p>\n"
        );

        let profiles = h(
            r#"{"x'<y":{"context":"<i>","kv_type":"f16","default_port":8080,"model_alias":"m","__version":2}}"#,
        );
        let html = render_profiles(&profiles).unwrap();
        assert!(html.contains("<strong>x&#39;&lt;y</strong> <span class=\"meta\">v2</span>"));
        assert!(html.contains("<code>&lt;i&gt;</code>"));
        assert!(html.contains("editProfile('x\\&#39;&lt;y')"));

        let svc = h(
            r#"[{"id":"abcdefghij","profile":"chat","node_id":"n'1","port":"1<2","alive":true,
            "model_path":"/m/<x>.gguf","device":"gpu","gpus":[0,"<1>"],"profile_version":1}]"#,
        );
        let HValue::Arr(svc) = svc else { panic!() };
        let html = render_services(&svc, &h(r#"{"chat":{"__version":3}}"#), &[]).unwrap();
        assert!(html.contains("<code>1&lt;2</code>"), "{html}");
        assert!(html.contains("GPU 0,&lt;1&gt;"));
        assert!(html.contains("<code>&lt;x&gt;.gguf</code>"));
        assert!(html.contains("stale v1 → v3"));
        assert!(html.contains("<td class=\"id\">abcdefgh…</td>"));
        assert!(html.contains("stopService('abcdefghij','chat','n\\&#39;1')"));
    }

    #[test]
    fn profiles_without_legacy_keys_read_intent_or_show_placeholders() {
        // C55: the release throws on a profile without top-level context.
        let profiles = h(
            r#"{"legacy":{"context":4096,"kv_type":"q8_0","default_port":18080,"intent":{"context":1}},
                "intent-only":{"binary":"llama-server","intent":{"context":131072,"kv_cache_k":"q4_0"},
                               "default_port":18300,"__version":3},
                "v-only":{"intent":{"kv_cache_v":"<q>"}},
                "bare":{"binary":"sd-server"},
                "odd":{"intent":5},
                "null-ctx":{"context":null,"intent":{"context":2}}}"#,
        );
        let html = render_profiles(&profiles).unwrap();
        let row = |name: &str| {
            let start = html.find(&format!("<strong>{name}</strong>")).unwrap();
            html[start..start + html[start..].find("</tr>").unwrap()].to_owned()
        };
        // Legacy keys win and render as before.
        assert!(row("legacy").contains(
            "<td><code>4096</code></td><td><code>q8_0</code></td><td><code>18080</code></td>"
        ));
        assert!(row("intent-only").contains(
            "<td><code>131072</code></td><td><code>q4_0</code></td><td><code>18300</code></td>"
        ));
        assert!(row("v-only").contains(&format!(
            "<td>{EMPTY_DASH}</td><td><code>&lt;q&gt;</code></td><td>{EMPTY_DASH}</td>"
        )));
        for name in ["bare", "odd"] {
            assert!(
                row(name).contains(&format!(
                    "<td>{EMPTY_DASH}</td><td>{EMPTY_DASH}</td><td>{EMPTY_DASH}</td>"
                )),
                "{name}: {html}"
            );
            assert!(row(name).contains(&format!("editProfile('{name}')")));
        }
        // A present null is the release's `"" + null`, as before.
        assert!(row("null-ctx").contains("<td><code>null</code></td>"));
    }

    #[test]
    fn services_without_port_model_or_profile_show_placeholders() {
        // C57: each of these is a release throw that fails the whole table.
        let good = h(
            r#"{"id":"abcdefghij","profile":"chat","node_id":"n","port":1,"alive":true,"model_path":"/m/a.gguf"}"#,
        );
        let listed = [
            h(
                r#"{"id":"noport","profile":"p","node_id":"n","alive":true,"model_path":"/m/b.gguf"}"#,
            ),
            h(r#"{"id":"nomodel","profile":"p","node_id":"n","port":2,"alive":true}"#),
            h(r#"{"id":"n","node_id":"n","alive":true}"#),
            h(
                r#"{"node_id":"n","port":3,"model_path":5,"gpus":{"a":1},"device":"gpu","profile_version":"x"}"#,
            ),
            good.clone(),
        ];
        let html =
            render_services(&listed, &h(r#"{"p":{"__version":2}}"#), &["down".into()]).unwrap();
        assert!(html.starts_with("<p class=\"warn\">No answer from down;"));
        assert_eq!(html.matches("<tr><td>").count(), 5, "{html}");
        assert!(html.contains(&format!(
            "<td><strong>p</strong></td><td>n</td><td><span class=\"meta\">—</span></td><td>{EMPTY_DASH}</td>"
        )));
        assert!(html.contains(&format!(
            "<td>{EMPTY_DASH}</td><td class=\"id\">nomodel…</td>"
        )));
        assert!(html.contains(&format!("<td><strong>{EMPTY_DASH}</strong></td>")));
        assert!(html.contains("stopService('n','','n')"));
        assert!(html.contains(&format!("<td class=\"id\">{EMPTY_DASH}</td>")));
        assert!(html.contains("<span class=\"badge badge-state-active\">GPU</span>"));
        // The well-formed row is exactly what it was.
        let alone = render_services(std::slice::from_ref(&good), &h("{}"), &[]).unwrap();
        let row = &alone[alone.find("<tr><td>").unwrap()..alone.find("</tbody>").unwrap()];
        assert!(html.contains(row));
        assert!(row.contains("<td><code>1</code></td>"));
        assert!(row.contains("<td><code>a.gguf</code></td><td class=\"id\">abcdefgh…</td>"));
    }

    fn view<'a>(
        node: &'a DashNode,
        samples: &'a Samples,
        services: Option<&'a [HValue]>,
    ) -> NodeView<'a> {
        NodeView {
            node,
            samples,
            unmanaged: None,
            services,
        }
    }

    fn dash_node(id: &str, hardware: &str) -> DashNode {
        DashNode {
            node_id: HValue::Str(id.into()),
            hostname: HValue::Str(format!("{id}-host")),
            role: HValue::Str("gpu".into()),
            hardware: h(hardware),
            age_seconds: HValue::Int(1),
            state: HValue::Str("active".into()),
            runtime: HValue::Null,
            auto_restart: None,
            agent_version: HValue::Str(DRIFT_REFERENCE_VERSION.into()),
            reservations: Vec::new(),
        }
    }

    #[test]
    fn rust_agents_at_this_version_draw_no_drift_badge_c88() {
        let samples = Samples::default();
        let badge = |version: HValue| {
            let mut node = dash_node("n", r#"{"gpus":[]}"#);
            node.agent_version = version;
            let html = render_nodes(&[view(&node, &samples, None)], 90).unwrap();
            html.contains("version drift\">drift: agent ")
        };
        let agent = |v: &str| HValue::Str(format!("{AGENT_PREFIX}{v}"));
        let legacy_rust = |v: &str| HValue::Str(format!("{LEGACY_RUST_AGENT_PREFIX}{v}"));
        // An agent at this CP's version (current or legacy prefix) and a v0.9.7 agent: no badge.
        assert!(!badge(agent(VERSION)));
        assert!(!badge(legacy_rust(VERSION)));
        assert!(!badge(HValue::Str(DRIFT_REFERENCE_VERSION.into())));
        // An agent at another version, a Hemlock agent at another
        // release, and an unprefixed version compared as legacy: badged.
        assert!(badge(agent("999.0.0")));
        assert!(badge(legacy_rust("999.0.0")));
        assert!(badge(HValue::Str("0.9.2".into())));
        assert!(badge(HValue::Str(VERSION.into())) == (VERSION != DRIFT_REFERENCE_VERSION));
        assert_eq!(
            drift_reference(&agent("9.9.9")),
            format!("{AGENT_PREFIX}{VERSION}")
        );
        assert_eq!(
            drift_reference(&legacy_rust("9.9.9")),
            format!("{LEGACY_RUST_AGENT_PREFIX}{VERSION}")
        );
        let mut node = dash_node("n", r#"{"gpus":[]}"#);
        node.agent_version = agent("999.0.0");
        let html = render_nodes(&[view(&node, &samples, None)], 90).unwrap();
        assert!(html.contains(&format!(
            "title=\"agent {AGENT_PREFIX}999.0.0 ≠ control plane {AGENT_PREFIX}{VERSION} — version drift\""
        )), "{html}");
    }

    #[test]
    fn one_bad_node_report_never_fails_the_node_cards() {
        // C56: a GPU without name, a disk without role and a service
        // without port are drawn with placeholders; a report that still
        // cannot be drawn gets a minimal card, and the other nodes render.
        let samples = Samples::default();
        let good = dash_node(
            "good",
            r#"{"gpus":[{"index":0,"name":"RTX","total_mb":100,"free_mb":50}]}"#,
        );
        let odd = dash_node(
            "odd",
            r#"{"gpus":[{"index":0,"total_mb":10,"free_mb":5}],
                "disks":[{"path":"/m","total_mb":10,"free_mb":1}]}"#,
        );
        let broken = dash_node(
            "bro'ken",
            r#"{"gpus":[{"index":0,"name":"X","total_mb":10}]}"#,
        );
        let services = [
            h(r#"{"id":"noport","profile":"p","alive":true,"agent_host":"h"}"#),
            h(r#"{"id":"nullprof","profile":null,"port":5,"model_path":7}"#),
        ];
        let views = [
            view(&good, &samples, None),
            view(&odd, &samples, Some(&services)),
            view(&broken, &samples, None),
        ];
        let html = render_nodes(&views, 90).unwrap();
        assert!(html.contains("GPU 0 <span class=\"meta\">RTX</span>"));
        assert!(html.contains("GPU 0 <span class=\"meta\"></span>"));
        assert!(html.contains("disk  <span class=\"badge badge-scan\">scan</span>"));
        assert!(html.contains("<code class=\"proc-port\">—</code>"));
        assert!(html.contains("showConnect('noport','p','odd','h',null,'llama-server')"));
        assert!(html.contains(&format!(
            "<strong class=\"proc-name\">{EMPTY_DASH}</strong>"
        )));
        assert!(html.contains("<code class=\"proc-port\">:5</code>"));
        assert!(html.contains("data-detail-key=\"node-bro&#39;ken\""));
        assert!(html.contains("unreadable report"));
        assert!(html.contains("editNode('bro\\&#39;ken','active')"));
        // The good node's card is exactly what it is alone.
        let alone = render_nodes(&[view(&good, &samples, None)], 90).unwrap();
        assert!(
            html.contains(
                alone
                    .trim_start_matches("<div class=\"node-cards\">\n")
                    .trim_end_matches("</div>")
            )
        );
    }

    #[test]
    fn hw_row_ratios_break_after_slash_for_ram_vram_power_and_disk() {
        let samples = Samples::default();
        let node = dash_node(
            "n",
            r#"{
                "ram_free_mb": 2048,
                "ram_total_mb": 16282,
                "gpus": [{"index": 0, "name": "RTX", "free_mb": 4096, "total_mb": 24576, "power_draw_w": 6, "power_limit_w": 165}],
                "disks": [{"path": "/models", "role": "canonical", "free_mb": 102400, "total_mb": 204800}]
            }"#,
        );
        let html = render_nodes(&[view(&node, &samples, None)], 90).unwrap();
        assert!(
            html.contains("<span class=\"gpu-mem\">2.0 GB /<br>15.9 GB</span>"),
            "{html}"
        );
        assert!(
            html.contains("<span class=\"gpu-mem\">4.0 GB /<br>24.0 GB</span>"),
            "{html}"
        );
        assert!(
            html.contains("<span class=\"gpu-mem\">6 W /<br>165 W</span>"),
            "{html}"
        );
        assert!(
            html.contains("<span class=\"gpu-mem\">100.0 GB /<br>200.0 GB</span>"),
            "{html}"
        );
    }

    #[test]
    fn transfers_without_status_or_sizes_show_placeholders() {
        // C59: the release throws on a transfer without status or sizes.
        let items: Vec<Item> = vec![
            Item::Value(h(r#"{"id":"t","node_id":"n"}"#)),
            Item::Value(h(r#"{}"#)),
            Item::Rune('x'),
            Item::Value(h(
                r#"{"alias":"a","node_id":"n","source_kind":"peer","source_url":"u","status":"error",
                              "error":5,"bytes_downloaded":"x","bytes_total":10,"started_at":"s"}"#,
            )),
            Item::Value(h(
                r#"{"alias":"ok","node_id":"n","source_kind":"other","status":"complete",
                              "bytes_downloaded":2097152,"bytes_total":4194304,"started_at":"s"}"#,
            )),
        ];
        let html = render_transfers(&items).unwrap();
        assert_eq!(html.matches("<tr><td>").count(), 4, "{html}");
        assert!(html.contains(&format!(
            "<tr><td><code></code></td><td><strong>n</strong></td><td>?</td><td>{EMPTY_DASH}</td><td>{EMPTY_DASH}</td>"
        )));
        assert!(html.contains("<span class=\"alive-no\">error</span></td>"));
        assert!(
            html.contains("2 MB / 4 MB <span class=\"meta\">(50%)</span>"),
            "{html}"
        );
    }

    #[test]
    fn catalog_links_and_pull_controls() {
        let catalog = h(
            r#"[{"alias":"q.4","size_mb":2048,"architecture":"llama","general_name":"G",
            "source_url":"javascript:alert(1)","on_nodes":[{"node_id":"a","path":"/m/q.gguf"}]},
            {"alias":"x'y","size_mb":10,"architecture":null,"source_url":"https://h/x",
            "on_nodes":[{"node_id":"b","path":"/p"}]}]"#,
        );
        let nodes = [HValue::Str("a".into()), HValue::Str("b".into())];
        let html = render_catalog(&catalog, &nodes).unwrap();
        assert!(!html.contains("javascript:"));
        assert!(html.contains("<a href=\"https://h/x\" target=\"_blank\">link</a>"));
        assert!(html.contains("<select id=\"tgt-q-4\">"));
        assert!(html.contains("getElementById('tgt-q-4')"));
        assert!(html.contains("alias:'x\\&#39;y'"));
        assert!(html.contains("<td>2.0 GB</td>"));
        assert!(html.contains("<br><span class=\"id\">G</span>"));
    }

    #[test]
    fn layout_bars_use_tenths_of_a_percent() {
        let gpus = vec![h(
            r#"{"index":0,"total_mb":24000,"used_mb":12000,"other_mb":500,
            "services":[{"profile":"chat","port":8080,"mb":7000,"members":["a","b"]},{"profile":"z","port":1,"mb":0}]}"#,
        )];
        let html = render_layout(&[(HValue::Str("n".into()), gpus)]).unwrap();
        assert!(
            html.contains("style=\"width:29.1%\" title=\"chat (a, b) :8080 — 7000 MB\""),
            "{html}"
        );
        assert!(html.contains("seg-other\" style=\"width:2.0%\""));
        assert!(html.contains("<div class=\"layout-free meta\">11.7 GB free</div>"));
        assert!(html.contains("aria-label=\"GPU 0 12000 of 24000 MB used\""));
    }

    #[test]
    fn stats_tiles() {
        let s = Stats {
            nodes: 3,
            nodes_live: 2,
            total_gpus: 3,
            vram_free_mb: 1000,
            vram_total_mb: 3000,
            catalog_models: 1,
            catalog_total_mb: 5000,
            services_running: 4,
        };
        let html = render_stats(&s);
        assert!(html.contains("<p class=\"stat-value\">2<span class=\"unit\">/ 3</span></p>"));
        assert!(html.contains("1000 MB<span class=\"unit\">33%</span>"));
        assert!(html.contains("4.8 GB"));
    }
}
