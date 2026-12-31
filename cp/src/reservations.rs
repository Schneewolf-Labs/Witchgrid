//! Leased node and GPU reservations (`node_reservations`).
//!
//! Lets external workloads (such as Merlina training jobs) claim a whole node
//! (critical on unified-memory hosts like DGX Spark where concurrent inference
//! freezes the box) or specific GPU indices for a bounded TTL, optionally
//! evicting running services on the claimed hardware.
//!
//! Routes:
//! - `GET /api/reservations` (optional `?node_id=...`)
//! - `GET /api/nodes/{node_id}/reservations`
//! - `POST /api/nodes/{node_id}/reservations`
//! - `POST /api/reservations/{id}/renew`
//! - `DELETE /api/reservations/{id}`

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rusqlite::Connection;
use rusqlite::types::Value as Sql;
use serde_json::{Map, Value, json};

use crate::App;
use crate::hjson::HValue;
use crate::http::{Reply, Req};
use crate::hval::{HResult, Internal, concat, opt};
use crate::profiles::parse_body;
use crate::registry::lookup_agent;
use crate::rpc;

pub const DEFAULT_TTL_S: i64 = 300;
pub const MIN_TTL_S: i64 = 15;
pub const MAX_TTL_S: i64 = 86_400;
const MAX_OWNER_LEN: usize = 128;
const MAX_REASON_LEN: usize = 512;
const MAX_JOB_ID_LEN: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reservation {
    pub id: String,
    pub node_id: String,
    /// `None` reserves the whole node (all GPUs + CPU); `Some(indices)` reserves
    /// sorted unique GPU indices.
    pub gpus: Option<Vec<i64>>,
    pub owner: String,
    pub reason: Option<String>,
    pub job_id: Option<String>,
    pub created_at: String,
    pub expires_at: String,
    pub remaining_seconds: i64,
}

impl Reservation {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "node_id": self.node_id,
            "gpus": self.gpus,
            "owner": self.owner,
            "reason": self.reason,
            "job_id": self.job_id,
            "created_at": self.created_at,
            "expires_at": self.expires_at,
            "remaining_seconds": self.remaining_seconds,
        })
    }

    /// Stable representation for `/api/state` and `/events` SSE frames (omits
    /// ticking `remaining_seconds` so unchanged snapshots do not churn SSE).
    pub fn to_stable_hval(&self) -> HValue {
        let gpus = match &self.gpus {
            None => HValue::Null,
            Some(list) => HValue::Arr(list.iter().map(|g| HValue::Int(*g)).collect()),
        };
        HValue::Obj(vec![
            ("id".into(), HValue::Str(self.id.clone())),
            ("owner".into(), HValue::Str(self.owner.clone())),
            (
                "reason".into(),
                self.reason
                    .as_ref()
                    .map_or(HValue::Null, |r| HValue::Str(r.clone())),
            ),
            ("gpus".into(), gpus),
            (
                "job_id".into(),
                self.job_id
                    .as_ref()
                    .map_or(HValue::Null, |j| HValue::Str(j.clone())),
            ),
            ("expires_at".into(), HValue::Str(self.expires_at.clone())),
        ])
    }

    /// Representation for `/ui/nodes` dashboard rendering (includes remaining seconds).
    pub fn to_dash_hval(&self) -> HValue {
        let gpus = match &self.gpus {
            None => HValue::Null,
            Some(list) => HValue::Arr(list.iter().map(|g| HValue::Int(*g)).collect()),
        };
        HValue::Obj(vec![
            ("id".into(), HValue::Str(self.id.clone())),
            ("owner".into(), HValue::Str(self.owner.clone())),
            (
                "reason".into(),
                self.reason
                    .as_ref()
                    .map_or(HValue::Null, |r| HValue::Str(r.clone())),
            ),
            ("gpus".into(), gpus),
            (
                "job_id".into(),
                self.job_id
                    .as_ref()
                    .map_or(HValue::Null, |j| HValue::Str(j.clone())),
            ),
            ("expires_at".into(), HValue::Str(self.expires_at.clone())),
            (
                "remaining_seconds".into(),
                HValue::Int(self.remaining_seconds),
            ),
        ])
    }

    /// Whether this reservation overlaps a requested reservation GPU scope.
    pub fn conflicts_with_scope(&self, other_gpus: Option<&[i64]>) -> bool {
        match (&self.gpus, other_gpus) {
            (None, _) | (_, None) => true,
            (Some(a), Some(b)) => a.iter().any(|g| b.contains(g)),
        }
    }

    /// Whether this reservation blocks a spawn targeting `target_gpus` (`[]` = CPU).
    pub fn blocks_spawn(&self, target_gpus: &[i64]) -> bool {
        match &self.gpus {
            None => true,
            Some(reserved) => target_gpus.iter().any(|g| reserved.contains(g)),
        }
    }

    /// Whether this reservation authorizes a spawn targeting `target_gpus`.
    pub fn covers_spawn(&self, target_gpus: &[i64]) -> bool {
        match &self.gpus {
            None => true,
            Some(reserved) => {
                !target_gpus.is_empty() && target_gpus.iter().all(|g| reserved.contains(g))
            }
        }
    }

    /// Concise human-readable scope label (`"whole node"` or `"GPU 0,1"`).
    pub fn scope_label(&self) -> String {
        match &self.gpus {
            None => "whole node".into(),
            Some(list) => format!(
                "GPU {}",
                list.iter()
                    .map(i64::to_string)
                    .collect::<Vec<_>>()
                    .join(",")
            ),
        }
    }
}

/// Summary of active reservations on a single node for placement filtering.
#[derive(Debug, Clone, Default)]
pub struct NodeReservationState {
    /// Set if any active whole-node reservation exists.
    pub whole_node: Option<Reservation>,
    /// Reserved GPU indices mapped to the active reservation holding them.
    pub reserved_gpus: BTreeMap<i64, Reservation>,
}

impl NodeReservationState {
    pub fn is_whole_node(&self) -> bool {
        self.whole_node.is_some()
    }

    pub fn is_gpu_reserved(&self, idx: i64) -> bool {
        self.whole_node.is_some() || self.reserved_gpus.contains_key(&idx)
    }

    pub fn any_reservation(&self) -> Option<&Reservation> {
        self.whole_node
            .as_ref()
            .or_else(|| self.reserved_gpus.values().next())
    }
}

pub fn format_block_reason(node_id: &str, res: &Reservation) -> String {
    let scope = match &res.gpus {
        None => format!("node {node_id}"),
        Some(list) => format!(
            "node {node_id} ({})",
            if list.len() == 1 {
                format!("GPU {}", list[0])
            } else {
                format!(
                    "GPUs {}",
                    list.iter()
                        .map(i64::to_string)
                        .collect::<Vec<_>>()
                        .join(",")
                )
            }
        ),
    };
    let reason = res
        .reason
        .as_deref()
        .filter(|r| !r.is_empty())
        .map(|r| format!(" ({r})"))
        .unwrap_or_default();
    let job = res
        .job_id
        .as_deref()
        .filter(|j| !j.is_empty())
        .map(|j| format!(" [job {j}]"))
        .unwrap_or_default();
    format!(
        "{scope} is reserved by {}{reason}{job} until {} (id: {})",
        res.owner, res.expires_at, res.id
    )
}

pub fn format_unavailable_tag(res: &Reservation) -> String {
    match res.reason.as_deref().filter(|r| !r.is_empty()) {
        Some(reason) => format!("reserved by {}: {reason}", res.owner),
        None => format!("reserved by {}", res.owner),
    }
}

/// Extract integer GPU indices from a JSON value (`[0, 1]`, `["0"]`, etc.).
pub fn extract_gpu_indices(value: Option<&Value>) -> Vec<i64> {
    let Some(Value::Array(items)) = value else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        if let Some(i) = item.as_i64() {
            out.push(i);
        } else if let Some(f) = item.as_f64()
            && f.is_finite()
            && f.fract() == 0.0
        {
            out.push(f as i64);
        } else if let Some(s) = item.as_str()
            && let Ok(i) = s.trim().parse::<i64>()
        {
            out.push(i);
        }
    }
    out
}

/// Filter a node's hardware `gpus` JSON array, removing any GPU reserved by an
/// active reservation on that node.
pub fn filter_unreserved_gpus(gpus: &Value, state: &NodeReservationState) -> Value {
    if state.whole_node.is_some() {
        return json!([]);
    }
    let Value::Array(items) = gpus else {
        return gpus.clone();
    };
    if state.reserved_gpus.is_empty() {
        return Value::Array(items.clone());
    }
    let filtered = items
        .iter()
        .filter(|g| {
            let idx = g.get("index").and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            });
            !idx.is_some_and(|i| state.reserved_gpus.contains_key(&i))
        })
        .cloned()
        .collect();
    Value::Array(filtered)
}

/// Delete expired reservations so reads and conflict checks only see live leases.
pub fn prune_expired(db: &Connection) -> HResult<usize> {
    Ok(db.execute(
        "delete from node_reservations where expires_at <= datetime('now')",
        [],
    )?)
}

fn parse_gpus_column(raw: Option<String>) -> Option<Vec<i64>> {
    let text = raw?;
    serde_json::from_str::<Vec<i64>>(&text).ok()
}

fn row_to_reservation(row: &rusqlite::Row<'_>) -> rusqlite::Result<Reservation> {
    Ok(Reservation {
        id: row.get(0)?,
        node_id: row.get(1)?,
        gpus: parse_gpus_column(row.get(2)?),
        owner: row.get(3)?,
        reason: row.get(4)?,
        job_id: row.get(5)?,
        created_at: row.get(6)?,
        expires_at: row.get(7)?,
        remaining_seconds: row.get::<_, i64>(8)?.max(0),
    })
}

const SELECT_COLUMNS: &str = "select id, node_id, gpus_json, owner, reason, job_id, created_at, expires_at, \
     max(0, cast(round((julianday(expires_at) - julianday('now')) * 86400) as integer)) as remaining_seconds \
     from node_reservations";

/// All active reservations across the fleet (or filtered to one `node_id`),
/// ordered oldest-first.
pub fn active_reservations(db: &Connection, node_id: Option<&str>) -> HResult<Vec<Reservation>> {
    prune_expired(db)?;
    let rows = match node_id {
        Some(node) => {
            let mut stmt = db.prepare(&format!(
                "{SELECT_COLUMNS} where node_id = ? and expires_at > datetime('now') order by created_at asc, id asc"
            ))?;
            stmt.query_map([node], row_to_reservation)?
                .collect::<Result<Vec<_>, _>>()?
        }
        None => {
            let mut stmt = db.prepare(&format!(
                "{SELECT_COLUMNS} where expires_at > datetime('now') order by created_at asc, id asc"
            ))?;
            stmt.query_map([], row_to_reservation)?
                .collect::<Result<Vec<_>, _>>()?
        }
    };
    Ok(rows)
}

/// Active reservations grouped by `node_id`.
pub fn active_by_node(db: &Connection) -> HResult<BTreeMap<String, Vec<Reservation>>> {
    let all = active_reservations(db, None)?;
    let mut grouped: BTreeMap<String, Vec<Reservation>> = BTreeMap::new();
    for res in all {
        grouped.entry(res.node_id.clone()).or_default().push(res);
    }
    Ok(grouped)
}

/// Fetch one active reservation by id.
pub fn get_active(db: &Connection, id: &str) -> HResult<Option<Reservation>> {
    prune_expired(db)?;
    let res = db
        .query_row(
            &format!("{SELECT_COLUMNS} where id = ? and expires_at > datetime('now')"),
            [id],
            row_to_reservation,
        )
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other),
        })?;
    Ok(res)
}

/// Summarize active reservations for a node into whole-node vs per-GPU state.
pub fn node_reservation_state(db: &Connection, node_id: &str) -> HResult<NodeReservationState> {
    let list = active_reservations(db, Some(node_id))?;
    let mut state = NodeReservationState::default();
    for res in list {
        match &res.gpus {
            None => {
                if state.whole_node.is_none() {
                    state.whole_node = Some(res);
                }
            }
            Some(gpus) => {
                for g in gpus {
                    state.reserved_gpus.entry(*g).or_insert_with(|| res.clone());
                }
            }
        }
    }
    Ok(state)
}

/// Check whether a spawn on `(node_id, target_gpus)` is permitted, honoring an
/// optional holder `reservation_id`.
///
/// Returns:
/// - `Ok(Ok(()))` if allowed;
/// - `Ok(Err((409, msg)))` if `reservation_id` is invalid, expired, or does not cover `(node_id, target_gpus)`;
/// - `Ok(Err((503, msg)))` if blocked by another active reservation on `node_id`.
pub fn check_spawn_allowed(
    db: &Connection,
    node_id: &str,
    target_gpus: &[i64],
    reservation_id: Option<&str>,
) -> HResult<Result<(), (u16, String)>> {
    prune_expired(db)?;
    if let Some(rid) = reservation_id {
        let Some(held) = get_active(db, rid)? else {
            return Ok(Err((
                409,
                format!("reservation '{rid}' not found or expired"),
            )));
        };
        if held.node_id != node_id {
            return Ok(Err((
                409,
                format!(
                    "reservation '{rid}' belongs to node '{}', not '{node_id}'",
                    held.node_id
                ),
            )));
        }
        if !held.covers_spawn(target_gpus) {
            return Ok(Err((
                409,
                format!(
                    "reservation '{rid}' ({}) on node '{node_id}' does not cover requested GPUs {:?}",
                    held.scope_label(),
                    target_gpus
                ),
            )));
        }
    }
    let active = active_reservations(db, Some(node_id))?;
    for res in active {
        if reservation_id == Some(res.id.as_str()) {
            continue;
        }
        if res.blocks_spawn(target_gpus) {
            return Ok(Err((503, format_block_reason(node_id, &res))));
        }
    }
    Ok(Ok(()))
}

/// Return any active reservation blocking `(node_id, target_gpus)`.
pub fn blocking_reservation(
    db: &Connection,
    node_id: &str,
    target_gpus: &[i64],
) -> HResult<Option<Reservation>> {
    let active = active_reservations(db, Some(node_id))?;
    Ok(active.into_iter().find(|r| r.blocks_spawn(target_gpus)))
}

/// Delete all reservations for a node (used by `DELETE /api/nodes/{node_id}`).
pub fn delete_for_node(db: &Connection, node_id: &str) -> HResult<()> {
    db.execute("delete from node_reservations where node_id = ?", [node_id])?;
    Ok(())
}

// ── HTTP helpers ──────────────────────────────────────────────────────

fn json_error(status: u16, msg: impl Into<String>) -> Reply {
    Reply::value(status, &json!({"error": msg.into()}))
}

fn parse_ttl(payload: &Value) -> Result<i64, Reply> {
    let Some(raw) = payload.get("ttl_s").filter(|v| !v.is_null()) else {
        return Ok(DEFAULT_TTL_S);
    };
    let ttl = raw
        .as_i64()
        .or_else(|| {
            raw.as_f64()
                .filter(|f| f.is_finite() && f.fract() == 0.0)
                .map(|f| f as i64)
        })
        .ok_or_else(|| json_error(400, "ttl_s must be an integer"))?;
    if !(MIN_TTL_S..=MAX_TTL_S).contains(&ttl) {
        return Err(json_error(
            400,
            format!("ttl_s must be between {MIN_TTL_S} and {MAX_TTL_S} seconds"),
        ));
    }
    Ok(ttl)
}

fn parse_gpus_field(payload: &Value) -> Result<Option<Vec<i64>>, Reply> {
    let Some(raw) = payload.get("gpus").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let Some(arr) = raw.as_array() else {
        return Err(json_error(
            400,
            "gpus must be null (whole node) or a non-empty array of non-negative GPU indices",
        ));
    };
    if arr.is_empty() {
        return Err(json_error(
            400,
            "gpus must not be empty; omit gpus or pass null to reserve the whole node",
        ));
    }
    let mut set = BTreeSet::new();
    for item in arr {
        let Some(idx) = item.as_i64().filter(|&i| i >= 0) else {
            return Err(json_error(
                400,
                "gpus entries must be non-negative integers",
            ));
        };
        set.insert(idx);
    }
    Ok(Some(set.into_iter().collect()))
}

fn parse_opt_text(payload: &Value, key: &str, max_len: usize) -> Result<Option<String>, Reply> {
    let Some(raw) = payload.get(key).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let Some(text) = raw.as_str() else {
        return Err(json_error(400, format!("{key} must be a string")));
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > max_len {
        return Err(json_error(
            400,
            format!("{key} must be at most {max_len} characters"),
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    let prefix = format!("{key}=");
    for pair in query.trim_start_matches('?').split('&') {
        if let Some(val) = pair.strip_prefix(&prefix)
            && !val.is_empty()
        {
            return Some(val);
        }
    }
    None
}

fn node_exists(db: &Connection, node_id: &str) -> HResult<bool> {
    Ok(db
        .prepare("select node_id from nodes where node_id = ?")?
        .exists([node_id])?)
}

fn generate_id(db: &Connection) -> HResult<String> {
    Ok(
        db.query_row("select 'res-' || lower(hex(randomblob(8)))", [], |r| {
            r.get(0)
        })?,
    )
}

fn service_overlaps_reservation(svc: &Value, reserved_gpus: Option<&[i64]>) -> bool {
    let Some(target) = reserved_gpus else {
        return true;
    };
    let svc_gpus = extract_gpu_indices(svc.get("gpus"));
    if svc_gpus.iter().any(|g| target.contains(g)) {
        return true;
    }
    if let Some(Value::Object(vram)) = svc.get("vram_mb") {
        for (k, v) in vram {
            if let Ok(idx) = k.parse::<i64>()
                && v.as_f64().is_some_and(|mb| mb > 0.0)
                && target.contains(&idx)
            {
                return true;
            }
        }
    }
    false
}

/// Evict running services on `node_id` that overlap `reserved_gpus` (`None` = all).
async fn evict_services(
    app: &Arc<App>,
    node_id: &str,
    reserved_gpus: Option<&[i64]>,
    grace_s: Option<f64>,
) -> (Vec<Value>, Vec<Value>) {
    let agent_url = {
        let db = app.db();
        lookup_agent(&db, &Sql::Text(node_id.to_owned()))
            .ok()
            .flatten()
    };
    let Some(agent_url) = agent_url else {
        return (Vec::new(), Vec::new());
    };
    let list_url = format!("{agent_url}/services");
    let response = match rpc::get_fast(app, &list_url).await {
        Ok(r) if rpc::is_2xx(&r) => r,
        Ok(r) => {
            return (
                Vec::new(),
                vec![json!({"error": format!("agent /services returned HTTP {}", r.status)})],
            );
        }
        Err(err) => {
            return (
                Vec::new(),
                vec![json!({"error": format!("agent unreachable: {err}")})],
            );
        }
    };
    let services = match parse_body(&response.body) {
        Ok((_, Value::Array(items))) => items,
        _ => return (Vec::new(), Vec::new()),
    };

    let mut evicted = Vec::new();
    let mut errors = Vec::new();
    let mut evicted_profiles = Vec::new();

    for svc in services {
        if opt(&svc, "stale").ok().flatten() == Some(&Value::Bool(true)) {
            continue;
        }
        let state = opt(&svc, "state")
            .ok()
            .flatten()
            .and_then(Value::as_str)
            .unwrap_or("running");
        if state == "failed" {
            continue;
        }
        let alive = opt(&svc, "alive").ok().flatten();
        if alive == Some(&Value::Bool(false)) && state != "starting" && state != "loading" {
            continue;
        }
        // Skip shared-LoRA member entries; stopping the shared server stops the
        // underlying process cleanly.
        if let Some(sh) = opt(&svc, "shared").ok().flatten()
            && opt(sh, "role").ok().flatten().and_then(Value::as_str) == Some("member")
        {
            continue;
        }
        if !service_overlaps_reservation(&svc, reserved_gpus) {
            continue;
        }
        let Some(id_val) = svc.get("id") else {
            continue;
        };
        let id = concat(id_val);
        let profile = svc.get("profile").map(concat).unwrap_or_default();
        let port = svc.get("port").cloned().unwrap_or(Value::Null);
        let gpus = svc.get("gpus").cloned().unwrap_or_else(|| json!([]));

        let mut stop_fields = vec![("id".to_owned(), HValue::Str(id.clone()))];
        if let Some(g) = grace_s {
            stop_fields.push(("grace_s".to_owned(), HValue::Float(g)));
        }
        let stop_payload = HValue::Obj(stop_fields);
        let stop_url = format!("{agent_url}/services/stop");
        match rpc::post_json(app, &stop_url, &stop_payload).await {
            Ok(r) if rpc::is_2xx(&r) => {
                if !profile.is_empty() {
                    evicted_profiles.push(profile.clone());
                }
                evicted.push(json!({
                    "id": id,
                    "profile": profile,
                    "port": port,
                    "gpus": gpus,
                }));
            }
            Ok(r) => {
                errors.push(json!({
                    "id": id,
                    "profile": profile,
                    "error": format!("stop returned HTTP {}: {}", r.status, r.body),
                }));
            }
            Err(err) => {
                errors.push(json!({
                    "id": id,
                    "profile": profile,
                    "error": format!("stop request failed: {err}"),
                }));
            }
        }
    }

    if !evicted.is_empty() {
        app.target_cache.clear();
        for profile in &evicted_profiles {
            app.cold_starts.invalidate(profile);
        }
    }

    (evicted, errors)
}

// ── HTTP route handlers ───────────────────────────────────────────────

/// `GET /api/reservations` (optional `?node_id=...`).
pub fn list_reservations(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    if req.route_path() != "/api/reservations" {
        return Ok(Reply::json(404, r#"{"error":"not found"}"#));
    }
    let node_filter = query_param(req.query(), "node_id");
    let db = app.db();
    let list = active_reservations(&db, node_filter)?;
    let out: Vec<Value> = list.iter().map(Reservation::to_json).collect();
    Ok(Reply::value(200, &Value::Array(out)))
}

/// `GET /api/nodes/{node_id}/reservations`.
pub fn list_reservations_for(app: &Arc<App>, node_id: &str) -> HResult<Reply> {
    if node_id.is_empty() {
        return Ok(json_error(400, "node_id required"));
    }
    let db = app.db();
    if !node_exists(&db, node_id)? {
        return Ok(json_error(404, format!("no such node: {node_id}")));
    }
    let list = active_reservations(&db, Some(node_id))?;
    let out: Vec<Value> = list.iter().map(Reservation::to_json).collect();
    Ok(Reply::value(200, &Value::Array(out)))
}

/// `POST /api/nodes/{node_id}/reservations`.
pub async fn create_reservation(app: &Arc<App>, node_id: &str, req: &Req) -> HResult<Reply> {
    if node_id.is_empty() {
        return Ok(json_error(400, "node_id required"));
    }
    let Ok(payload) = serde_json::from_str::<Value>(&req.body) else {
        return Ok(json_error(400, "invalid JSON body"));
    };
    if !payload.is_object() {
        return Ok(json_error(400, "request body must be a JSON object"));
    }
    let owner = match parse_opt_text(&payload, "owner", MAX_OWNER_LEN) {
        Ok(Some(v)) => v,
        Ok(None) => return Ok(json_error(400, "owner is required")),
        Err(reply) => return Ok(reply),
    };
    let reason = match parse_opt_text(&payload, "reason", MAX_REASON_LEN) {
        Ok(v) => v,
        Err(reply) => return Ok(reply),
    };
    let job_id = match parse_opt_text(&payload, "job_id", MAX_JOB_ID_LEN) {
        Ok(v) => v,
        Err(reply) => return Ok(reply),
    };
    let gpus = match parse_gpus_field(&payload) {
        Ok(v) => v,
        Err(reply) => return Ok(reply),
    };
    let ttl_s = match parse_ttl(&payload) {
        Ok(v) => v,
        Err(reply) => return Ok(reply),
    };
    let evict = match payload.get("evict") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        _ => return Ok(json_error(400, "evict must be a boolean")),
    };
    let grace_s = match payload.get("grace_s") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_f64().filter(|f| f.is_finite() && *f >= 0.0) {
            Some(g) => Some(g),
            None => return Ok(json_error(400, "grace_s must be a non-negative number")),
        },
    };

    let (reservation, renewed) = {
        let db = app.db();
        if !node_exists(&db, node_id)? {
            return Ok(json_error(404, format!("no such node: {node_id}")));
        }
        db.execute_batch("begin immediate")?;
        let outcome = (|| -> HResult<Result<(Reservation, bool), Reply>> {
            prune_expired(&db)?;
            let existing = active_reservations(&db, Some(node_id))?;

            // Idempotent renewal when the same (owner, job_id, gpus) already holds a lease.
            if let Some(ref jid) = job_id
                && let Some(matched) = existing.iter().find(|r| {
                    r.owner == owner && r.job_id.as_deref() == Some(jid.as_str()) && r.gpus == gpus
                })
            {
                let modifier = format!("+{ttl_s} seconds");
                if let Some(ref new_reason) = reason {
                    db.execute(
                        "update node_reservations set expires_at = datetime('now', ?), reason = ? where id = ?",
                        (&modifier, new_reason, &matched.id),
                    )?;
                } else {
                    db.execute(
                        "update node_reservations set expires_at = datetime('now', ?) where id = ?",
                        (&modifier, &matched.id),
                    )?;
                }
                let updated = get_active(&db, &matched.id)?
                    .ok_or_else(|| Internal("renewed reservation vanished".into()))?;
                return Ok(Ok((updated, true)));
            }

            // Conflict check against all active reservations on this node.
            let conflicts: Vec<Value> = existing
                .iter()
                .filter(|r| r.conflicts_with_scope(gpus.as_deref()))
                .map(Reservation::to_json)
                .collect();
            if !conflicts.is_empty() {
                let first = existing
                    .iter()
                    .find(|r| r.conflicts_with_scope(gpus.as_deref()))
                    .unwrap();
                let mut err_obj = Map::new();
                err_obj.insert(
                    "error".into(),
                    json!(format!(
                        "reservation conflict: {}",
                        format_block_reason(node_id, first)
                    )),
                );
                err_obj.insert("conflicts".into(), Value::Array(conflicts));
                return Ok(Err(Reply::value(409, &Value::Object(err_obj))));
            }

            let id = generate_id(&db)?;
            let gpus_json = gpus
                .as_ref()
                .map(|list| serde_json::to_string(list).unwrap_or_else(|_| "[]".into()));
            let modifier = format!("+{ttl_s} seconds");
            db.execute(
                "insert into node_reservations \
                 (id, node_id, gpus_json, owner, reason, job_id, created_at, expires_at) \
                 values (?, ?, ?, ?, ?, ?, datetime('now'), datetime('now', ?))",
                (
                    &id,
                    node_id,
                    gpus_json.as_deref(),
                    &owner,
                    reason.as_deref(),
                    job_id.as_deref(),
                    &modifier,
                ),
            )?;
            let created = get_active(&db, &id)?
                .ok_or_else(|| Internal("created reservation vanished".into()))?;
            Ok(Ok((created, false)))
        })();

        match outcome {
            Ok(Ok(pair)) => {
                db.execute_batch("commit")?;
                pair
            }
            Ok(Err(reply)) => {
                let _ = db.execute_batch("rollback");
                return Ok(reply);
            }
            Err(err) => {
                let _ = db.execute_batch("rollback");
                return Err(err);
            }
        }
    };

    let (evicted, evict_errors) = if evict {
        Box::pin(evict_services(
            app,
            node_id,
            reservation.gpus.as_deref(),
            grace_s,
        ))
        .await
    } else {
        (Vec::new(), Vec::new())
    };

    let status = if renewed { 200 } else { 201 };
    Ok(Reply::value(
        status,
        &json!({
            "reservation": reservation.to_json(),
            "evicted": evicted,
            "evict_errors": evict_errors,
            "renewed": renewed,
        }),
    ))
}

/// `POST /api/reservations/{id}/renew`.
pub fn renew_reservation(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let rest = req
        .route_path()
        .strip_prefix("/api/reservations/")
        .unwrap_or_default();
    let Some(id) = rest.strip_suffix("/renew") else {
        return Ok(Reply::json(404, r#"{"error":"not found"}"#));
    };
    if id.is_empty() || id.contains('/') {
        return Ok(Reply::json(404, r#"{"error":"not found"}"#));
    }
    let payload: Value = if req.body.trim().is_empty() {
        json!({})
    } else {
        match serde_json::from_str(&req.body) {
            Ok(v @ Value::Object(_)) => v,
            _ => return Ok(json_error(400, "invalid JSON body")),
        }
    };
    let ttl_s = match parse_ttl(&payload) {
        Ok(v) => v,
        Err(reply) => return Ok(reply),
    };
    let db = app.db();
    prune_expired(&db)?;
    let modifier = format!("+{ttl_s} seconds");
    let updated = db.execute(
        "update node_reservations set expires_at = datetime('now', ?) \
         where id = ? and expires_at > datetime('now')",
        (&modifier, id),
    )?;
    if updated == 0 {
        return Ok(json_error(
            404,
            format!("reservation '{id}' not found or expired"),
        ));
    }
    let Some(res) = get_active(&db, id)? else {
        return Ok(json_error(
            404,
            format!("reservation '{id}' not found or expired"),
        ));
    };
    Ok(Reply::value(200, &json!({"reservation": res.to_json()})))
}

/// `DELETE /api/reservations/{id}`.
pub fn delete_reservation(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let id = req
        .route_path()
        .strip_prefix("/api/reservations/")
        .unwrap_or_default();
    if id.is_empty() || id.contains('/') {
        return Ok(Reply::json(404, r#"{"error":"not found"}"#));
    }
    let db = app.db();
    prune_expired(&db)?;
    let deleted = db.execute("delete from node_reservations where id = ?", [id])?;
    if deleted == 0 {
        return Ok(json_error(
            404,
            format!("reservation '{id}' not found or expired"),
        ));
    }
    Ok(Reply::value(200, &json!({"released": true, "id": id})))
}
