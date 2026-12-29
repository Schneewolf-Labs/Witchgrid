//! Service routes: `GET /services`, `POST /services/stop`,
//! `GET /resolve/{profile-or-alias}` and `GET /api/ready/{profile-or-alias}`,
//! following v0.9.7 `cp/cp.hml` (`collect_services`, `handle_list_services`,
//! `handle_stop_proxy`, `find_service_for_profile`, `handle_resolve`,
//! `handle_service_ready`, `health_path_for_profile`, `health_path_for`).

use std::sync::Arc;
use std::time::Duration;

use rusqlite::Connection;
use serde_json::{Map, Value, json};

use crate::App;
use crate::client::{self, Timeouts};
use crate::http::{Reply, Req};
use crate::hval::{self, HResult, Internal, concat, opt, req as field};
use crate::registry::{extract_host, list_all_agents, lookup_agent};

/// Upper bound for a forwarded stop RPC, however long the requested drain.
const MAX_STOP_RPC: Duration = Duration::from_secs(15 * 60);
/// Slack beyond the requested grace for the agent's TERM→KILL escalation
/// and reply.
const STOP_RPC_SLACK: Duration = Duration::from_secs(30);

fn bearer(app: &App) -> Option<String> {
    let secret = &app.config.auth.shared_secret;
    (!secret.is_empty()).then(|| format!("Bearer {secret}"))
}

async fn agent_get(app: &App, url: &str) -> Result<client::Response, String> {
    let auth = bearer(app);
    let headers: Vec<(&str, &str)> = auth
        .as_deref()
        .map(|v| vec![("Authorization", v)])
        .unwrap_or_default();
    client::request("GET", url, &headers, None, client::FAST, client::Reach::Lan).await
}

/// Outcome of asking one agent for its services.
enum Fetched {
    /// Entries tagged with `node_id`; `complete` is false when a malformed
    /// entry stopped the release loop after some entries were merged.
    Entries {
        entries: Vec<Value>,
        complete: bool,
    },
    Failed,
}

fn tag_entries(body: &str, node_id: &Value) -> Fetched {
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(body) else {
        return Fetched::Failed;
    };
    let mut entries = Vec::new();
    for item in items {
        let Value::Object(mut map) = item else {
            return Fetched::Entries {
                entries,
                complete: false,
            };
        };
        map.insert("node_id".into(), node_id.clone());
        entries.push(Value::Object(map));
    }
    Fetched::Entries {
        entries,
        complete: true,
    }
}

pub(crate) struct Collected {
    pub(crate) services: Vec<Value>,
    pub(crate) unreachable: Vec<String>,
    pub(crate) stale: Vec<String>,
}

fn cache_node_services(db: &Connection, node_id: &Value, body: &str) {
    let _ = db.execute(
        "insert into node_services_cache (node_id, body, fetched_at) values (?, ?, datetime('now')) \
         on conflict(node_id) do update set body = excluded.body, fetched_at = excluded.fetched_at",
        (hval::bind(node_id).unwrap_or(rusqlite::types::Value::Null), body),
    );
}

fn cached_node_services(db: &Connection, node_id: &Value) -> HResult<Option<(Vec<Value>, String)>> {
    let row: Option<(String, String)> = db
        .query_row(
            "select body, fetched_at from node_services_cache where node_id = ?",
            [hval::bind(node_id)?],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other),
        })?;
    let Some((body, fetched_at)) = row else {
        return Ok(None);
    };
    match serde_json::from_str::<Value>(&body) {
        Ok(Value::Array(entries)) => Ok(Some((entries, fetched_at))),
        Ok(_) => Err(Internal("cached services body is not a list".into())),
        Err(_) => Ok(None),
    }
}

pub(crate) async fn collect_services(app: &Arc<App>) -> HResult<Collected> {
    let agents = list_all_agents(&app.db(), app.config.stale_node_seconds)?;
    // Ask every agent concurrently; merge in registry order as the release does.
    let mut tasks = tokio::task::JoinSet::new();
    for (index, (_, url)) in agents.iter().enumerate() {
        let app = Arc::clone(app);
        let url = format!("{url}/services");
        tasks.spawn(async move { (index, agent_get(&app, &url).await) });
    }
    let mut responses: Vec<Option<client::Response>> = vec![None; agents.len()];
    while let Some(joined) = tasks.join_next().await {
        if let Ok((index, Ok(response))) = joined {
            responses[index] = Some(response);
        }
    }

    let db = app.db();
    let mut out = Collected {
        services: Vec::new(),
        unreachable: Vec::new(),
        stale: Vec::new(),
    };
    for ((node_id, _), response) in agents.iter().zip(responses) {
        let mut ok = false;
        if let Some(response) = response.filter(|r| (200..300).contains(&r.status))
            && let Fetched::Entries { entries, complete } = tag_entries(&response.body, node_id)
        {
            out.services.extend(entries);
            if complete {
                ok = true;
                cache_node_services(&db, node_id, &response.body);
            }
        }
        if ok {
            continue;
        }
        out.unreachable.push(concat(node_id));
        // Serve the node's last good answer, marked stale: its services are
        // setsid children that outlive a restarting or busy agent.
        if let Some((entries, fetched_at)) = cached_node_services(&db, node_id)? {
            for entry in entries {
                let Value::Object(mut map) = entry else {
                    return Err(Internal("cached service entry is not an object".into()));
                };
                map.insert("node_id".into(), node_id.clone());
                map.insert("stale".into(), Value::Bool(true));
                map.insert("stale_as_of".into(), Value::String(fetched_at.clone()));
                out.services.push(Value::Object(map));
            }
            out.stale.push(concat(node_id));
        }
    }
    Ok(out)
}

pub async fn list_services(app: &Arc<App>) -> HResult<Reply> {
    let c = collect_services(app).await?;
    let mut reply =
        Reply::value(200, &Value::Array(c.services)).header("content-type", "application/json");
    if !c.unreachable.is_empty() {
        reply = reply.header("x-witchgrid-unreachable", c.unreachable.join(","));
    }
    if !c.stale.is_empty() {
        reply = reply.header("x-witchgrid-stale", c.stale.join(","));
    }
    Ok(reply)
}

/// RPC budget for a forwarded stop: the release 60 s, extended to cover a
/// requested `grace_s` drain so the CP does not report 502 while the agent
/// is still draining.
///
/// `grace_s` is read the way the agent reads it (rust-agent `StopRequest`,
/// v0.9.7 `f64()`): numbers, `true`/`false` as 1/0, and numeric strings
/// (rust-agent/DEVIATIONS.md C54). A value the agent would refuse, or a
/// grace of zero or less, keeps the default budget.
fn stop_timeouts(grace: Option<&Value>) -> Timeouts {
    let grace = grace
        .and_then(grace_seconds)
        .filter(|g| g.is_finite() && *g > 0.0)
        .map(|g| Duration::from_secs_f64(g.min(MAX_STOP_RPC.as_secs_f64())));
    let total = match grace {
        Some(grace) => (grace + STOP_RPC_SLACK)
            .max(client::AGENT_RPC.total)
            .min(MAX_STOP_RPC),
        None => client::AGENT_RPC.total,
    };
    Timeouts {
        connect: client::AGENT_RPC.connect,
        total,
    }
}

/// `grace_s` as the agent's `StopRequest::from_value` reads it.
fn grace_seconds(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::String(text) => strtod_exact(text),
        _ => None,
    }
}

/// The agent's `strtod_exact` (Hemlock `f64(string)`: C `strtod` in the C
/// locale that must consume the whole string to a finite value), without
/// `unsafe`: optional leading C whitespace, an optional sign, then a
/// decimal float (`1`, `1.`, `.5`, `2e3`) or a hex float (`0x1.8p3`).
/// `inf`/`nan` spellings parse in both but are not finite, so both refuse
/// them; trailing bytes (including whitespace) are refused.
pub fn strtod_exact(text: &str) -> Option<f64> {
    let body = text.trim_start_matches([' ', '\t', '\n', '\u{b}', '\u{c}', '\r']);
    let (negative, unsigned) = match body.as_bytes().first() {
        Some(b'-') => (true, &body[1..]),
        Some(b'+') => (false, &body[1..]),
        _ => (false, body),
    };
    let magnitude = match unsigned
        .strip_prefix("0x")
        .or_else(|| unsigned.strip_prefix("0X"))
    {
        Some(hex) => hex_float(hex)?,
        // A second sign is refused by both (`+-1`).
        None if unsigned.starts_with(['+', '-']) => return None,
        None => unsigned.parse::<f64>().ok()?,
    };
    let value = if negative { -magnitude } else { magnitude };
    value.is_finite().then_some(value)
}

/// The part of a C hex float after `0x`: hex digits with an optional `.`
/// (at least one digit), then an optional `p` exponent with at least one
/// decimal digit. The whole string must be consumed.
fn hex_float(text: &str) -> Option<f64> {
    let (mantissa_text, exponent_text) = match text.find(['p', 'P']) {
        Some(at) => (&text[..at], Some(&text[at + 1..])),
        None => (text, None),
    };
    let (int_digits, frac_digits) = mantissa_text.split_once('.').unwrap_or((mantissa_text, ""));
    if int_digits.is_empty() && frac_digits.is_empty() {
        return None;
    }
    // Up to 32 hex digits are kept exactly (128 bits); further nonzero
    // digits only set the lowest bit, which still rounds correctly.
    let mut mantissa = 0u128;
    let mut scale: i64 = 0;
    let mut kept = 0;
    for (index, c) in int_digits.chars().chain(frac_digits.chars()).enumerate() {
        let digit = c.to_digit(16)?;
        let fractional = index >= int_digits.len();
        if kept < 32 {
            if mantissa != 0 || digit != 0 {
                kept += 1;
            }
            mantissa = (mantissa << 4) | u128::from(digit);
            if fractional {
                scale -= 4;
            }
        } else {
            if digit != 0 {
                mantissa |= 1;
            }
            if !fractional {
                scale += 4;
            }
        }
    }
    if let Some(exponent_text) = exponent_text {
        let digits = exponent_text
            .strip_prefix(['+', '-'])
            .unwrap_or(exponent_text);
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let mut exponent: i64 = 0;
        for b in digits.bytes() {
            exponent = exponent
                .saturating_mul(10)
                .saturating_add(i64::from(b - b'0'));
        }
        if exponent_text.starts_with('-') {
            exponent = -exponent;
        }
        scale = scale.saturating_add(exponent);
    }
    Some(mantissa_times_two(mantissa, scale))
}

/// `mantissa * 2^scale` rounded once to the nearest f64 (ties to even),
/// as strtod rounds. Converting to f64 first and then scaling would round
/// twice for a result in the subnormal range.
fn mantissa_times_two(mantissa: u128, scale: i64) -> f64 {
    const MIN_NORMAL_EXP: i64 = -1022;
    const SUBNORMAL_ULP_EXP: i64 = -1074;
    if mantissa == 0 {
        return 0.0;
    }
    let top = i64::from(127 - mantissa.leading_zeros());
    let shift = SUBNORMAL_ULP_EXP.saturating_sub(scale);
    if top.saturating_add(scale) >= MIN_NORMAL_EXP || shift <= 0 {
        // Normal result (the conversion is the only rounding, scaling by a
        // power of two is exact), or a subnormal one that is exact.
        return scale_by_two(mantissa as f64, scale);
    }
    // Subnormal: round to a multiple of 2^-1074 in one step.
    let quotient = u32::try_from(shift)
        .ok()
        .and_then(|k| mantissa.checked_shr(k))
        .unwrap_or(0);
    let rounded = match u32::try_from(shift).ok().filter(|k| *k <= 128) {
        None => 0,
        Some(k) => {
            let remainder = mantissa - quotient.checked_shl(k).unwrap_or(0);
            let half = 1u128 << (k - 1);
            if remainder > half || (remainder == half && quotient & 1 == 1) {
                quotient + 1
            } else {
                quotient
            }
        }
    };
    scale_by_two(rounded as f64, SUBNORMAL_ULP_EXP)
}

/// `x * 2^exponent`, stepping so no intermediate power overflows.
fn scale_by_two(mut x: f64, mut exponent: i64) -> f64 {
    const STEP: i64 = 1000;
    let up = 2f64.powi(STEP as i32);
    let down = 2f64.powi(-STEP as i32);
    while exponent > STEP && x.is_finite() && x != 0.0 {
        x *= up;
        exponent -= STEP;
    }
    while exponent < -STEP && x != 0.0 {
        x *= down;
        exponent += STEP;
    }
    if x == 0.0 || !x.is_finite() {
        return x;
    }
    x * 2f64.powi(exponent.clamp(-STEP, STEP) as i32)
}

/// `POST /services/stop {id, node_id, grace_s?, report?}`.
///
/// APPROVED DEVIATION from v0.9.7: `grace_s` and `report` are forwarded to
/// the owning agent. The release forwards only `{id}`, so every CP stop
/// used the agent's default 10 s TERM→KILL and could kill a draining
/// workload. Everything else (validation, 404, status/body passthrough,
/// 502 on transport failure) matches the release.
pub async fn stop_service(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let payload: Value = serde_json::from_str(&req.body)?;
    let id = opt(&payload, "id")?;
    let node_id = opt(&payload, "node_id")?;
    let (Some(id), Some(node_id)) = (id, node_id) else {
        return Ok(Reply::json(400, r#"{"error":"id+node_id required"}"#));
    };
    let agent_url = lookup_agent(&app.db(), &hval::bind_string_param(node_id)?)?;
    let Some(agent_url) = agent_url else {
        return Ok(Reply::value(
            404,
            &json!({"error": format!("no agent for node_id: {}", concat(node_id))}),
        ));
    };
    let mut forward = Map::new();
    forward.insert("id".into(), id.clone());
    let grace = opt(&payload, "grace_s")?;
    for key in ["grace_s", "report"] {
        if let Some(value) = opt(&payload, key)? {
            forward.insert(key.into(), value.clone());
        }
    }
    let auth = bearer(app);
    if !app.config.auth.shared_secret.is_empty() {
        forward.insert(
            "_auth_token".into(),
            Value::String(app.config.auth.shared_secret.clone()),
        );
    }
    let mut headers = vec![("Content-Type", "application/json")];
    if let Some(auth) = auth.as_deref() {
        headers.push(("Authorization", auth));
    }
    let body = Value::Object(forward).to_string();
    let url = format!("{agent_url}/services/stop");
    match client::request(
        "POST",
        &url,
        &headers,
        Some(&body),
        stop_timeouts(grace),
        client::Reach::Lan,
    )
    .await
    {
        Ok(response) => {
            app.target_cache.clear();
            Ok(crate::proxies::relay(response))
        }
        Err(error) => Ok(Reply::value(
            502,
            &json!({"error": format!("agent unreachable: {error}")}),
        )),
    }
}

/// `resolve_profile_name`: alias target, or the name unchanged.
pub(crate) fn resolve_profile_name(db: &Connection, name: &str) -> HResult<String> {
    let target = db
        .query_row(
            "select target_profile from profile_aliases where alias_name = ?",
            [name],
            |r| r.get::<_, String>(0),
        )
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other),
        })?;
    Ok(target.unwrap_or_else(|| name.to_owned()))
}

/// `fetch_profile_by_name`: stored profile with `__name`/`__version`.
fn fetch_profile_by_name(db: &Connection, name: &str) -> HResult<Option<Value>> {
    let row = db
        .query_row(
            "select profile_json, version from profiles where name = ?",
            [name],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, rusqlite::types::Value>(1)?,
                ))
            },
        )
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other),
        })?;
    let Some((json, version)) = row else {
        return Ok(None);
    };
    let mut profile: Value = serde_json::from_str(&json)?;
    let map = profile
        .as_object_mut()
        .ok_or_else(|| Internal("stored profile is not an object".into()))?;
    map.insert("__name".into(), Value::String(name.to_owned()));
    map.insert("__version".into(), hval::from_sql(version));
    Ok(Some(profile))
}

/// `health_path_for`: readiness path per engine.
pub fn health_path_for(binary: Option<&Value>) -> &'static str {
    match binary.and_then(Value::as_str) {
        Some("sd-server") => "/sdapi/v1/options",
        Some("whisper-server") | Some("piper") => "/",
        _ => "/health",
    }
}

/// `local_decl_any`: first declaration of `name` advertised by any node,
/// most recently seen first, fresh or not.
fn local_decl_any(db: &Connection, name: Option<&Value>) -> HResult<Option<Value>> {
    let mut statement = db.prepare(
        "select node_id from nodes where local_services_json is not null \
         order by last_seen_at desc",
    )?;
    let nodes: Vec<rusqlite::types::Value> = statement
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    for node in nodes {
        let json: Option<String> = db
            .query_row(
                "select local_services_json from nodes where node_id = ?",
                [&node],
                |r| r.get(0),
            )
            .ok()
            .flatten();
        let Some(Ok(list)) = json.map(|j| serde_json::from_str::<Value>(&j)) else {
            continue;
        };
        let Value::Array(list) = list else { continue };
        for entry in list {
            if opt(&entry, "name")? == name {
                return Ok(Some(entry));
            }
        }
    }
    Ok(None)
}

/// `health_path_for_profile`: the declared path for a local service, else
/// the engine default.
pub fn health_path_for_profile(db: &Connection, profile: Option<&Value>) -> HResult<String> {
    let empty = Value::Null;
    let profile = profile.unwrap_or(&empty);
    if opt(profile, "binary")?.and_then(Value::as_str) == Some("local") {
        let decl = local_decl_any(db, opt(profile, "local_service")?)?;
        let path = match &decl {
            Some(decl) => opt(decl, "health_path")?.map(concat),
            None => None,
        };
        return Ok(path.unwrap_or_else(|| "/health".to_owned()));
    }
    Ok(health_path_for(opt(profile, "binary")?).to_owned())
}

#[derive(Clone, Debug)]
pub(crate) struct Target {
    pub(crate) host: String,
    pub(crate) port: Value,
}

/// Short-TTL cache of live profile -> [`Target`] resolutions for the
/// `/v1/llama/{profile}/*` hot path. Only positive resolutions are cached;
/// misses always query agents so cold starts and newly spawned services
/// are seen immediately, and stale entries are invalidated on stop/reap or
/// upstream TCP connect failure.
#[derive(Default)]
pub struct TargetCache {
    entries: std::sync::Mutex<std::collections::HashMap<String, (Target, tokio::time::Instant)>>,
}

impl TargetCache {
    fn lock(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, (Target, tokio::time::Instant)>>
    {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn get(&self, profile: &str, ttl: Duration) -> Option<Target> {
        if ttl.is_zero() {
            return None;
        }
        let mut map = self.lock();
        if let Some((target, fetched_at)) = map.get(profile) {
            if fetched_at.elapsed() < ttl {
                return Some(target.clone());
            }
            map.remove(profile);
        }
        None
    }

    pub(crate) fn put(&self, profile: &str, target: Target) {
        self.lock()
            .insert(profile.to_owned(), (target, tokio::time::Instant::now()));
    }

    pub fn invalidate(&self, profile: &str) {
        self.lock().remove(profile);
    }

    pub fn clear(&self) {
        self.lock().clear();
    }
}

/// `find_service_for_profile`: the first live (`alive == true`) service
/// with this profile, asking agents concurrently and scanning in registry order.
pub(crate) async fn find_service_for_profile(
    app: &Arc<App>,
    profile_name: &str,
) -> HResult<Option<Target>> {
    Ok(find_service_or_listing(app, profile_name).await?.0)
}

/// [`find_service_for_profile`], and whether any agent asked lists a
/// service under that name at all, alive or not (C77, #40: such a name is
/// not unknown, whatever the profile store says).
pub(crate) async fn find_service_or_listing(
    app: &Arc<App>,
    profile_name: &str,
) -> HResult<(Option<Target>, bool)> {
    let mut listed = false;
    let agents = list_all_agents(&app.db(), app.config.stale_node_seconds)?;
    let mut tasks = tokio::task::JoinSet::new();
    for (index, (_, agent_url)) in agents.iter().enumerate() {
        let app = Arc::clone(app);
        let url = format!("{agent_url}/services");
        tasks.spawn(async move { (index, agent_get(&app, &url).await) });
    }
    let mut responses: Vec<Option<client::Response>> = vec![None; agents.len()];
    while let Some(joined) = tasks.join_next().await {
        if let Ok((index, Ok(response))) = joined {
            responses[index] = Some(response);
        }
    }
    for ((_, agent_url), maybe_resp) in agents.into_iter().zip(responses) {
        let Some(response) = maybe_resp else {
            continue;
        };
        if !(200..300).contains(&response.status) {
            continue;
        }
        let Ok(Value::Array(entries)) = serde_json::from_str::<Value>(&response.body) else {
            continue;
        };
        let matched = (|| -> HResult<Option<Value>> {
            for e in &entries {
                if opt(e, "profile")?.and_then(Value::as_str) == Some(profile_name) {
                    listed = true;
                    if opt(e, "alive")? == Some(&Value::Bool(true)) {
                        return Ok(Some(field(e, "port")?.clone()));
                    }
                }
            }
            Ok(None)
        })();
        // A malformed listing counts as an unreachable agent in the release.
        if let Ok(Some(port)) = matched {
            let target = Target {
                host: extract_host(&agent_url).to_owned(),
                port,
            };
            return Ok((Some(target), true));
        }
    }
    Ok((None, listed))
}

pub(crate) fn alias_from(path: &str, prefix: &str) -> Option<String> {
    if path.len() <= prefix.len() {
        return None;
    }
    let raw = &path[prefix.len()..];
    Some(raw.split('/').next().unwrap_or("").to_owned())
}

/// `GET /resolve/{p}`: the alias is the first segment of the path, without
/// the query (C79, #21; v0.9.7 resolves `p?x=1`).
pub async fn resolve(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    resolve_target(app, req.route_path()).await
}

/// Resolve the alias in `target` (`/resolve/{alias}[/...]`), taken as is.
/// MCP `resolve_profile` builds it from its `profile` argument, a name in
/// which a `?` is kept, as in v0.9.7.
pub async fn resolve_target(app: &Arc<App>, target: &str) -> HResult<Reply> {
    const MISSING: &str = r#"{"error":"profile required: /resolve/{profile-or-alias}"}"#;
    let Some(alias) = alias_from(target, "/resolve/").filter(|a| !a.is_empty()) else {
        return Ok(Reply::json(400, MISSING));
    };
    let profile_name = resolve_profile_name(&app.db(), &alias)?;
    let Some(target) = find_service_for_profile(app, &profile_name).await? else {
        return Ok(Reply::value(
            404,
            &json!({
                "error": "no running service for profile",
                "profile": profile_name,
                "alias": alias,
            }),
        ));
    };
    let base_url = format!("http://{}:{}", target.host, concat(&target.port));
    Ok(Reply::value(
        200,
        &json!({
            "profile": profile_name,
            "alias": alias,
            "host": target.host,
            "port": target.port,
            "base_url": base_url,
        }),
    ))
}

pub async fn ready(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    // The query is not part of the name (C79, #21).
    let Some(alias) = alias_from(req.route_path(), "/api/ready/") else {
        return Ok(Reply::json(
            400,
            r#"{"error":"profile required: /api/ready/{profile}"}"#,
        ));
    };
    let profile_name = resolve_profile_name(&app.db(), &alias)?;
    let Some(target) = find_service_for_profile(app, &profile_name).await? else {
        return Ok(Reply::value(
            200,
            &json!({"ready": false, "phase": "no-service"}),
        ));
    };
    let health_path = {
        let db = app.db();
        let profile = fetch_profile_by_name(&db, &profile_name)?;
        health_path_for_profile(&db, profile.as_ref())?
    };
    // Workload health is probed directly and without the shared bearer.
    let url = format!(
        "http://{}:{}{}",
        target.host,
        concat(&target.port),
        health_path
    );
    let ready = matches!(
        client::request("GET", &url, &[], None, client::PROBE, client::Reach::Any).await,
        Ok(response) if response.status == 200
    );
    Ok(Reply::value(
        200,
        &json!({
            "ready": ready,
            "phase": if ready { "ready" } else { "loading" },
            "host": target.host,
            "port": target.port,
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_health_paths() {
        assert_eq!(
            health_path_for(Some(&json!("sd-server"))),
            "/sdapi/v1/options"
        );
        assert_eq!(health_path_for(Some(&json!("whisper-server"))), "/");
        assert_eq!(health_path_for(Some(&json!("piper"))), "/");
        assert_eq!(health_path_for(Some(&json!("llama-server"))), "/health");
        assert_eq!(health_path_for(None), "/health");
    }

    #[test]
    fn stop_budget_covers_requested_grace() {
        assert_eq!(stop_timeouts(None).total, Duration::from_secs(60));
        assert_eq!(
            stop_timeouts(Some(&json!(1.5))).total,
            Duration::from_secs(60)
        );
        assert_eq!(
            stop_timeouts(Some(&json!(120))).total,
            Duration::from_secs(150)
        );
        assert_eq!(stop_timeouts(Some(&json!(1e9))).total, MAX_STOP_RPC);
        assert_eq!(
            stop_timeouts(Some(&json!("x"))).total,
            Duration::from_secs(60)
        );
    }

    /// C54: `grace_s` is read like the agent reads it, so a string the
    /// agent drains for 120 s gets the same budget as the number 120.
    #[test]
    fn stop_budget_reads_grace_like_the_agent() {
        let total = |v: Value| stop_timeouts(Some(&v)).total;
        let long = Duration::from_secs(150);
        assert_eq!(total(json!(120)), long);
        for text in [
            "120", "120.0", " 120", "\t\n120", "+120", "1.2e2", "0x78", "0X1.ep6", "0x78p0",
            "120.", "0x3c0p-3",
        ] {
            assert_eq!(total(json!(text)), long, "{text}");
        }
        // Strings the agent refuses (it answers 500) keep the default.
        let default = Duration::from_secs(60);
        for text in [
            "",
            " ",
            "x",
            "120 ",
            "120s",
            "1e",
            "1e+",
            "0x",
            "0xg",
            "0x.",
            "0x1p",
            "0x1p+",
            "inf",
            "-inf",
            "nan",
            "infinity",
            "1e999",
            "0x1p99999",
            "+-1",
            "--1",
            "1,5",
            ".",
            "1_0",
            "١٢٠",
            "12\u{0}0",
        ] {
            assert_eq!(total(json!(text)), default, "{text}");
        }
        // Bools are 1 and 0, like the agent; neither extends the budget.
        assert_eq!(total(json!(true)), default);
        assert_eq!(total(json!(false)), default);
        assert_eq!(grace_seconds(&json!(true)), Some(1.0));
        assert_eq!(grace_seconds(&json!(false)), Some(0.0));
        // Arrays, objects and null are not numbers to the agent either.
        for other in [json!(null), json!([120]), json!({"s": 120})] {
            assert_eq!(grace_seconds(&other), None, "{other}");
            assert_eq!(total(other), default);
        }
    }

    #[test]
    fn strtod_exact_matches_c_strtod_whole_string_parses() {
        // Expected values from glibc strtod (the subnormal pair rounds once).
        let cases: [(&str, Option<f64>); 18] = [
            ("1", Some(1.0)),
            ("-2.5", Some(-2.5)),
            (".5", Some(0.5)),
            ("5.", Some(5.0)),
            ("1E3", Some(1000.0)),
            ("\u{b}\u{c}\r 7", Some(7.0)),
            ("0x10", Some(16.0)),
            ("-0x.8", Some(-0.5)),
            ("0x1p-2", Some(0.25)),
            ("0x1P+4", Some(16.0)),
            ("0x0.0000000000000000000000000000000000001p148", Some(1.0)),
            ("0x1000000000000000000000000000000000000p-148", Some(0.0625)),
            ("4.9e-324", Some(4.9e-324)),
            ("0x1p-1074", Some(4.9e-324)),
            (
                "0x32e4f455aa21db5ed33bp-1101",
                Some(f64::from_bits(1790685861987387)),
            ),
            (
                "0xedcc4ad4e1e36c5e77eb63d93832b67p-1147",
                Some(f64::from_bits(2091693476613915)),
            ),
            ("1 ", None),
            ("0x1.8p1x", None),
        ];
        for (text, want) in cases {
            assert_eq!(strtod_exact(text), want, "{text}");
        }
    }

    #[test]
    fn partial_listing_is_incomplete() {
        let node = json!("n");
        match tag_entries(r#"[{"id":"a"},5,{"id":"b"}]"#, &node) {
            Fetched::Entries { entries, complete } => {
                assert_eq!(entries, vec![json!({"id": "a", "node_id": "n"})]);
                assert!(!complete);
            }
            Fetched::Failed => panic!("expected partial entries"),
        }
        assert!(matches!(tag_entries("{}", &node), Fetched::Failed));
        assert!(matches!(tag_entries("nope", &node), Fetched::Failed));
    }

    /// C28 (old deviation 6; C44): the CP's stop RPC bounds the TCP
    /// connect, and an agent that accepts but never replies gets the full
    /// 60 s deadline (v0.9.7: 20 s), with or without a short `grace_s`.
    #[test]
    fn c28_stop_rpc_bounds_connect_and_waits_60_s() {
        let sixty = Duration::from_secs(60);
        for grace in [None, Some(json!(1.5)), Some(json!("x")), Some(json!(120))] {
            let t = stop_timeouts(grace.as_ref());
            assert_eq!(t.connect, sixty, "{grace:?}");
            assert!(t.connect <= t.total, "{grace:?}");
        }
        assert_eq!(client::AGENT_RPC.connect, sixty);
        assert_eq!(client::AGENT_RPC.total, sixty);
    }

    /// C28: `POST /services/stop` against a hung agent (accepts, reads the
    /// request, never answers) gives up at exactly 60 s on the paused
    /// clock, with the release's 502 shape; an answer at 59 s (past the
    /// release's 20 s) is still relayed.
    #[tokio::test(start_paused = true)]
    async fn c28_stop_rpc_gives_a_hung_agent_the_full_60_s() {
        use crate::llama::fake_workload::{Act, scripted_workload};
        let db = Connection::open_in_memory().unwrap();
        crate::db::init(&db).unwrap();
        let config = crate::config::Config {
            host: "127.0.0.1".into(),
            port: 0,
            data_dir: None,
            stale_node_seconds: 90,
            measure_min_uptime_s: 45,
            auth: Default::default(),
            curl_search_path: None,
        };
        let app = App::new(config, db);
        let stop = |agent: Target| {
            let app = app.clone();
            async move {
                let url = format!("http://{}:{}", agent.host, concat(&agent.port));
                app.db()
                    .execute(
                        "insert or replace into nodes (node_id, hostname, role, hardware_json, \
                         agent_url, registered_at, last_seen_at) \
                         values ('box', 'box', 'gpu', '{}', ?, datetime('now'), datetime('now'))",
                        [url],
                    )
                    .unwrap();
                let body = json!({"id": "svc-1", "node_id": "box"}).to_string();
                let req = Req {
                    method: "POST".into(),
                    path: "/services/stop".into(),
                    authorization: None,
                    raw: body.clone().into_bytes(),
                    headers: Default::default(),
                    body,
                };
                let start = tokio::time::Instant::now();
                let reply = stop_service(&app, &req).await.unwrap();
                (start.elapsed(), reply)
            }
        };

        let (elapsed, reply) = stop(scripted_workload(vec![Act::Hang]).await).await;
        assert_eq!(elapsed, Duration::from_secs(60));
        assert_eq!(reply.status, 502);
        assert_eq!(
            serde_json::from_str::<Value>(&reply.body).unwrap(),
            json!({"error": "agent unreachable: request timed out"})
        );

        let answer = scripted_workload(vec![
            Act::Wait(Duration::from_secs(59)),
            Act::Send(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                  Content-Length: 16\r\n\r\n{\"stopped\":true}",
            ),
        ])
        .await;
        let (elapsed, reply) = stop(answer).await;
        assert_eq!(elapsed, Duration::from_secs(59));
        assert_eq!(reply.status, 200, "{}", reply.body);
        assert_eq!(reply.body, r#"{"stopped":true}"#);
    }
}
