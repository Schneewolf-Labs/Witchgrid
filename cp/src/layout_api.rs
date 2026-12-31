//! Declarative layout over HTTP, following the v0.9.7 `cp/cp.hml`
//! "declarative layout" section: `GET /api/layout`, `POST
//! /api/layout/plan`, `POST /api/layout/apply` and `GET
//! /api/layout/runs/{id}` (`layout_snapshot`, `layout_fetch_node`,
//! `current_units_from`, `current_instance`, `layout_build`,
//! `layout_plan_now`, `layout_document`, `write_profile`, `run_set`,
//! `agent_stop_verified`, `health_timeout_for`, `layout_start`,
//! `measured_now`, `find_entry_in_snap`, `layout_rollback`,
//! `layout_exec_step`, `layout_apply_task`, `layout_apply_run`,
//! `run_row_obj` and the handlers).
//!
//! Apply is asynchronous as in the release: the handler records a
//! `layout_runs` row, starts the run in the background, and polls the row
//! once a second for up to `wait_s` (900) seconds. A finished run answers
//! 200 (`done`/`noop`) or 409 (`failed`/`rolled_back`); one still going
//! answers 202 with a note to poll `GET /api/layout/runs/{id}`. Unlike the
//! release, every input (`wait_s`, `health_timeout_s` included) is checked
//! before the row exists (C67, C69), and rows a previous process left
//! `running` are finished at startup (`db::finish_interrupted_layout_runs`,
//! C68).

use std::sync::Arc;
use std::time::{Duration, Instant};

use rusqlite::Connection;
use rusqlite::types::Value as Sql;
use serde_json::{Map, Value, json};

use crate::App;
use crate::db::iso_now;
use crate::fingerprint::{canonical_json, drop_nulls};
use crate::hjson::HValue;
use crate::http::{Reply, Req};
use crate::hval::{self, HResult, Internal, bind, concat, opt, req as field};
use crate::layout::{
    self, CurrentUnit, DesiredUnit, Member, OMap, PatchStep, PlanInput, Share, gpu_key, ival,
    merge_patch, sorted_ints, validate_layout_request,
};
use crate::lora_share;
use crate::placement::{extract_port, local_decl_on_node, rows};
use crate::profile_vram::{
    SharedMember, default_startup_s, estimate_service, estimate_shared, profile_fp_of,
    profile_vram_row, record_startup_s, with_recorded_peak,
};
use crate::profiles::{fetch_profile_by_name, parse_body, validate_profile};
use crate::registry::{extract_host, lookup_agent};
use crate::rpc;
use crate::services::health_path_for_profile;

const DEFAULT_MARGIN_MB: i64 = 512;
const HEALTH_TIMEOUT_S: i64 = 300;
const SETTLE: Duration = Duration::from_secs(1);
/// Replans tolerated per apply before giving up (each step replans once).
const MAX_ITERATIONS: usize = 60;
const DEFAULT_WAIT_S: i64 = 900;
/// Bounds of a request's `health_timeout_s` (C69): above any real cold
/// start (a WAN cold start is ~270 s), and one step can never hold a run
/// (and the busy guard) for more than an hour.
const HEALTH_TIMEOUT_MIN_S: i64 = 1;
const HEALTH_TIMEOUT_MAX_S: i64 = 3600;
/// Measured usage this far above the projection is reported as drift.
const DRIFT_MB: i64 = 512;
const RUNS_PREFIX: &str = "/api/layout/runs/";

fn json_reply(status: u16, body: &Value) -> Reply {
    Reply::value(status, body).header("content-type", "application/json")
}

fn error(message: impl Into<String>) -> Value {
    json!({"error": message.into()})
}

fn starts_shared(value: Option<&Value>) -> bool {
    value.is_some_and(|v| concat(v).starts_with("shared:"))
}

/// `(e?.state ?? "running") == "running"`.
fn is_running(e: &Value) -> HResult<bool> {
    Ok(opt(e, "state")?.is_none_or(|s| s.as_str() == Some("running")))
}

fn is_stale(e: &Value) -> HResult<bool> {
    Ok(opt(e, "stale")? == Some(&Value::Bool(true)))
}

/// Hemlock `==` for two scalars: numbers compare by value.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        _ => a == b,
    }
}

// ── snapshot ──────────────────────────────────────────────────────────

/// One live node, measured now.
#[derive(Clone, Debug)]
pub struct SnapNode {
    pub node_id: Value,
    pub agent_url: String,
    pub reachable: bool,
    pub measured: bool,
    /// `{index, name, total_mb, used_mb, free_mb, other_mb}` objects.
    pub gpus: Vec<Value>,
    pub services: Vec<Value>,
    pub ram_total_mb: Option<i64>,
    pub ram_free_mb: Option<i64>,
}

impl SnapNode {
    fn id(&self) -> String {
        concat(&self.node_id)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub nodes: Vec<SnapNode>,
}

impl Snapshot {
    fn node(&self, node_id: &str) -> Option<&SnapNode> {
        self.nodes.iter().find(|n| n.id() == node_id)
    }
}

fn list_of(value: Value) -> Vec<Value> {
    match value {
        Value::Array(items) => items,
        _ => Vec::new(),
    }
}

/// `layout_fetch_node`: GET `/vram` (fresh attribution) then GET
/// `/services` (a 2xx answer is cached as the node's last good listing).
async fn fetch_node(
    app: &Arc<App>,
    node_id: &Value,
    agent_url: &str,
) -> (Option<Value>, Option<Value>) {
    let mut vram = None;
    if let Ok(r) = rpc::get_fast(app, &format!("{agent_url}/vram")).await
        && r.status == 200
        && let Ok((_, parsed)) = parse_body(&r.body)
    {
        vram = Some(parsed);
    }
    let mut services = None;
    if let Ok(r) = rpc::get_fast(app, &format!("{agent_url}/services")).await
        && rpc::is_2xx(&r)
        && let Ok((_, parsed)) = parse_body(&r.body)
    {
        services = Some(parsed);
        if let Ok(key) = bind(node_id) {
            let _ = app.db().execute(
                "insert into node_services_cache (node_id, body, fetched_at) \
                 values (?, ?, datetime('now')) on conflict(node_id) do update set \
                 body = excluded.body, fetched_at = excluded.fetched_at",
                (key, &r.body),
            );
        }
    }
    (vram, services)
}

fn cached_services(db: &Connection, node_id: &Value) -> HResult<Vec<Value>> {
    let body: Option<String> = db
        .query_row(
            "select body from node_services_cache where node_id = ?",
            [bind(node_id)?],
            |r| r.get(0),
        )
        .ok();
    Ok(body
        .and_then(|b| parse_body(&b).ok())
        .map(|(_, v)| list_of(v))
        .unwrap_or_default())
}

fn num(value: Option<&Value>) -> HResult<f64> {
    match value {
        Some(v) => crate::gguf::to_f64(v),
        None => Err(Internal("arithmetic on null".into())),
    }
}

/// `layout_snapshot`: every node with an agent URL seen within the stale
/// window (operator state is not consulted), ordered by `node_id`.
pub async fn snapshot(app: &Arc<App>) -> HResult<Snapshot> {
    let found = rows(
        &app.db(),
        "select node_id, agent_url, hardware_json, state from nodes where agent_url is not null \
         and last_seen_at > datetime('now', ?) order by node_id asc",
        vec![Sql::Text(format!(
            "-{} seconds",
            app.config.stale_node_seconds
        ))],
    )?;
    let mut nodes = Vec::new();
    for row in found {
        let node_id = field(&row, "node_id")?.clone();
        let agent_url = concat(field(&row, "agent_url")?);
        let (vram, services) = fetch_node(app, &node_id, &agent_url).await;
        let hw = row
            .get("hardware_json")
            .and_then(Value::as_str)
            .and_then(|t| parse_body(t).ok())
            .map_or_else(|| json!({}), |(_, v)| v);
        let reachable = services.is_some();
        let services = match services {
            Some(listing) => list_of(listing),
            None => cached_services(&app.db(), &node_id)?,
        };
        let mut gpus = Vec::new();
        let measured_gpus = match &vram {
            Some(v) => opt(v, "gpus")?.cloned().map(list_of).unwrap_or_default(),
            None => Vec::new(),
        };
        if !measured_gpus.is_empty() {
            for g in &measured_gpus {
                gpus.push(json!({
                    "index": field(g, "index")?,
                    "name": opt(g, "name")?,
                    "total_mb": field(g, "total_mb")?,
                    "used_mb": field(g, "used_mb")?,
                    "free_mb": field(g, "free_mb")?,
                    "other_mb": field(g, "other_mb")?,
                }));
            }
        } else if let Some(list) = opt(&hw, "gpus")? {
            for g in list_of(list.clone()) {
                let used = match opt(&g, "used_mb")? {
                    Some(u) => u.clone(),
                    None => {
                        let total = num(Some(field(&g, "total_mb")?))?;
                        let free = num(Some(field(&g, "free_mb")?))?;
                        json!((total - free) as i64)
                    }
                };
                let index_key = concat(field(&g, "index")?);
                let mut svc_mb = 0;
                for e in &services {
                    if let Some(map) = opt(e, "vram_mb")?
                        && let Some(mb) = opt(map, &index_key)?
                    {
                        svc_mb += hval::to_i64(mb)?;
                    }
                }
                let other = (ival(&used) - svc_mb).max(0);
                gpus.push(json!({
                    "index": field(&g, "index")?,
                    "name": opt(&g, "name")?,
                    "total_mb": field(&g, "total_mb")?,
                    "used_mb": used,
                    "free_mb": field(&g, "free_mb")?,
                    "other_mb": other,
                }));
            }
        }
        let ram_total_mb = opt(&hw, "ram_total_mb")?
            .and_then(|v| hval::to_i64(v).ok())
            .filter(|&mb| mb > 0);
        let ram_free_mb = opt(&hw, "ram_free_mb")?
            .and_then(|v| hval::to_i64(v).ok())
            .filter(|&mb| mb >= 0);
        nodes.push(SnapNode {
            node_id,
            agent_url,
            reachable,
            measured: vram.is_some(),
            gpus,
            services,
            ram_total_mb,
            ram_free_mb,
        });
    }
    Ok(Snapshot { nodes })
}

// ── planner inputs from a snapshot ────────────────────────────────────

fn share_of(value: Option<&Value>) -> HResult<Share> {
    let get = |k: &str| -> HResult<i64> {
        match value {
            Some(v) => opt(v, k)?.map_or(Ok(0), hval::to_i64),
            None => Ok(0),
        }
    };
    let adapters = match value {
        Some(v) => opt(v, "adapters")?
            .cloned()
            .map(list_of)
            .unwrap_or_default(),
        None => Vec::new(),
    };
    Ok(Share {
        adapters,
        slots: get("slots")?,
        ctx_per_slot: get("ctx_per_slot")?,
    })
}

fn mb_of(e: &Value) -> HResult<OMap<i64>> {
    Ok(opt(e, "vram_mb")?.map_or_else(OMap::new, OMap::from_value))
}

fn gpus_of(e: &Value) -> HResult<Value> {
    Ok(opt(e, "gpus")?.cloned().unwrap_or_else(|| json!([])))
}

/// `current_units_from(snap)`: planner `current` units, `fixed` memory and
/// GPU capacities.
fn current_units(
    db: &Connection,
    snap: &Snapshot,
) -> HResult<(Vec<CurrentUnit>, OMap<i64>, OMap<i64>)> {
    let mut units: Vec<CurrentUnit> = Vec::new();
    let mut fixed = OMap::new();
    let mut capacity = OMap::new();
    for n in &snap.nodes {
        let node = n.id();
        for g in &n.gpus {
            let key = gpu_key(&node, &concat(field(g, "index")?));
            capacity.set(&key, ival(field(g, "total_mb")?));
            fixed.set(&key, opt(g, "other_mb")?.map_or(0, ival));
        }
        let mut servers: Vec<(String, usize)> = Vec::new();
        for e in &n.services {
            if is_stale(e)? {
                continue;
            }
            let state = opt(e, "state")?.map_or_else(|| "running".to_owned(), concat);
            if state == "failed" {
                continue;
            }
            let id = concat(field(e, "id")?);
            if state == "stopping" {
                units.push(CurrentUnit {
                    uid: id,
                    kind: "stopping".into(),
                    node_id: node.clone(),
                    gpus: gpus_of(e)?,
                    mb: mb_of(e)?,
                    group: Value::Null,
                    config: None,
                    ports: vec![field(e, "port")?.clone()],
                    members: Vec::new(),
                });
                continue;
            }
            let sh = opt(e, "shared")?;
            let role = match sh {
                Some(sh) => opt(sh, "role")?.cloned(),
                None => None,
            };
            if role.as_ref().and_then(Value::as_str) == Some("member") {
                continue;
            }
            if role.as_ref().and_then(Value::as_str) == Some("server") {
                servers.push((id.clone(), units.len()));
                units.push(CurrentUnit {
                    uid: id,
                    kind: "shared".into(),
                    node_id: node.clone(),
                    gpus: gpus_of(e)?,
                    mb: mb_of(e)?,
                    group: match sh {
                        Some(sh) => opt(sh, "group")?.cloned().unwrap_or(Value::Null),
                        None => Value::Null,
                    },
                    config: Some(share_of(sh)?),
                    ports: Vec::new(),
                    members: Vec::new(),
                });
                continue;
            }
            let profile = concat(field(e, "profile")?);
            let fp = opt(e, "profile_fp")?.map(concat).unwrap_or_default();
            let gpus = gpus_of(e)?;
            let mb = with_recorded_peak(db, &profile, &fp, &gpus, mb_of(e)?)?;
            units.push(CurrentUnit {
                uid: id.clone(),
                kind: "service".into(),
                node_id: node.clone(),
                gpus,
                mb,
                group: Value::Null,
                config: None,
                ports: Vec::new(),
                members: vec![Member {
                    profile,
                    port: field(e, "port")?.clone(),
                    id: json!(id),
                    fp,
                    model_path: opt(e, "model_path")?.cloned().unwrap_or(Value::Null),
                    share: None,
                    startup_s: None,
                }],
            });
        }
        for e in &n.services {
            let sh = opt(e, "shared")?;
            let role = match sh {
                Some(sh) => opt(sh, "role")?.and_then(Value::as_str).map(str::to_owned),
                None => None,
            };
            if is_stale(e)?
                || role.as_deref() != Some("member")
                || opt(e, "state")?.and_then(Value::as_str) != Some("running")
            {
                continue;
            }
            let server_id = match sh {
                Some(sh) => opt(sh, "server_id")?.map(concat),
                None => None,
            };
            let Some(&(_, index)) = servers
                .iter()
                .rev()
                .find(|(id, _)| Some(id) == server_id.as_ref())
            else {
                continue;
            };
            let name = field(e, "profile")?;
            let profile = fetch_profile_by_name(db, name)?.map(|p| p.to_serde());
            let share = profile.as_ref().and_then(|p| {
                let adapters = sh
                    .and_then(|s| s.get("adapters"))
                    .filter(|a| !a.is_null())
                    .cloned()
                    .map(list_of)
                    .unwrap_or_default();
                Some(Share {
                    adapters,
                    slots: lora_share::member_slots(p).ok()?,
                    ctx_per_slot: lora_share::member_ctx_per_slot(p).ok()?,
                })
            });
            let id = field(e, "id")?.clone();
            units[index].members.push(Member {
                profile: concat(name),
                port: field(e, "port")?.clone(),
                id,
                fp: opt(e, "profile_fp")?.map(concat).unwrap_or_default(),
                model_path: opt(e, "model_path")?.cloned().unwrap_or(Value::Null),
                share,
                startup_s: None,
            });
        }
    }
    Ok((units, fixed, capacity))
}

struct Instance {
    node_id: String,
    port: Value,
}

/// `current_instance(snap, profile)`: the first fresh running instance.
fn current_instance(snap: &Snapshot, profile: &str) -> HResult<Option<Instance>> {
    for n in &snap.nodes {
        for e in &n.services {
            if is_stale(e)? || opt(e, "profile")?.and_then(Value::as_str) != Some(profile) {
                continue;
            }
            if !is_running(e)? {
                continue;
            }
            return Ok(Some(Instance {
                node_id: n.id(),
                port: field(e, "port")?.clone(),
            }));
        }
    }
    Ok(None)
}

// ── build ─────────────────────────────────────────────────────────────

/// What a plan needs from a request body and a snapshot.
pub struct Build {
    input: PlanInput,
    /// name → (stored profile, new profile) for every profile that changes.
    patches: OMap<(HValue, HValue)>,
    estimates: Vec<Value>,
    notes: Vec<String>,
    desired_doc: Vec<Value>,
    keep: bool,
    margin: i64,
}

fn strip_meta(profile: &HValue) -> HValue {
    match profile {
        HValue::Obj(fields) => HValue::Obj(
            fields
                .iter()
                .filter(|(k, _)| k != "__name" && k != "__version")
                .cloned()
                .collect(),
        ),
        other => other.clone(),
    }
}

fn no_pin() -> HValue {
    HValue::Obj(vec![("pin".into(), HValue::Null)])
}

fn ints(list: &[i64]) -> Value {
    Value::Array(list.iter().map(|i| json!(i)).collect())
}

struct SharedGroup {
    group: String,
    node_id: String,
    gpus: Vec<i64>,
    members: Vec<(String, HValue, Value, Member)>,
}

/// `layout_build(body, snap)`: `Err((status, message))` for a refused
/// request.
fn build(db: &Connection, body: &HValue, snap: &Snapshot) -> HResult<Result<Build, (u16, String)>> {
    let view = body.to_serde();
    if let Some(message) = validate_layout_request(&view) {
        return Ok(Err((400, message)));
    }
    let margin = opt(&view, "margin_mb")?.map_or(Ok(DEFAULT_MARGIN_MB), hval::to_i64)?;
    let keep = opt(&view, "keep_unlisted")?.is_none_or(|v| *v == Value::Bool(true));
    let want_pin = opt(&view, "pin")?.is_none_or(|v| *v == Value::Bool(true));
    let patches_in = body
        .field("profile_patches")
        .cloned()
        .unwrap_or(HValue::Obj(Vec::new()));

    for n in &snap.nodes {
        if !n.reachable {
            return Ok(Err((
                503,
                format!(
                    "node {} is live but its agent didn't answer; its services are unknown, so \
                     no plan is safe. Retry when it answers.",
                    n.id()
                ),
            )));
        }
    }
    // Effective profiles: current ⊕ patch (⊕ pin, below).
    let desired = match view.get("desired") {
        Some(Value::Array(items)) => items.clone(),
        _ => Vec::new(),
    };
    let mut names: Vec<String> = desired.iter().map(|e| concat(&e["profile"])).collect();
    if let HValue::Obj(fields) = &patches_in {
        for (k, _) in fields {
            if !names.contains(k) {
                names.push(k.clone());
            }
        }
    }
    let mut cur: OMap<HValue> = OMap::new();
    let mut eff: OMap<HValue> = OMap::new();
    for name in &names {
        let Some(p) = fetch_profile_by_name(db, &json!(name))? else {
            return Ok(Err((
                400,
                format!("unknown profile '{name}' (create it with POST /api/profiles first)"),
            )));
        };
        let stored = strip_meta(&p);
        let mut next = stored.clone();
        if let HValue::Obj(fields) = &patches_in
            && let Some((_, patch)) = fields.iter().find(|(k, _)| k == name)
        {
            if !matches!(patch, HValue::Obj(_)) {
                return Ok(Err((
                    400,
                    format!("profile_patches.{name} must be an object"),
                )));
            }
            next = merge_patch(&stored, patch);
        }
        cur.set(name, stored);
        eff.set(name, next);
    }

    // Desired entries → resolved ports, members.
    let mut doc = Vec::new();
    let mut units: Vec<DesiredUnit> = Vec::new();
    let mut groups: OMap<SharedGroup> = OMap::new();
    let mut estimates = Vec::new();
    let mut notes = Vec::new();
    let mut cpu_ram_needed: OMap<i64> = OMap::new();
    for e in &desired {
        let name = concat(&e["profile"]);
        let node_name = concat(&e["node_id"]);
        let mut p = eff.get(&name).cloned().unwrap_or(HValue::Null);
        let Some(n) = snap.node(&node_name) else {
            return Ok(Err((
                400,
                format!("node '{node_name}' (for {name}) is not live"),
            )));
        };
        let wanted = list_of(e["gpus"].clone());
        for gi in &wanted {
            let mut found = false;
            for g in &n.gpus {
                if same(field(g, "index")?, gi) {
                    found = true;
                }
            }
            if !found {
                return Ok(Err((
                    400,
                    format!("{node_name} has no GPU {} (for {name})", concat(gi)),
                )));
            }
        }
        let pv = p.to_serde();
        let mut port = opt(e, "port")?.cloned();
        if port.is_none()
            && let Some(ci) = current_instance(snap, &name)?
            && ci.node_id == node_name
            && !ci.port.is_null()
        {
            port = Some(ci.port);
        }
        if port.is_none()
            && let Some(pin) = opt(&pv, "pin")?
        {
            port = opt(pin, "port")?.cloned();
        }
        if port.is_none() {
            port = opt(&pv, "default_port")?.cloned();
        }
        if port.is_none() && opt(&pv, "binary")?.and_then(Value::as_str) == Some("local") {
            let decl = local_decl_on_node(db, &n.node_id, opt(&pv, "local_service")?)?;
            port = match decl {
                Some(d) => opt(&d, "port")?.cloned(),
                None => None,
            };
        }
        let Some(port) = port else {
            return Ok(Err((
                400,
                format!("{name}: no port (give port, or set the profile's default_port)"),
            )));
        };
        if same(&port, &json!(extract_port(&n.agent_url)?)) {
            return Ok(Err((
                400,
                format!("{name}: port {} is the agent's own port", concat(&port)),
            )));
        }
        let port_i = hval::to_i64(&port)?;
        let gs = sorted_ints(&Value::Array(wanted.clone()));
        if want_pin {
            let mut pinned = merge_patch(&p, &no_pin());
            pinned
                .set(
                    "pin",
                    HValue::Obj(vec![
                        ("node_id".into(), HValue::Str(node_name.clone())),
                        (
                            "gpus".into(),
                            HValue::Arr(gs.iter().map(|g| HValue::Int(*g)).collect()),
                        ),
                        ("port".into(), HValue::Int(port_i)),
                    ]),
                )
                .map_err(Internal)?;
            eff.set(&name, pinned.clone());
            p = pinned;
        }
        let pv = p.to_serde();
        if let Some(invalid) = validate_profile(&pv, true)? {
            return Ok(Err((400, format!("{name}: {invalid}"))));
        }
        doc.push(json!({"profile": name, "node_id": node_name, "gpus": gs, "port": port_i}));
        let mut startup = default_startup_s(db, &pv, &n.node_id)?;
        if let Some(row) = profile_vram_row(db, &name)?
            && let Some(s) = row.startup_s
        {
            startup = s;
        }
        let mut member = Member {
            profile: name.clone(),
            port: json!(port_i),
            id: Value::Null,
            fp: profile_fp_of(&p)?,
            model_path: Value::Null,
            share: None,
            startup_s: Some(startup),
        };
        if lora_share::is_sharing_profile(&pv)? && !gs.is_empty() {
            let model = match opt(&pv, "model_alias")?.or(opt(&pv, "default_model")?) {
                Some(m) => concat(m),
                None => String::new(),
            };
            let group = concat(field(&pv, "share_group")?);
            let key = format!(
                "{group}|{node_name}|{}|{model}",
                HValue::from_serde(&ints(&gs)).stringify()
            );
            if !groups.has(&key) {
                groups.set(
                    &key,
                    SharedGroup {
                        group: group.clone(),
                        node_id: node_name.clone(),
                        gpus: gs.clone(),
                        members: Vec::new(),
                    },
                );
            }
            member.share = (|| -> Option<Share> {
                let adapters = lora_share::profile_adapters(&pv).ok()?;
                Some(Share {
                    adapters: adapters.into_iter().map(Value::String).collect(),
                    slots: lora_share::member_slots(&pv).ok()?,
                    ctx_per_slot: lora_share::member_ctx_per_slot(&pv).ok()?,
                })
            })();
            if let Some(g) = groups.get_mut(&key) {
                g.members.push((name.clone(), p.clone(), e.clone(), member));
            }
            continue;
        }
        let est = estimate_service(db, &name, &p, e, &n.node_id, &gs)?;
        if let Some(note) = &est.note {
            notes.push(note.clone());
        }
        if gs.is_empty()
            && let Some(ram_mb) = crate::profile_vram::cpu_ram_estimate_mb(db, &n.node_id, &pv)?
        {
            let prev = cpu_ram_needed.get(&node_name).copied().unwrap_or(0);
            cpu_ram_needed.set(&node_name, prev + ram_mb);
        }
        estimates.push(json!({
            "profiles": [name], "node_id": node_name, "gpus": gs, "mb": est.mb,
            "total_mb": layout::mb_total(&est.mb), "source": est.source,
        }));
        units.push(DesiredUnit {
            uid: name.clone(),
            kind: "service".into(),
            node_id: node_name.clone(),
            gpus: gs,
            mb: OMap::from_value(&est.mb),
            mb_raw: est.mb,
            source: json!(est.source),
            group: Value::Null,
            members: vec![member],
        });
    }
    // Guard against OOM-ing CPU-only or unified-memory nodes when desired
    // `gpus: []` workloads exceed reported system RAM (minus margin).
    for (node_name, needed_mb) in cpu_ram_needed.iter() {
        if let Some(n) = snap.node(node_name)
            && let Some(ram_total_mb) = n.ram_total_mb
        {
            let budget = (ram_total_mb - margin).max(0);
            if *needed_mb > budget {
                return Ok(Err((
                    409,
                    format!(
                        "CPU RAM overflow on {node_name}: desired CPU workloads need ~{needed_mb} MB \
                         but node has {ram_total_mb} MB RAM ({budget} MB usable after {margin} MB margin)"
                    ),
                )));
            }
            if let Some(ram_free_mb) = n.ram_free_mb {
                let free_budget = (ram_free_mb - margin).max(0);
                if *needed_mb > free_budget {
                    notes.push(format!(
                        "{node_name} CPU workloads need ~{needed_mb} MB vs {ram_free_mb} MB currently free RAM \
                         (total {ram_total_mb} MB; existing processes may free memory during stops)"
                    ));
                }
            }
        }
    }
    for (key, g) in groups.iter() {
        let members: Vec<SharedMember> = g
            .members
            .iter()
            .map(|(name, profile, entry, _)| SharedMember {
                name,
                profile,
                entry,
            })
            .collect();
        let est = estimate_shared(db, &g.group, &members, &json!(g.node_id), &g.gpus)?;
        if let Some(note) = &est.note {
            notes.push(note.clone());
        }
        let names: Vec<&String> = g.members.iter().map(|m| &m.0).collect();
        estimates.push(json!({
            "profiles": names, "shared_group": g.group, "node_id": g.node_id, "gpus": g.gpus,
            "mb": est.mb, "total_mb": layout::mb_total(&est.mb), "source": est.source,
        }));
        units.push(DesiredUnit {
            uid: format!("shared:{key}"),
            kind: "shared".into(),
            node_id: g.node_id.clone(),
            gpus: g.gpus.clone(),
            mb: OMap::from_value(&est.mb),
            mb_raw: est.mb,
            source: json!(est.source),
            group: json!(g.group),
            members: g.members.iter().map(|m| m.3.clone()).collect(),
        });
    }

    // keep_unlisted: false + pin: true — the layout owns the pins. A
    // running profile it stops loses its pin.
    if !keep && want_pin {
        for n in &snap.nodes {
            for e in &n.services {
                let Some(pn) = opt(e, "profile")? else {
                    continue;
                };
                let pn_text = concat(pn);
                if names.contains(&pn_text) || starts_shared(Some(pn)) {
                    continue;
                }
                if is_stale(e)? || !is_running(e)? {
                    continue;
                }
                let Some(stored) = fetch_profile_by_name(db, pn)? else {
                    continue;
                };
                if stored.field("pin").is_none() {
                    continue;
                }
                names.push(pn_text.clone());
                let stored = strip_meta(&stored);
                eff.set(&pn_text, merge_patch(&stored, &no_pin()));
                cur.set(&pn_text, stored);
            }
        }
    }

    // Patch steps: profiles whose stored JSON changes.
    let mut patch_steps = Vec::new();
    let mut patches = OMap::new();
    for name in &names {
        let (Some(old), Some(new)) = (cur.get(name), eff.get(name)) else {
            continue;
        };
        if canonical_json(&drop_nulls(new)) == canonical_json(&drop_nulls(old)) {
            continue;
        }
        let given = match &patches_in {
            HValue::Obj(fields) => fields
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone()),
            _ => None,
        }
        .filter(|v| *v != HValue::Null)
        .unwrap_or(HValue::Obj(Vec::new()));
        let mut shown = given.json_tree();
        if want_pin && let Some(pin) = new.field("pin") {
            shown.set("pin", pin.clone()).map_err(Internal)?;
        } else if want_pin && old.field("pin").is_some() && new.field("pin").is_none() {
            shown.set("pin", HValue::Null).map_err(Internal)?;
        }
        let restart = profile_fp_of(new)? != profile_fp_of(old)?;
        patch_steps.push(PatchStep {
            profile: name.clone(),
            patch: shown.to_serde(),
            restart,
        });
        patches.set(name, (old.clone(), new.clone()));
    }

    let (current, fixed, capacity) = current_units(db, snap)?;
    let input = PlanInput {
        margin_mb: Some(margin),
        keep_unlisted: Some(keep),
        capacity,
        fixed,
        current,
        desired: units,
        patches: patch_steps,
    };
    Ok(Ok(Build {
        input,
        patches,
        estimates,
        notes,
        desired_doc: doc,
        keep,
        margin,
    }))
}

struct Planned {
    status: u16,
    plan: Value,
    build: Option<Build>,
    snap: Snapshot,
}

/// `layout_plan_now(body)`: snapshot, build, plan.
async fn plan_now(app: &Arc<App>, body: &HValue) -> HResult<Planned> {
    let snap = snapshot(app).await?;
    let built = build(&app.db(), body, &snap)?;
    let b = match built {
        Err((status, message)) => {
            return Ok(Planned {
                status,
                plan: json!({"ok": false, "error": message}),
                build: None,
                snap,
            });
        }
        Ok(b) => b,
    };
    let mut plan = layout::plan_layout(&b.input);
    let ok = plan["ok"] == json!(true);
    if ok && let Some(steps) = plan.get("steps").and_then(Value::as_array) {
        let db = app.db();
        for step in steps {
            let op = step.get("op").and_then(Value::as_str).unwrap_or_default();
            if op != "start" && op != "restart" {
                continue;
            }
            let Some(node_id) = step.get("node_id").and_then(Value::as_str) else {
                continue;
            };
            let target_gpus = crate::reservations::extract_gpu_indices(step.get("gpus"));
            if let Some(res) =
                crate::reservations::blocking_reservation(&db, node_id, &target_gpus)?
            {
                let profile = step
                    .get("profile")
                    .and_then(Value::as_str)
                    .unwrap_or("service");
                let msg = format!(
                    "cannot {op} {profile} on {node_id}: {}",
                    crate::reservations::format_block_reason(node_id, &res)
                );
                return Ok(Planned {
                    status: 409,
                    plan: json!({
                        "ok": false,
                        "error": msg,
                        "reservation": res.to_json(),
                    }),
                    build: None,
                    snap,
                });
            }
        }
    }
    if let Value::Object(map) = &mut plan {
        map.insert("estimates".into(), Value::Array(b.estimates.clone()));
        let mut warnings = match map.remove("warnings") {
            Some(Value::Array(w)) => w,
            _ => Vec::new(),
        };
        warnings.extend(b.notes.iter().map(|n| json!(n)));
        map.insert("warnings".into(), Value::Array(warnings));
        map.insert(
            "layout".into(),
            json!({"desired": b.desired_doc, "keep_unlisted": b.keep, "margin_mb": b.margin}),
        );
    }
    Ok(Planned {
        status: if ok { 200 } else { 409 },
        plan,
        build: Some(b),
        snap,
    })
}

// ── GET /api/layout ───────────────────────────────────────────────────

/// `layout_document(snap)`: the fleet as a document, plus a `desired` list
/// in the shape plan and apply accept.
fn document(db: &Connection, snap: &Snapshot) -> HResult<Value> {
    let mut desired = Vec::new();
    let mut nodes = Vec::new();
    let mut all_pinned = true;
    let mut any = false;
    for n in &snap.nodes {
        let mut gv = Vec::new();
        for g in &n.gpus {
            let index = field(g, "index")?;
            let index_key = concat(index);
            let mut services = Vec::new();
            for e in &n.services {
                let mb = match opt(e, "vram_mb")? {
                    Some(map) => opt(map, &index_key)?.map_or(Ok(0), hval::to_i64)?,
                    None => 0,
                };
                let shared = opt(e, "shared")?;
                let role = match shared {
                    Some(sh) => opt(sh, "role")?.and_then(Value::as_str),
                    None => None,
                };
                if role == Some("member") {
                    continue;
                }
                let on_gpu = match opt(e, "gpus")? {
                    Some(Value::Array(list)) => list.iter().any(|x| same(x, index)),
                    _ => false,
                };
                if mb <= 0 && !on_gpu {
                    continue;
                }
                let mut item = Map::new();
                item.insert("profile".into(), field(e, "profile")?.clone());
                item.insert("port".into(), field(e, "port")?.clone());
                item.insert("mb".into(), json!(mb));
                item.insert("service_id".into(), field(e, "id")?.clone());
                item.insert(
                    "state".into(),
                    opt(e, "state")?
                        .cloned()
                        .unwrap_or_else(|| json!("running")),
                );
                if role == Some("server")
                    && let Some(sh) = shared
                {
                    let mut names = Vec::new();
                    if let Some(members) = opt(sh, "members")? {
                        for m in list_of(members.clone()) {
                            names.push(field(&m, "profile")?.clone());
                        }
                    }
                    let group = opt(sh, "group")?.cloned().unwrap_or(Value::Null);
                    item.insert(
                        "profile".into(),
                        json!(format!(
                            "shared:{}",
                            if group.is_null() {
                                "?".to_owned()
                            } else {
                                concat(&group)
                            }
                        )),
                    );
                    item.insert("shared_group".into(), group);
                    item.insert("members".into(), Value::Array(names));
                }
                if is_stale(e)? {
                    item.insert("stale".into(), json!(true));
                }
                services.push(Value::Object(item));
            }
            gv.push(json!({
                "index": index, "name": g.get("name").cloned().unwrap_or(Value::Null),
                "total_mb": field(g, "total_mb")?,
                "used_mb": g.get("used_mb").cloned().unwrap_or(Value::Null),
                "free_mb": g.get("free_mb").cloned().unwrap_or(Value::Null),
                "other_mb": opt(g, "other_mb")?.cloned().unwrap_or_else(|| json!(0)),
                "services": services,
            }));
        }
        nodes.push(json!({"node_id": n.node_id, "reachable": n.reachable,
                          "measured": n.measured, "gpus": gv}));
        for e in &n.services {
            if !is_running(e)? {
                continue;
            }
            let shared = opt(e, "shared")?;
            let role = match shared {
                Some(sh) => opt(sh, "role")?.and_then(Value::as_str),
                None => None,
            };
            if role == Some("server") {
                continue;
            }
            let profile = opt(e, "profile")?;
            if profile.is_none() || starts_shared(profile) {
                continue;
            }
            let gpus = sorted_ints(&gpus_of(e)?);
            let mut item = Map::new();
            item.insert("profile".into(), field(e, "profile")?.clone());
            item.insert("node_id".into(), n.node_id.clone());
            item.insert("gpus".into(), ints(&gpus));
            item.insert("port".into(), field(e, "port")?.clone());
            item.insert(
                "measured_mb".into(),
                opt(e, "vram_mb")?.cloned().unwrap_or_else(|| json!({})),
            );
            item.insert("service_id".into(), field(e, "id")?.clone());
            if role == Some("member")
                && let Some(sh) = shared
            {
                item.insert(
                    "shared_group".into(),
                    opt(sh, "group")?.cloned().unwrap_or(Value::Null),
                );
                item.insert("measured_mb".into(), json!({}));
            }
            if is_stale(e)? {
                item.insert("stale".into(), json!(true));
            }
            desired.push(Value::Object(item));
            any = true;
            let stored = fetch_profile_by_name(db, field(e, "profile")?)?.map(|p| p.to_serde());
            let pin = match &stored {
                Some(p) => opt(p, "pin")?.cloned(),
                None => None,
            };
            let pinned_here = match &pin {
                None => false,
                Some(pin) => {
                    opt(pin, "node_id")? == Some(&n.node_id)
                        && layout::same_gpus(opt(pin, "gpus")?.unwrap_or(&json!([])), &ints(&gpus))
                        && opt(pin, "port")?
                            .is_none_or(|p| same(p, field(e, "port").unwrap_or(&Value::Null)))
                }
            };
            if !pinned_here {
                all_pinned = false;
            }
        }
    }
    Ok(json!({
        "keep_unlisted": true,
        "pin": any && all_pinned,
        "margin_mb": DEFAULT_MARGIN_MB,
        "desired": desired,
        "nodes": nodes,
    }))
}

pub async fn get_layout(app: &Arc<App>) -> HResult<Reply> {
    let snap = snapshot(app).await?;
    let doc = document(&app.db(), &snap)?;
    Ok(json_reply(200, &doc))
}

fn bad_json() -> Reply {
    Reply::json(400, r#"{"error":"bad json"}"#)
}

pub async fn plan(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let Ok((body, _)) = parse_body(&req.body) else {
        return Ok(bad_json());
    };
    let planned = plan_now(app, &body).await?;
    Ok(json_reply(planned.status, &planned.plan))
}

// ── apply ─────────────────────────────────────────────────────────────

/// `write_profile(name, prof)`: store a new version; returns it.
fn write_profile(db: &Connection, name: &str, profile: &HValue) -> HResult<i64> {
    let version: Option<i64> = db
        .query_row("select version from profiles where name = ?", [name], |r| {
            r.get(0)
        })
        .ok();
    let Some(version) = version else {
        return Err(Internal(format!("no such profile: {name}")));
    };
    let next = version + 1;
    let now = iso_now(db)?;
    db.execute(
        "update profiles set profile_json = ?, version = ?, updated_at = ? where name = ?",
        (profile.json_tree().stringify(), next, now, name),
    )?;
    Ok(next)
}

/// `run_set(id, status, log, result)`.
fn run_set(
    db: &Connection,
    id: &str,
    status: &str,
    log: &[Value],
    result: Option<&Value>,
) -> HResult<()> {
    db.execute(
        "update layout_runs set status = ?, log_json = ?, result_json = ?, \
         finished_at = case when ? = 'running' then null else datetime('now') end where id = ?",
        (
            status,
            Value::Array(log.to_vec()).to_string(),
            result.map(Value::to_string),
            status,
            id,
        ),
    )?;
    Ok(())
}

struct StopOutcome {
    ok: bool,
    error: Option<String>,
    report: Option<Value>,
}

/// `agent_stop_verified(node_id, service_id)`: POST `{id, report: true}`;
/// 404 and 204 are gone, 200 is gone unless its report says otherwise.
async fn stop_verified(app: &Arc<App>, node_id: &str, service_id: &Value) -> HResult<StopOutcome> {
    let Some(url) = lookup_agent(&app.db(), &Sql::Text(node_id.to_owned()))? else {
        return Ok(StopOutcome {
            ok: false,
            error: Some(format!("no agent for {node_id}")),
            report: None,
        });
    };
    let body = HValue::Obj(vec![
        ("id".into(), HValue::from_serde(service_id)),
        ("report".into(), HValue::Bool(true)),
    ]);
    let r = match rpc::post_json(app, &format!("{url}/services/stop"), &body).await {
        Ok(r) => r,
        Err(e) => {
            return Ok(StopOutcome {
                ok: false,
                error: Some(format!("agent unreachable: {e}")),
                report: None,
            });
        }
    };
    if r.status == 404 || r.status == 204 {
        return Ok(StopOutcome {
            ok: true,
            error: None,
            report: None,
        });
    }
    let report = parse_body(&r.body).ok().map(|(_, v)| v);
    if r.status == 200 {
        let gone = match &report {
            Some(rep) => opt(rep, "gone").ok().flatten().cloned(),
            None => None,
        };
        return Ok(StopOutcome {
            ok: gone.is_none_or(|g| g == Value::Bool(true)),
            error: None,
            report,
        });
    }
    Ok(StopOutcome {
        ok: false,
        error: Some(format!("agent stop {}: {}", r.status, r.body)),
        report,
    })
}

/// `health_timeout_for(profile, node_id, body)`. The request's own
/// `health_timeout_s` was range-checked before the run started
/// ([`validate_apply_inputs`]); the clamp only keeps that bound if a stored
/// request somehow skipped the handler.
fn health_timeout(db: &Connection, profile: &Value, node_id: &str, body: &Value) -> HResult<i64> {
    if let Some(t) = opt(body, "health_timeout_s")? {
        return Ok(hval::to_i64(t)?.clamp(HEALTH_TIMEOUT_MIN_S, HEALTH_TIMEOUT_MAX_S));
    }
    if opt(profile, "binary")?.and_then(Value::as_str) == Some("local")
        && let Some(decl) = local_decl_on_node(db, &json!(node_id), opt(profile, "local_service")?)?
        && let Some(t) = opt(&decl, "startup_timeout_s")?
    {
        let t = hval::to_i64(t)?;
        if t > HEALTH_TIMEOUT_S {
            return Ok(t);
        }
    }
    Ok(HEALTH_TIMEOUT_S)
}

struct Started {
    ok: bool,
    id: Option<Value>,
    error: Option<String>,
    startup_s: Option<f64>,
}

/// `layout_start`: spawn the profile pinned at (node, gpus, port) through
/// the spawn handler (`ignore_pin: true`), then wait for health.
async fn start(
    app: &Arc<App>,
    profile: &str,
    node_id: &str,
    gpus: &Value,
    port: &Value,
    model: Option<&Value>,
    body: &Value,
) -> HResult<Started> {
    let mut fields = vec![
        ("profile".to_owned(), HValue::Str(profile.to_owned())),
        ("node_id".to_owned(), HValue::Str(node_id.to_owned())),
        ("gpus".to_owned(), HValue::from_serde(gpus)),
        ("port".to_owned(), HValue::from_serde(port)),
        ("ignore_pin".to_owned(), HValue::Bool(true)),
    ];
    if let Some(model) = model.filter(|m| !m.is_null()) {
        fields.push(("model".into(), HValue::from_serde(model)));
    }
    let text = HValue::Obj(fields).stringify();
    let t0 = Instant::now();
    let spawn_req = Req {
        method: "POST".into(),
        path: "/services".into(),
        authorization: None,
        raw: text.clone().into_bytes(),
        headers: Default::default(),
        body: text,
    };
    let resp = crate::placement::spawn(app, &spawn_req).await?;
    let resp_body = resp.raw.as_ref().map_or_else(
        || resp.body.clone(),
        |b| String::from_utf8_lossy(b).into_owned(),
    );
    if !(200..300).contains(&resp.status) {
        return Ok(Started {
            ok: false,
            id: None,
            error: Some(format!("spawn {}: {resp_body}", resp.status)),
            startup_s: None,
        });
    }
    let (_, svc) = parse_body(&resp_body)?;
    let id = opt(&svc, "id")?.cloned();
    let (stored, host, path) = {
        let db = app.db();
        let stored = fetch_profile_by_name(&db, &json!(profile))?.map(|p| p.to_serde());
        let url = lookup_agent(&db, &Sql::Text(node_id.to_owned()))?.unwrap_or_default();
        let path = health_path_for_profile(&db, stored.as_ref())?;
        (stored, extract_host(&url).to_owned(), path)
    };
    let timeout = health_timeout(
        &app.db(),
        stored.as_ref().unwrap_or(&Value::Null),
        node_id,
        body,
    )?;
    let svc_port = hval::to_i64(field(&svc, "port")?)?;
    if !crate::llama::wait_for_service_ready(&host, &json!(svc_port), &path, timeout).await {
        return Ok(Started {
            ok: false,
            id,
            error: Some(format!(
                "{profile} did not become healthy within {timeout}s on {node_id}:{}",
                concat(field(&svc, "port")?)
            )),
            startup_s: None,
        });
    }
    let secs = t0.elapsed().as_secs_f64();
    record_startup_s(&app.db(), profile, secs)?;
    Ok(Started {
        ok: true,
        id,
        error: None,
        startup_s: Some(secs),
    })
}

/// `measured_now(snap)`: used MB per GPU.
fn measured_now(snap: &Snapshot) -> HResult<OMap<i64>> {
    let mut out = OMap::new();
    for n in &snap.nodes {
        for g in &n.gpus {
            let key = gpu_key(&n.id(), &concat(field(g, "index")?));
            out.set(&key, opt(g, "used_mb")?.map_or(0, ival));
        }
    }
    Ok(out)
}

/// `find_entry_in_snap`: `(node_id, entry)` of a fresh running instance.
fn find_entry(
    snap: &Snapshot,
    profile: &str,
    node_id: Option<&str>,
) -> HResult<Option<(String, Value)>> {
    for n in &snap.nodes {
        if node_id.is_some_and(|id| id != n.id()) {
            continue;
        }
        for e in &n.services {
            if opt(e, "profile")?.and_then(Value::as_str) == Some(profile)
                && !is_stale(e)?
                && is_running(e)?
            {
                return Ok(Some((n.id(), e.clone())));
            }
        }
    }
    Ok(None)
}

/// What a run changed, for rollback.
#[derive(Default)]
struct Executed {
    patched: Vec<(String, HValue)>,
    stopped: Vec<Stopped>,
    started: Vec<(String, String, Value)>,
}

struct Stopped {
    profile: String,
    node_id: String,
    gpus: Value,
    port: Value,
    model_path: Value,
    binary: Value,
}

/// `layout_rollback`: stop what the run started, restore profiles, restart
/// what it stopped where it was.
async fn rollback(app: &Arc<App>, ex: &Executed, body: &Value) -> HResult<Vec<Value>> {
    let mut log = Vec::new();
    for (profile, node_id, id) in ex.started.iter().rev() {
        let snap = snapshot(app).await?;
        let Some((_, entry)) = find_entry(&snap, profile, Some(node_id))? else {
            continue;
        };
        if !same(field(&entry, "id")?, id) {
            continue;
        }
        let r = stop_verified(app, node_id, id).await?;
        log.push(
            json!({"op": "stop", "profile": profile, "node_id": node_id, "ok": r.ok,
                        "error": r.error}),
        );
    }
    for (profile, old) in ex.patched.iter().rev() {
        match write_profile(&app.db(), profile, old) {
            Ok(v) => log.push(
                json!({"op": "restore_profile", "profile": profile, "version": v,
                                     "ok": true}),
            ),
            Err(Internal(e)) => log.push(json!({"op": "restore_profile", "profile": profile,
                                                "ok": false, "error": e})),
        }
    }
    for s in &ex.stopped {
        let snap = snapshot(app).await?;
        if find_entry(&snap, &s.profile, None)?.is_some() {
            continue;
        }
        let model = if s.binary.as_str() == Some("local") {
            None
        } else {
            Some(&s.model_path)
        };
        let r = start(app, &s.profile, &s.node_id, &s.gpus, &s.port, model, body).await?;
        log.push(
            json!({"op": "start", "profile": s.profile, "node_id": s.node_id,
                        "gpus": s.gpus, "port": s.port, "ok": r.ok, "error": r.error}),
        );
    }
    Ok(log)
}

#[derive(Default)]
struct StepOut {
    ok: bool,
    error: Option<String>,
    stop: Option<Value>,
    service_id: Option<Value>,
    version: Option<i64>,
}

fn failed(message: String) -> StepOut {
    StepOut {
        ok: false,
        error: Some(message),
        ..StepOut::default()
    }
}

/// `layout_exec_step`: run one plan step, recording what to roll back.
async fn exec_step(
    app: &Arc<App>,
    step: &Value,
    b: &Build,
    snap: &Snapshot,
    ex: &mut Executed,
    body: &Value,
) -> HResult<StepOut> {
    let op = step["op"].as_str().unwrap_or("");
    let profile = concat(&step["profile"]);
    if op == "patch_profile" {
        let Some((old, new)) = b.patches.get(&profile) else {
            return Ok(StepOut {
                ok: true,
                ..StepOut::default()
            });
        };
        if !ex.patched.iter().any(|(p, _)| *p == profile) {
            ex.patched.push((profile.clone(), old.clone()));
        }
        let version = write_profile(&app.db(), &profile, new)?;
        return Ok(StepOut {
            ok: true,
            version: Some(version),
            ..StepOut::default()
        });
    }
    let mut res = StepOut {
        ok: true,
        ..StepOut::default()
    };
    if op == "stop" || op == "restart" {
        let from = match step.get("from").filter(|f| !f.is_null()) {
            Some(f) => f.clone(),
            None => json!({"node_id": step["node_id"], "gpus": step["gpus"],
                           "port": step["port"], "service_id": step["service_id"]}),
        };
        let service_id = from.get("service_id").cloned().unwrap_or(Value::Null);
        let mut entry = None;
        for n in &snap.nodes {
            for e in &n.services {
                if same(field(e, "id")?, &service_id) {
                    entry = Some(e.clone());
                }
            }
        }
        let from_node = concat(&from["node_id"]);
        let r = stop_verified(app, &from_node, &service_id).await?;
        if !r.ok {
            return Ok(StepOut {
                stop: r.report,
                ..failed(format!(
                    "stop of {profile} failed: {}",
                    r.error
                        .unwrap_or_else(|| "process still present after SIGKILL".to_owned())
                ))
            });
        }
        res.stop = r.report;
        if let Some(e) = entry
            && !starts_shared(Some(&opt(&e, "profile")?.cloned().unwrap_or(json!(""))))
        {
            ex.stopped.push(Stopped {
                profile: profile.clone(),
                node_id: from_node,
                gpus: from
                    .get("gpus")
                    .filter(|g| !g.is_null())
                    .cloned()
                    .unwrap_or_else(|| json!([])),
                port: from.get("port").cloned().unwrap_or(Value::Null),
                model_path: opt(&e, "model_path")?.cloned().unwrap_or(Value::Null),
                binary: opt(&e, "binary")?.cloned().unwrap_or(Value::Null),
            });
        }
    }
    if op == "start" || op == "restart" {
        let node = concat(&step["node_id"]);
        let r = start(
            app,
            &profile,
            &node,
            &step["gpus"],
            &step["port"],
            None,
            body,
        )
        .await?;
        if let Some(id) = r.id.clone().filter(|id| !id.is_null()) {
            ex.started.push((profile.clone(), node.clone(), id));
        }
        if !r.ok {
            return Ok(failed(r.error.unwrap_or_default()));
        }
        res.service_id = r.id;
        let _ = r.startup_s;
    }
    Ok(res)
}

fn brief(step: &Value) -> Value {
    json!({"op": step["op"], "profile": step["profile"], "node_id": step.get("node_id"),
           "gpus": step.get("gpus"), "port": step.get("port")})
}

/// `layout_apply_task(run_id)`: run in the background; an internal error
/// rolls back and marks the run `rolled_back`.
async fn apply_task(app: Arc<App>, run_id: String) {
    let request: Option<String> = app
        .db()
        .query_row(
            "select request_json from layout_runs where id = ?",
            [&run_id],
            |r| r.get(0),
        )
        .ok();
    let Some(request) = request else { return };
    let Ok((body, _)) = parse_body(&request) else {
        return;
    };
    let mut log = Vec::new();
    let mut ex = Executed::default();
    if let Err(Internal(e)) = apply_run(&app, &run_id, &body, &mut log, &mut ex).await {
        eprintln!("[layout] apply {run_id} crashed: {e}");
        log.push(json!({"error": format!("internal error: {e}")}));
        let view = body.to_serde();
        let rb = match rollback(&app, &ex, &view).await {
            Ok(rb) => rb,
            Err(Internal(e2)) => vec![json!({"error": format!("rollback failed: {e2}")})],
        };
        let result = json!({"ok": false, "error": format!("internal error: {e}"), "rollback": rb});
        if let Err(Internal(e)) = run_set(&app.db(), &run_id, "rolled_back", &log, Some(&result)) {
            eprintln!("[layout] apply {run_id}: cannot record the outcome: {e}");
        }
    }
}

async fn layout_now(app: &Arc<App>) -> HResult<Value> {
    let snap = snapshot(app).await?;
    document(&app.db(), &snap)
}

/// `layout_apply_run`: replan before every step, execute the first step,
/// measure, and roll back on the first failure.
async fn apply_run(
    app: &Arc<App>,
    run_id: &str,
    body: &HValue,
    log: &mut Vec<Value>,
    ex: &mut Executed,
) -> HResult<()> {
    let view = body.to_serde();
    let mut iteration = 0;
    let mut prev_rest: Option<Value> = None;
    let mut first = true;
    loop {
        iteration += 1;
        if iteration > MAX_ITERATIONS {
            log.push(json!({"error": format!(
                "gave up after {MAX_ITERATIONS} steps (plan keeps changing)"
            )}));
            let rb = rollback(app, ex, &view).await?;
            let result = json!({"ok": false, "error": "did not converge", "rollback": rb,
                                "layout": layout_now(app).await?});
            return run_set(&app.db(), run_id, "rolled_back", log, Some(&result));
        }
        let planned = plan_now(app, body).await?;
        let plan = &planned.plan;
        if first {
            first = false;
            app.db().execute(
                "update layout_runs set plan_json = ? where id = ?",
                (plan.to_string(), run_id),
            )?;
        }
        if plan["ok"] != json!(true) {
            log.push(json!({"error": plan["error"], "plan": plan}));
            if ex.patched.is_empty() && ex.stopped.is_empty() && ex.started.is_empty() {
                let result = json!({"ok": false, "error": plan["error"], "plan": plan});
                return run_set(&app.db(), run_id, "failed", log, Some(&result));
            }
            let rb = rollback(app, ex, &view).await?;
            let result = json!({"ok": false, "error": plan["error"], "rollback": rb,
                                "layout": layout_now(app).await?});
            return run_set(&app.db(), run_id, "rolled_back", log, Some(&result));
        }
        let steps = plan["steps"].as_array().cloned().unwrap_or_default();
        let Some(step) = steps.first() else {
            let status = if log.is_empty() { "noop" } else { "done" };
            let result = json!({"ok": true, "status": status, "layout": layout_now(app).await?});
            return run_set(&app.db(), run_id, status, log, Some(&result));
        };
        // Replanned: the remaining plan differs from what the previous
        // iteration expected after this point.
        let now_rest: Vec<Value> = steps.iter().map(brief).collect();
        let replanned = prev_rest
            .as_ref()
            .is_some_and(|prev| *prev != Value::Array(now_rest.clone()));
        let t0 = Instant::now();
        let Some(b) = planned.build.as_ref() else {
            return Err(Internal("plan without a build".into()));
        };
        let out = match exec_step(app, step, b, &planned.snap, ex, &view).await {
            Ok(out) => out,
            Err(Internal(e)) => failed(e),
        };
        let op = step["op"].as_str().unwrap_or("");
        // Patches don't move memory; everything else settles first.
        let after = if op == "patch_profile" {
            planned.snap.clone()
        } else {
            tokio::time::sleep(SETTLE).await;
            snapshot(app).await?
        };
        let measured = measured_now(&after)?;
        let mut entry = Map::new();
        entry.insert("n".into(), json!(log.len() + 1));
        entry.insert("op".into(), step["op"].clone());
        entry.insert("profile".into(), step["profile"].clone());
        for k in ["node_id", "gpus", "port"] {
            entry.insert(k.into(), step.get(k).cloned().unwrap_or(Value::Null));
        }
        entry.insert("ok".into(), json!(out.ok));
        entry.insert("seconds".into(), json!(t0.elapsed().as_secs_f64()));
        entry.insert(
            "projected_mb".into(),
            step.get("projected_mb").cloned().unwrap_or(Value::Null),
        );
        entry.insert("measured_mb".into(), measured.to_value());
        entry.insert("replanned".into(), json!(replanned));
        if let Some(e) = &out.error {
            entry.insert("error".into(), json!(e));
        }
        if let Some(stop) = out.stop.clone().filter(|s| !s.is_null()) {
            entry.insert("stop".into(), stop);
        }
        if let Some(id) = out.service_id.clone().filter(|s| !s.is_null()) {
            entry.insert("service_id".into(), id);
        }
        if let Some(v) = out.version {
            entry.insert("version".into(), json!(v));
        }
        let mut drift = Vec::new();
        for (k, m) in measured.iter() {
            if let Some(projected) = step["projected_mb"].get(k).filter(|p| !p.is_null())
                && *m > ival(projected) + DRIFT_MB
            {
                drift.push(json!(format!(
                    "{k} measured {m} MB vs projected {}",
                    concat(projected)
                )));
            }
        }
        if !drift.is_empty() {
            entry.insert("drift".into(), Value::Array(drift));
        }
        let entry = Value::Object(entry);
        log.push(entry.clone());
        run_set(&app.db(), run_id, "running", log, None)?;
        if !out.ok {
            let rb = rollback(app, ex, &view).await?;
            let result = json!({"ok": false, "error": out.error, "failed_step": entry,
                                "rollback": rb, "layout": layout_now(app).await?});
            return run_set(&app.db(), run_id, "rolled_back", log, Some(&result));
        }
        prev_rest = Some(Value::Array(steps[1..].iter().map(brief).collect()));
    }
}

/// `run_row_obj(row)`.
fn run_object(row: &Value) -> Value {
    let mut o = Map::new();
    o.insert("run_id".into(), row["id"].clone());
    o.insert("status".into(), row["status"].clone());
    o.insert("started_at".into(), row["started_at"].clone());
    o.insert(
        "finished_at".into(),
        row.get("finished_at").cloned().unwrap_or(Value::Null),
    );
    for (column, key) in [
        ("log_json", "log"),
        ("result_json", "result"),
        ("plan_json", "plan"),
    ] {
        if let Some(Value::String(text)) = row.get(column)
            && let Ok((_, parsed)) = parse_body(text)
        {
            o.insert(key.into(), parsed);
        }
    }
    Value::Object(o)
}

fn run_row(db: &Connection, id: &str) -> HResult<Option<Value>> {
    Ok(rows(
        db,
        "select * from layout_runs where id = ?",
        vec![Sql::Text(id.to_owned())],
    )?
    .into_iter()
    .next())
}

/// The apply-only inputs, checked before a run row exists (C67, C69):
/// `wait_s` must read as an integer (as v0.9.7's `i32()` would; any value,
/// a negative one answers at once) and `health_timeout_s` as an integer
/// within [`HEALTH_TIMEOUT_MIN_S`]..=[`HEALTH_TIMEOUT_MAX_S`]. Call after
/// `validate_layout_request`, which guarantees an object.
fn validate_apply_inputs(body: &Value) -> Option<String> {
    if let Some(wait) = body.get("wait_s").filter(|v| !v.is_null())
        && hval::to_i64(wait).is_err()
    {
        return Some("wait_s must be an integer (seconds)".into());
    }
    if let Some(t) = body.get("health_timeout_s").filter(|v| !v.is_null())
        && !hval::to_i64(t)
            .is_ok_and(|t| (HEALTH_TIMEOUT_MIN_S..=HEALTH_TIMEOUT_MAX_S).contains(&t))
    {
        return Some(format!(
            "health_timeout_s must be an integer {HEALTH_TIMEOUT_MIN_S}-{HEALTH_TIMEOUT_MAX_S} (seconds)"
        ));
    }
    None
}

/// What a run left `running` by an earlier CP process is finished as at
/// startup (C68): v0.9.7's own `failed` status, with this as its result.
pub const INTERRUPTED_RESULT: &str = r#"{"ok":false,"error":"interrupted by a CP restart"}"#;

pub async fn apply(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let Ok((body, view)) = parse_body(&req.body) else {
        return Ok(bad_json());
    };
    if opt(&view, "confirm")? != Some(&Value::Bool(true)) {
        return Ok(Reply::value(
            400,
            &error(
                "apply changes the fleet: send confirm: true (preview first with POST /api/layout/plan)",
            ),
        ));
    }
    if let Some(message) = validate_layout_request(&view).or_else(|| validate_apply_inputs(&view)) {
        return Ok(Reply::value(400, &error(message)));
    }
    let wait_s = opt(&view, "wait_s")?.map_or(Ok(DEFAULT_WAIT_S), hval::to_i64)?;
    let id = {
        let db = app.db();
        // Every `running` row belongs to this process: the startup sweep
        // (`db::finish_interrupted_layout_runs`, C68) finished the rest.
        let busy = rows(
            &db,
            "select id from layout_runs where status = 'running' \
             and started_at > datetime('now', '-2 hours')",
            Vec::new(),
        )?;
        if let Some(run) = busy.first() {
            return Ok(Reply::value(
                409,
                &json!({"error": "a layout apply is already running", "run_id": run["id"]}),
            ));
        }
        let id: String =
            db.query_row("select lower(hex(randomblob(8))) as id", [], |r| r.get(0))?;
        db.execute(
            "insert into layout_runs (id, status, request_json, started_at) \
             values (?, 'running', ?, datetime('now'))",
            (&id, body.stringify()),
        )?;
        id
    };
    tokio::spawn(apply_task(Arc::clone(app), id.clone()));
    let mut waited = 0;
    loop {
        let row = run_row(&app.db(), &id)?;
        if let Some(row) = &row
            && row["status"].as_str() != Some("running")
        {
            let o = run_object(row);
            let status = o["status"].as_str().unwrap_or("");
            let code = if status == "failed" || status == "rolled_back" {
                409
            } else {
                200
            };
            return Ok(json_reply(code, &o));
        }
        if waited >= wait_s {
            let mut o = match &row {
                Some(row) => run_object(row),
                None => json!({"run_id": id, "status": "running"}),
            };
            if let Value::Object(map) = &mut o {
                map.insert(
                    "note".into(),
                    json!(format!("still running; poll GET {RUNS_PREFIX}{id}")),
                );
            }
            return Ok(json_reply(202, &o));
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        waited += 1;
    }
}

/// `GET /api/layout/runs/{id}`: the id is the rest of the path, without the
/// query (C79, #21; v0.9.7 looks up `id?x=1`).
pub fn get_run(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    get_run_by_id(app, req.route_path().get(RUNS_PREFIX.len()..).unwrap_or(""))
}

/// One layout run by id (all recent runs for `""`). MCP `get_layout_run`
/// passes its `run_id` argument as is: it is not a URL.
pub fn get_run_by_id(app: &Arc<App>, id: &str) -> HResult<Reply> {
    let db = app.db();
    if id.is_empty() {
        let runs = rows(
            &db,
            "select id, status, started_at, finished_at from layout_runs \
             order by started_at desc limit 20",
            Vec::new(),
        )?;
        let out: Vec<Value> = runs
            .iter()
            .map(|r| {
                json!({"run_id": r["id"], "status": r["status"], "started_at": r["started_at"],
                       "finished_at": r.get("finished_at").cloned().unwrap_or(Value::Null)})
            })
            .collect();
        return Ok(Reply::value(200, &Value::Array(out)));
    }
    match run_row(&db, id)? {
        None => Ok(Reply::value(404, &error(format!("no such run: {id}")))),
        Some(row) => Ok(Reply::value(200, &run_object(&row))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn running_and_shared_predicates() {
        assert!(is_running(&json!({})).unwrap());
        assert!(is_running(&json!({"state": "running"})).unwrap());
        assert!(!is_running(&json!({"state": "starting"})).unwrap());
        assert!(starts_shared(Some(&json!("shared:g"))));
        assert!(!starts_shared(Some(&json!("chat"))));
        assert!(!starts_shared(None));
        assert_eq!(
            strip_meta(&crate::hjson::parse_str(r#"{"a":1,"__name":"x","__version":2}"#).unwrap())
                .stringify(),
            r#"{"a":1}"#
        );
    }

    #[test]
    fn run_rows_parse_their_json_columns() {
        let row = json!({"id": "r", "status": "done", "started_at": "t", "finished_at": null,
                         "log_json": "[1]", "result_json": null, "plan_json": "{\"ok\":true}",
                         "request_json": "{}"});
        assert_eq!(
            run_object(&row),
            json!({"run_id": "r", "status": "done", "started_at": "t", "finished_at": null,
                   "log": [1], "plan": {"ok": true}})
        );
    }

    #[test]
    fn apply_inputs_are_checked_before_a_run_starts_c67_c69() {
        let bound = "health_timeout_s must be an integer 1-3600 (seconds)";
        for (body, want) in [
            (json!({}), None),
            (json!({"wait_s": null, "health_timeout_s": null}), None),
            (json!({"wait_s": 0, "health_timeout_s": 1}), None),
            (json!({"wait_s": -5, "health_timeout_s": 3600}), None),
            (json!({"wait_s": "30", "health_timeout_s": "270"}), None),
            (json!({"wait_s": 1.5, "health_timeout_s": 3600.9}), None),
            (
                json!({"wait_s": "soon"}),
                Some("wait_s must be an integer (seconds)"),
            ),
            (
                json!({"wait_s": [1]}),
                Some("wait_s must be an integer (seconds)"),
            ),
            (
                json!({"wait_s": {}}),
                Some("wait_s must be an integer (seconds)"),
            ),
            (json!({"health_timeout_s": 3601}), Some(bound)),
            (json!({"health_timeout_s": 1e12}), Some(bound)),
            (json!({"health_timeout_s": 0}), Some(bound)),
            (json!({"health_timeout_s": -1}), Some(bound)),
            (json!({"health_timeout_s": "x"}), Some(bound)),
            (json!({"health_timeout_s": "99999"}), Some(bound)),
        ] {
            assert_eq!(validate_apply_inputs(&body).as_deref(), want, "{body}");
        }
    }

    #[test]
    fn step_briefs_keep_absent_fields_null() {
        assert_eq!(
            brief(&json!({"op": "patch_profile", "profile": "a", "patch": {}})),
            json!({"op": "patch_profile", "profile": "a", "node_id": null, "gpus": null,
                   "port": null})
        );
    }
}
