//! Spawn and placement, following v0.9.7 `cp/cp.hml`: `handle_spawn_proxy`,
//! `handle_placement_preview` and their helpers (`pick_gpu_subset`,
//! `pick_placement_via_alias`, `pick_placement`, `gpu_free_mb`,
//! `shared_join_cost_mb`, `find_shared_join`, `local_decl_on_node`,
//! `pick_placement_local`, `extract_port`, `port_free_on_agent`,
//! `pick_port`, `resolve_device`, `is_valid_device`, `apply_device`;
//! `device_label` is replaced by [`device_for_gpus`], C82).
//!
//! The profile forwarded to the agent is kept as an ordered
//! [`HValue`] (stored member order, `intent.gpu_layers` rewritten in
//! place), because the agent renders argv in `intent` order. Placement
//! logic reads a serde view of the same value.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use rusqlite::Connection;
use rusqlite::types::Value as Sql;
use serde_json::{Map, Value, json};

use crate::App;
use crate::gguf;
use crate::hjson::HValue;
use crate::http::{Reply, Req};
use crate::hval::{self, HResult, Internal, bind, concat, opt, req as field};
use crate::lora_share;
use crate::profiles::{fetch_profile_by_name, parse_body};
use crate::registry::{list_all_agents, lookup_agent, node_is_live};
use crate::rpc;
use crate::services::resolve_profile_name;

const MULTI_GPU_OVERHEAD_FRACTION: f64 = 0.10;
const SHARED_LORA_DEFAULT_MB: f64 = 512.0;
const PORT_PROBE_MAX_ATTEMPTS: usize = 50;
/// Above this many GPUs on one node, `pick_gpu_subset` uses an equivalent
/// selection instead of enumerating every bitmask (2^n).
const EXHAUSTIVE_GPU_LIMIT: usize = 16;

/// A placement decision.
#[derive(Debug, Clone)]
pub struct Pick {
    pub node_id: Value,
    pub agent_url: String,
    pub gpu_indices: Value,
    pub tensor_split: Value,
    pub est_mb: Value,
    pub model_path: Value,
    pub decl: Value,
}

/// Query rows as JSON objects keyed by column name.
pub(crate) fn rows(db: &Connection, sql: &str, params: Vec<Sql>) -> HResult<Vec<Value>> {
    let mut statement = db.prepare(sql)?;
    let names: Vec<String> = statement.column_names().map(str::to_owned).collect();
    let out = statement
        .query_map(rusqlite::params_from_iter(params), |row| {
            let mut map = Map::new();
            for (i, name) in names.iter().enumerate() {
                map.insert(name.clone(), hval::from_sql(row.get::<_, Sql>(i)?));
            }
            Ok(Value::Object(map))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(out)
}

fn stale_window(app: &App) -> Sql {
    Sql::Text(format!("-{} seconds", app.config.stale_node_seconds))
}

/// `parse(text)` of a stored JSON column into a serde view.
fn parse_json(text: &Value) -> HResult<Value> {
    Ok(parse_body(text.as_str().unwrap_or(""))?.1)
}

/// Hemlock `==` between two scalars: numbers compare by value.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        _ => a == b,
    }
}

fn number(value: &Value) -> HResult<f64> {
    value
        .as_f64()
        .ok_or_else(|| Internal("arithmetic on a non-number".into()))
}

fn f64_value(x: f64) -> Value {
    serde_json::Number::from_f64(x).map_or(Value::Null, Value::Number)
}

/// `profile?.intent?.gpu_layers`.
fn gpu_layers(profile: &Value) -> HResult<Option<Value>> {
    Ok(match opt(profile, "intent")? {
        Some(intent) => opt(intent, "gpu_layers")?.cloned(),
        None => None,
    })
}

fn is_zero(value: Option<&Value>) -> bool {
    matches!(value, Some(Value::Number(n)) if n.as_f64() == Some(0.0))
}

fn as_list(value: &Value) -> HResult<&Vec<Value>> {
    match value {
        Value::Array(items) => Ok(items),
        _ => Err(Internal("expected a list".into())),
    }
}

/// `"" + v` for a value that may be absent (`null`).
fn concat_or_null(value: Option<&Value>) -> String {
    value.map_or_else(|| "null".to_owned(), concat)
}

// ── GPU subset ────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub struct Subset {
    pub indices: Vec<Value>,
    pub tensor_split: Vec<Value>,
}

/// Effective VRAM threshold `pick_gpu_subset` enforces: `est_mb` plus the
/// 10% headroom margin.
fn required_vram_mb(est_mb: f64) -> f64 {
    est_mb * (1.0 + MULTI_GPU_OVERHEAD_FRACTION)
}

/// `pick_gpu_subset(gpus, needed_mb)`: the smallest set of GPUs whose free
/// memory covers `needed_mb` + 10%; within a size, the largest total, and
/// on a tie the first in bitmask order.
pub fn pick_gpu_subset(gpus: &Value, needed_mb: f64) -> HResult<Option<Subset>> {
    let list = as_list(gpus)?;
    let n = list.len();
    if n == 0 {
        return Ok(None);
    }
    // Every GPU's fields are read on the first pass of the release loop.
    let mut entries = Vec::with_capacity(n);
    for g in list {
        let index = field(g, "index")?.clone();
        let free = field(g, "free_mb")?.clone();
        entries.push((index, free.clone(), number(&free)?.trunc()));
    }
    let needed = required_vram_mb(needed_mb);
    let chosen = if n <= EXHAUSTIVE_GPU_LIMIT {
        exhaustive(&entries, needed)
    } else {
        greedy(&entries, needed)
    };
    Ok(chosen.map(|bits| Subset {
        indices: bits.iter().map(|&i| entries[i].0.clone()).collect(),
        tensor_split: bits.iter().map(|&i| entries[i].1.clone()).collect(),
    }))
}

fn exhaustive(entries: &[(Value, Value, f64)], needed: f64) -> Option<Vec<usize>> {
    let n = entries.len();
    for size in 1..=n {
        let mut best: Option<(f64, Vec<usize>)> = None;
        for mask in 1u64..(1u64 << n) {
            if mask.count_ones() as usize != size {
                continue;
            }
            let bits: Vec<usize> = (0..n).filter(|b| mask & (1 << b) != 0).collect();
            let total: f64 = bits.iter().map(|&b| entries[b].2).sum();
            if total >= needed && best.as_ref().is_none_or(|(t, _)| total > *t) {
                best = Some((total, bits));
            }
        }
        if let Some((_, bits)) = best {
            return Some(bits);
        }
    }
    None
}

/// Same answer without enumerating: for each size the best total is the
/// largest `size` values, and the first such mask takes the lowest
/// positions among equal values.
fn greedy(entries: &[(Value, Value, f64)], needed: f64) -> Option<Vec<usize>> {
    let mut order: Vec<usize> = (0..entries.len()).collect();
    order.sort_by(|&a, &b| {
        entries[b]
            .2
            .partial_cmp(&entries[a].2)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.cmp(&b))
    });
    for size in 1..=entries.len() {
        let total: f64 = order[..size].iter().map(|&i| entries[i].2).sum();
        if total >= needed {
            let mut bits = order[..size].to_vec();
            bits.sort_unstable();
            return Some(bits);
        }
    }
    None
}

fn subset_pick(
    node_id: Value,
    agent_url: String,
    subset: Subset,
    est_mb: f64,
    model_path: Value,
) -> Pick {
    let split = if subset.indices.len() > 1 {
        Value::Array(subset.tensor_split)
    } else {
        Value::Null
    };
    Pick {
        node_id,
        agent_url,
        gpu_indices: Value::Array(subset.indices),
        tensor_split: split,
        est_mb: f64_value(est_mb),
        model_path,
        decl: Value::Null,
    }
}

// ── catalog and path placement ────────────────────────────────────────

/// `nodes_with_alias`, in placement rank order (C89, #70): the node that
/// registered first (`nodes.registered_at`, written once by the first
/// `/register` and never by a heartbeat), then `node_id`; rows of a node
/// with no `nodes` row last. This is the order unpinned catalog placement
/// tries nodes in, for spawn, auto-spawn and the placement preview alike:
/// the first node in it that fits wins. v0.9.7 leaves the order to SQLite
/// (`node_models` rowid order in practice), and every heartbeat deletes and
/// re-inserts its node's rows, so between two nodes that both fit its
/// choice follows heartbeat phase. Rowids start out in registration order,
/// so on a fleet whose heartbeats have not yet reshuffled them both CPs
/// pick the same node. `(node_id, alias)` is the table's primary key, so
/// the order is total.
pub fn nodes_with_alias(db: &Connection, alias: &Value) -> HResult<Vec<Value>> {
    rows(
        db,
        "select m.node_id as node_id, m.path as path, m.size_mb as size_mb, \
         m.architecture as architecture, m.n_layers as n_layers, m.n_heads as n_heads, \
         m.n_kv_heads as n_kv_heads, m.embedding_length as embedding_length, \
         m.claimed_context as claimed_context, m.source_url as source_url \
         from node_models m left join nodes n on n.node_id = m.node_id where m.alias = ? \
         order by n.registered_at is null, n.registered_at asc, m.node_id asc",
        vec![bind(alias)?],
    )
}

/// C83 (#26): whether `node_id` passes the `only` node filter (`None`
/// passes every node).
fn on_node(only: Option<&Value>, node_id: &Value) -> bool {
    only.is_none_or(|o| same(o, node_id))
}

/// `pick_placement_via_alias(alias, profile)`; C83 (#26): `only` keeps
/// the search to that node. C89 (#70): nodes are tried in
/// [`nodes_with_alias`] order, so `POST /services`, `/v1/llama` auto-spawn
/// and `POST /api/placement_preview` all pick the same node, whatever order
/// the heartbeats wrote the catalog rows in.
pub fn pick_placement_via_alias(
    app: &App,
    alias: &Value,
    profile: &Value,
    only: Option<&Value>,
) -> HResult<Option<Pick>> {
    let db = app.db();
    let mut candidates = nodes_with_alias(&db, alias)?;
    candidates.retain(|c| c.get("node_id").is_some_and(|n| on_node(only, n)));
    if candidates.is_empty() {
        return Ok(None);
    }
    let cpu_only = is_zero(gpu_layers(profile)?.as_ref());
    let mut best_cpu: Option<((bool, i64), Pick)> = None;
    for cand in candidates {
        let nodes = rows(
            &db,
            "select role, agent_url, hardware_json from nodes where node_id = ? \
             and agent_url is not null and state = 'active' \
             and last_seen_at > datetime('now', ?)",
            vec![bind(field(&cand, "node_id")?)?, stale_window(app)],
        )?;
        let Some(n) = nodes.first() else { continue };
        let node_id = field(&cand, "node_id")?.clone();
        let res_state = crate::reservations::node_reservation_state(&db, &concat(&node_id))?;
        if res_state.is_whole_node() {
            continue;
        }
        let (context, kv) = gguf::profile_context_and_kv(profile)?;
        // C78 (#24): a row without ingredients is sized by its weights, or
        // not at all; v0.9.7 throws (500).
        let est = gguf::estimate_catalog_row(&cand, context, &kv)?;
        let agent_url = concat(field(n, "agent_url")?);
        let model_path = field(&cand, "path")?.clone();
        if cpu_only {
            let role = n.get("role").map(concat).unwrap_or_default();
            let summary = node_ram_summary(concat(&node_id), role, field(n, "hardware_json")?)?;
            if !fits_ram(&summary, est.total_mb()) {
                continue;
            }
            let rank = cpu_candidate_rank(&summary);
            let pick = Pick {
                node_id,
                agent_url,
                gpu_indices: json!([]),
                tensor_split: Value::Null,
                est_mb: est.total_mb().map_or(Value::Null, f64_value),
                model_path,
                decl: Value::Null,
            };
            if best_cpu
                .as_ref()
                .is_none_or(|(best_rank, _)| rank > *best_rank)
            {
                best_cpu = Some((rank, pick));
            }
            continue;
        }
        // An unsized row cannot be fitted to a GPU: try the next one.
        let Some(total_mb) = est.total_mb() else {
            continue;
        };
        let hw = parse_json(field(n, "hardware_json")?)?;
        let raw_gpus = opt(&hw, "gpus")?.cloned().unwrap_or_else(|| json!([]));
        let gpus = crate::reservations::filter_unreserved_gpus(&raw_gpus, &res_state);
        if let Some(subset) = pick_gpu_subset(&gpus, total_mb)? {
            return Ok(Some(subset_pick(
                node_id, agent_url, subset, total_mb, model_path,
            )));
        }
    }
    Ok(best_cpu.map(|(_, pick)| pick))
}

/// Summary of a live node's total free GPU VRAM for placement diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeVramSummary {
    pub node_id: String,
    pub total_free_mb: i64,
    pub gpu_count: usize,
}

/// Summary of a live node's free system RAM and CPU count for CPU placement
/// ranking and diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeRamSummary {
    pub node_id: String,
    pub role: String,
    pub ram_free_mb: Option<i64>,
    pub ram_total_mb: Option<i64>,
    pub cpu_cores: Option<i64>,
}

/// Why [`pick_placement_via_alias`] returned `None`.
#[derive(Debug, Clone)]
pub enum AliasPlacementMiss {
    /// No node (matching `only`, if given) has `alias` in `node_models`.
    NotInCatalog,
    /// `alias` is in `node_models`, but every matching node is unavailable
    /// (stale heartbeat, not `active`, or no `agent_url`).
    NoLiveNode { unavailable: Vec<(String, String)> },
    /// At least one live active node has `alias`, and every live active row
    /// lacks a usable `size_mb` (on a GPU profile).
    Unsized { reason: String },
    /// At least one live active node has `alias` with a usable size estimate,
    /// but no GPU subset on any live active candidate fits.
    InsufficientVram {
        context: i64,
        est_mb: f64,
        required_mb: f64,
        weights_only: bool,
        candidates: Vec<NodeVramSummary>,
        unavailable: Vec<(String, String)>,
    },
    /// At least one live active node has `alias` with a usable size estimate,
    /// but no live active candidate has enough free RAM for CPU placement.
    InsufficientRam {
        context: i64,
        est_mb: f64,
        required_mb: f64,
        weights_only: bool,
        candidates: Vec<NodeRamSummary>,
        unavailable: Vec<(String, String)>,
    },
}

fn node_gpu_summary(node_id: String, hw_json: &Value) -> HResult<NodeVramSummary> {
    let hw = parse_json(hw_json)?;
    let gpus = opt(&hw, "gpus")?.cloned().unwrap_or_else(|| json!([]));
    let list = as_list(&gpus)?;
    let mut total_free_mb: i64 = 0;
    for g in list {
        total_free_mb += number(field(g, "free_mb")?)?.trunc() as i64;
    }
    Ok(NodeVramSummary {
        node_id,
        total_free_mb,
        gpu_count: list.len(),
    })
}

fn node_ram_summary(node_id: String, role: String, hw_json: &Value) -> HResult<NodeRamSummary> {
    let hw = parse_json(hw_json)?;
    let opt_i64 = |key: &str| -> HResult<Option<i64>> {
        Ok(opt(&hw, key)?
            .and_then(|v| number(v).ok())
            .map(|n| n.trunc() as i64))
    };
    Ok(NodeRamSummary {
        node_id,
        role,
        ram_free_mb: opt_i64("ram_free_mb")?,
        ram_total_mb: opt_i64("ram_total_mb")?,
        cpu_cores: opt_i64("cpu_cores")?,
    })
}

fn fits_ram(summary: &NodeRamSummary, est_mb: Option<f64>) -> bool {
    let (Some(est), Some(free_mb)) = (est_mb, summary.ram_free_mb) else {
        return true;
    };
    (free_mb as f64) >= required_vram_mb(est)
}

/// Rank CPU candidates: dedicated `role == "cpu"` nodes first (keeping GPU
/// boxes free for GPU workloads), then higher free RAM.
fn cpu_candidate_rank(summary: &NodeRamSummary) -> (bool, i64) {
    (
        summary.role == "cpu",
        summary.ram_free_mb.unwrap_or(i64::MIN),
    )
}

/// Whether `node_id` is a CPU-only node (`role == "cpu"` or no GPUs in its
/// reported hardware). Used to auto-adapt `device: "auto"` when a caller
/// explicitly targets a CPU-only node.
fn node_is_cpu_only(db: &Connection, node_id: &Value) -> HResult<bool> {
    let found = rows(
        db,
        "select role, hardware_json from nodes where node_id = ?",
        vec![bind(node_id)?],
    )?;
    let Some(row) = found.first() else {
        return Ok(false);
    };
    if row.get("role").and_then(Value::as_str) == Some("cpu") {
        return Ok(true);
    }
    let Some(hw_json) = row.get("hardware_json").filter(|v| !v.is_null()) else {
        return Ok(false);
    };
    let Ok(hw) = parse_json(hw_json) else {
        return Ok(false);
    };
    Ok(match opt(&hw, "gpus")? {
        Some(Value::Array(list)) => list.is_empty(),
        _ => false,
    })
}

fn format_node_vram(c: &NodeVramSummary) -> String {
    match c.gpu_count {
        0 => format!("{} (no GPUs)", c.node_id),
        1 => format!("{} ({} MB free)", c.node_id, c.total_free_mb),
        n => format!(
            "{} ({} MB free across {n} GPUs)",
            c.node_id, c.total_free_mb
        ),
    }
}

fn format_node_ram(c: &NodeRamSummary) -> String {
    let cores = c
        .cpu_cores
        .map(|n| format!(", {n} cores"))
        .unwrap_or_default();
    match c.ram_free_mb {
        Some(free) => format!("{} ({free} MB free RAM{cores})", c.node_id),
        None => format!("{} (RAM unknown{cores})", c.node_id),
    }
}

fn format_unavailable_nodes(nodes: &[(String, String)]) -> String {
    nodes
        .iter()
        .map(|(node, reason)| format!("{node} ({reason})"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_vram_need(est_mb: f64, required_mb: f64, weights_only: bool) -> String {
    let est = est_mb.trunc() as i64;
    let req = required_mb.ceil() as i64;
    if weights_only {
        format!("need ~{req} MB ({est} MB weights + 10% headroom; KV cache not counted)")
    } else {
        format!("need ~{req} MB ({est} MB + 10% headroom)")
    }
}

fn candidates_json(candidates: &[NodeVramSummary]) -> Value {
    Value::Array(
        candidates
            .iter()
            .map(|c| {
                json!({
                    "node_id": c.node_id,
                    "total_free_mb": c.total_free_mb,
                    "gpu_count": c.gpu_count,
                })
            })
            .collect(),
    )
}

fn ram_candidates_json(candidates: &[NodeRamSummary]) -> Value {
    Value::Array(
        candidates
            .iter()
            .map(|c| {
                json!({
                    "node_id": c.node_id,
                    "role": c.role,
                    "ram_free_mb": c.ram_free_mb,
                    "ram_total_mb": c.ram_total_mb,
                    "cpu_cores": c.cpu_cores,
                })
            })
            .collect(),
    )
}

fn unavailable_json(unavailable: &[(String, String)]) -> Value {
    Value::Array(
        unavailable
            .iter()
            .map(|(node, reason)| json!({"node_id": node, "reason": reason}))
            .collect(),
    )
}

/// Explain why [`pick_placement_via_alias`] returned `None`, distinguishing
/// between a truly missing alias, catalog rows only on unavailable
/// (stale/draining/disabled) nodes, unsized catalog entries, and insufficient
/// free VRAM or RAM on live candidate nodes.
pub fn diagnose_alias_miss(
    app: &App,
    alias: &Value,
    profile: &Value,
    only: Option<&Value>,
) -> HResult<AliasPlacementMiss> {
    let db = app.db();
    let mut rows_for_alias = nodes_with_alias(&db, alias)?;
    rows_for_alias.retain(|c| c.get("node_id").is_some_and(|n| on_node(only, n)));
    if rows_for_alias.is_empty() {
        return Ok(AliasPlacementMiss::NotInCatalog);
    }
    let cpu_only = is_zero(gpu_layers(profile)?.as_ref());
    let (context, kv) = gguf::profile_context_and_kv(profile)?;

    let mut unavailable = Vec::new();
    let mut vram_candidates = Vec::new();
    let mut ram_candidates = Vec::new();
    let mut unsized_live = 0usize;
    let mut sized_est: Option<(f64, bool)> = None;

    for cand in rows_for_alias {
        let node_id = field(&cand, "node_id")?;
        let node_id_s = concat(node_id);
        let found = rows(
            &db,
            "select role, agent_url, state, hardware_json, last_seen_at > datetime('now', ?) as fresh \
             from nodes where node_id = ?",
            vec![stale_window(app), bind(node_id)?],
        )?;
        let Some(n) = found
            .first()
            .filter(|r| r.get("agent_url").is_some_and(|u| !u.is_null()))
        else {
            unavailable.push((node_id_s, "no agent_url".into()));
            continue;
        };
        let state = n.get("state").map(concat).unwrap_or_default();
        if state != "active" {
            unavailable.push((node_id_s, state));
            continue;
        }
        if !n.get("fresh").is_some_and(|f| same(f, &json!(1))) {
            unavailable.push((node_id_s, "stale".into()));
            continue;
        }
        let res_state = crate::reservations::node_reservation_state(&db, &node_id_s)?;
        if let Some(res) = res_state.whole_node.as_ref() {
            unavailable.push((node_id_s, crate::reservations::format_unavailable_tag(res)));
            continue;
        }
        let gpu_summary_filtered =
            |node_id: String, hw_json: &Value| -> HResult<Option<NodeVramSummary>> {
                if res_state.reserved_gpus.is_empty() {
                    return Ok(Some(node_gpu_summary(node_id, hw_json)?));
                }
                let hw = parse_json(hw_json)?;
                let raw_gpus = opt(&hw, "gpus")?.cloned().unwrap_or_else(|| json!([]));
                let filtered = crate::reservations::filter_unreserved_gpus(&raw_gpus, &res_state);
                let list = as_list(&filtered)?;
                if list.is_empty() {
                    return Ok(None);
                }
                let mut total_free_mb: i64 = 0;
                for g in list {
                    total_free_mb += number(field(g, "free_mb")?)?.trunc() as i64;
                }
                Ok(Some(NodeVramSummary {
                    node_id,
                    total_free_mb,
                    gpu_count: list.len(),
                }))
            };
        match gguf::estimate_catalog_row(&cand, context, &kv)? {
            gguf::RowEstimate::Unsized => {
                unsized_live += 1;
            }
            gguf::RowEstimate::Full(est) => {
                if sized_est.is_none() {
                    sized_est = Some((est.total_mb, false));
                }
                if cpu_only {
                    let role = n.get("role").map(concat).unwrap_or_default();
                    ram_candidates.push(node_ram_summary(
                        node_id_s,
                        role,
                        field(n, "hardware_json")?,
                    )?);
                } else if let Some(summary) =
                    gpu_summary_filtered(node_id_s.clone(), field(n, "hardware_json")?)?
                {
                    vram_candidates.push(summary);
                } else if let Some(res) = res_state.any_reservation() {
                    unavailable.push((node_id_s, crate::reservations::format_unavailable_tag(res)));
                }
            }
            gguf::RowEstimate::WeightsOnly(est) => {
                if sized_est.is_none() {
                    sized_est = Some((est.total_mb, true));
                }
                if cpu_only {
                    let role = n.get("role").map(concat).unwrap_or_default();
                    ram_candidates.push(node_ram_summary(
                        node_id_s,
                        role,
                        field(n, "hardware_json")?,
                    )?);
                } else if let Some(summary) =
                    gpu_summary_filtered(node_id_s.clone(), field(n, "hardware_json")?)?
                {
                    vram_candidates.push(summary);
                } else if let Some(res) = res_state.any_reservation() {
                    unavailable.push((node_id_s, crate::reservations::format_unavailable_tag(res)));
                }
            }
        }
    }

    if cpu_only {
        if ram_candidates.is_empty() {
            return Ok(AliasPlacementMiss::NoLiveNode { unavailable });
        }
        let (est_mb, weights_only) = sized_est.unwrap_or((0.0, false));
        let required_mb = required_vram_mb(est_mb);
        return Ok(AliasPlacementMiss::InsufficientRam {
            context,
            est_mb,
            required_mb,
            weights_only,
            candidates: ram_candidates,
            unavailable,
        });
    }

    if vram_candidates.is_empty() && unsized_live == 0 {
        return Ok(AliasPlacementMiss::NoLiveNode { unavailable });
    }
    if vram_candidates.is_empty() {
        return Ok(AliasPlacementMiss::Unsized {
            reason: format!(
                "the catalog entry for alias '{}' has no usable size_mb, so the CP cannot size it \
                 for a GPU; re-scan the node's models or run the profile on CPU (device: cpu)",
                concat(alias)
            ),
        });
    }
    let (est_mb, weights_only) = sized_est.unwrap_or((0.0, false));
    let required_mb = required_vram_mb(est_mb);
    Ok(AliasPlacementMiss::InsufficientVram {
        context,
        est_mb,
        required_mb,
        weights_only,
        candidates: vram_candidates,
        unavailable,
    })
}

/// The 503 reply when an alias exists in the catalog only on unavailable
/// (stale / non-active / URL-less) node(s).
pub fn alias_unavailable_reply(
    profile_name: &str,
    alias: &Value,
    unavailable: &[(String, String)],
    only: Option<&Value>,
    auto_spawn: bool,
) -> Reply {
    let prefix = if auto_spawn {
        "auto-spawn declined: "
    } else {
        ""
    };
    let on = only.map_or(String::new(), |n| format!(" on node {}", concat(n)));
    let msg = format!(
        "{prefix}alias '{}' for profile {profile_name}{on} is only on unavailable node(s): {}",
        concat(alias),
        format_unavailable_nodes(unavailable),
    );
    Reply::value(
        503,
        &json!({
            "error": msg,
            "alias": alias,
            "unavailable_nodes": unavailable_json(unavailable),
        }),
    )
}

/// The 503 reply when an alias resolves on live active node(s) but no GPU
/// subset has enough free VRAM.
pub fn alias_insufficient_vram_reply(
    profile_name: &str,
    alias: &Value,
    miss: &AliasPlacementMiss,
    only: Option<&Value>,
    auto_spawn: bool,
) -> Reply {
    let AliasPlacementMiss::InsufficientVram {
        context,
        est_mb,
        required_mb,
        weights_only,
        candidates,
        unavailable,
    } = miss
    else {
        return error_reply(
            503,
            format!("no GPU has enough free VRAM for {profile_name}"),
        );
    };
    let on = only.map_or(String::new(), |n| format!(" on node {}", concat(n)));
    let need = format_vram_need(*est_mb, *required_mb, *weights_only);
    let avail = candidates
        .iter()
        .map(format_node_vram)
        .collect::<Vec<_>>()
        .join(", ");
    let skipped = if unavailable.is_empty() {
        String::new()
    } else {
        format!(
            "; skipped unavailable node(s): {}",
            format_unavailable_nodes(unavailable)
        )
    };
    let msg = if auto_spawn {
        format!(
            "auto-spawn declined: no GPU{on} has enough free VRAM for {profile_name} (alias '{}') \
             at context {context}: {need}; available on node(s) with model: {avail}{skipped}",
            concat(alias),
        )
    } else {
        format!(
            "no GPU{on} has enough free VRAM for {profile_name} + this model at context {context}: \
             {need}; available on node(s) with model: {avail}{skipped}",
        )
    };
    let mut body = Map::new();
    body.insert("error".into(), Value::String(msg));
    body.insert("alias".into(), alias.clone());
    body.insert("context".into(), json!(context));
    body.insert("est_mb".into(), json!(est_mb.trunc() as i64));
    body.insert("required_mb".into(), json!(required_mb.ceil() as i64));
    body.insert("candidates".into(), candidates_json(candidates));
    if !unavailable.is_empty() {
        body.insert("unavailable_nodes".into(), unavailable_json(unavailable));
    }
    Reply::value(503, &Value::Object(body))
}

/// The 503 reply when an alias resolves on live active node(s) for a CPU
/// placement, but no candidate has enough free RAM.
pub fn alias_insufficient_ram_reply(
    profile_name: &str,
    alias: &Value,
    miss: &AliasPlacementMiss,
    only: Option<&Value>,
    auto_spawn: bool,
) -> Reply {
    let AliasPlacementMiss::InsufficientRam {
        context,
        est_mb,
        required_mb,
        weights_only,
        candidates,
        unavailable,
    } = miss
    else {
        return error_reply(
            503,
            format!("no node has enough free RAM for {profile_name}"),
        );
    };
    let on = only.map_or(String::new(), |n| format!(" on node {}", concat(n)));
    let need = format_vram_need(*est_mb, *required_mb, *weights_only);
    let avail = candidates
        .iter()
        .map(format_node_ram)
        .collect::<Vec<_>>()
        .join(", ");
    let skipped = if unavailable.is_empty() {
        String::new()
    } else {
        format!(
            "; skipped unavailable node(s): {}",
            format_unavailable_nodes(unavailable)
        )
    };
    let msg = if auto_spawn {
        format!(
            "auto-spawn declined: no node{on} has enough free RAM for {profile_name} (alias '{}') \
             at context {context}: {need}; available on node(s) with model: {avail}{skipped}",
            concat(alias),
        )
    } else {
        format!(
            "no node{on} has enough free RAM for {profile_name} + this model at context {context}: \
             {need}; available on node(s) with model: {avail}{skipped}",
        )
    };
    let mut body = Map::new();
    body.insert("error".into(), Value::String(msg));
    body.insert("alias".into(), alias.clone());
    body.insert("context".into(), json!(context));
    body.insert("est_mb".into(), json!(est_mb.trunc() as i64));
    body.insert("required_mb".into(), json!(required_mb.ceil() as i64));
    body.insert("candidates".into(), ram_candidates_json(candidates));
    if !unavailable.is_empty() {
        body.insert("unavailable_nodes".into(), unavailable_json(unavailable));
    }
    Reply::value(503, &Value::Object(body))
}

/// `pick_placement(model_path, profile)`: `Err((status, message))` for the
/// release's structured error, `Ok(None)` when nothing fits. C83 (#26):
/// `only` keeps the search to that node.
pub fn pick_placement(
    app: &App,
    model_path: &Value,
    profile: &Value,
    only: Option<&Value>,
) -> HResult<Result<Option<Pick>, (u16, String)>> {
    let path_text = concat(model_path);
    if !model_path.is_string() || !Path::new(&path_text).exists() {
        return Ok(Err((
            422,
            format!(
                "CP cannot read model file at '{path_text}'. This usually means the path exists \
                 on the agent's box but not on CP's box. Until agent-side model introspection \
                 lands, either (a) make the model accessible at the same path on CP's box \
                 (NFS / bind mount / scp), or (b) pin placement explicitly with node_id + gpus \
                 + port and skip auto-placement."
            ),
        )));
    }
    let (context, kv) = gguf::profile_context_and_kv(profile)?;
    let needed = gguf::estimate_model_path(Path::new(&path_text), context, &kv)?.total_mb;
    let cpu_only = is_zero(gpu_layers(profile)?.as_ref());
    let db = app.db();
    let nodes = rows(
        &db,
        "select node_id, role, agent_url, hardware_json from nodes where agent_url is not null \
         and state = 'active' and last_seen_at > datetime('now', ?) \
         order by registered_at desc",
        vec![stale_window(app)],
    )?;
    let mut best_cpu: Option<((bool, i64), Pick)> = None;
    for row in nodes {
        let node_id = field(&row, "node_id")?.clone();
        if !on_node(only, &node_id) {
            continue;
        }
        let res_state = crate::reservations::node_reservation_state(&db, &concat(&node_id))?;
        if res_state.is_whole_node() {
            continue;
        }
        let agent_url = concat(field(&row, "agent_url")?);
        if cpu_only {
            let role = row.get("role").map(concat).unwrap_or_default();
            let summary = node_ram_summary(concat(&node_id), role, field(&row, "hardware_json")?)?;
            if !fits_ram(&summary, Some(needed)) {
                continue;
            }
            let rank = cpu_candidate_rank(&summary);
            let pick = Pick {
                node_id,
                agent_url,
                gpu_indices: json!([]),
                tensor_split: Value::Null,
                est_mb: f64_value(needed),
                model_path: Value::Null,
                decl: Value::Null,
            };
            if best_cpu
                .as_ref()
                .is_none_or(|(best_rank, _)| rank > *best_rank)
            {
                best_cpu = Some((rank, pick));
            }
            continue;
        }
        let hw = parse_json(field(&row, "hardware_json")?)?;
        let raw_gpus = opt(&hw, "gpus")?.cloned().unwrap_or_else(|| json!([]));
        let gpus = crate::reservations::filter_unreserved_gpus(&raw_gpus, &res_state);
        if let Some(subset) = pick_gpu_subset(&gpus, needed)? {
            return Ok(Ok(Some(subset_pick(
                node_id,
                agent_url,
                subset,
                needed,
                Value::Null,
            ))));
        }
    }
    Ok(Ok(best_cpu.map(|(_, pick)| pick)))
}

// ── shared-LoRA joins ─────────────────────────────────────────────────

/// `gpu_free_mb(node_id, indices)`.
fn gpu_free_mb(db: &Connection, node_id: &Value, indices: &[Value]) -> HResult<f64> {
    let found = rows(
        db,
        "select hardware_json from nodes where node_id = ?",
        vec![bind(node_id)?],
    )?;
    let Some(row) = found.first() else {
        return Ok(0.0);
    };
    let Ok(hw) = parse_json(field(row, "hardware_json")?) else {
        return Ok(0.0);
    };
    let mut total = 0.0;
    if let Some(gpus) = opt(&hw, "gpus")? {
        for g in as_list(gpus)? {
            for i in indices {
                if same(field(g, "index")?, i) {
                    total += number(field(g, "free_mb")?)?;
                }
            }
        }
    }
    Ok(total)
}

fn opt_num(value: &Value, key: &str) -> HResult<f64> {
    match opt(value, key)? {
        Some(v) => number(v),
        None => Ok(0.0),
    }
}

/// `shared_join_cost_mb(profile, sh, cand)`.
fn shared_join_cost_mb(profile: &Value, sh: &Value, cand: Option<&Value>) -> HResult<f64> {
    let mine = lora_share::profile_adapters(profile).unwrap_or_default();
    let loaded = opt(sh, "adapters")?.cloned().unwrap_or_else(|| json!([]));
    let mut new_adapters = 0u32;
    for path in &mine {
        let present = match &loaded {
            Value::Array(items) => items.iter().any(|v| v.as_str() == Some(path)),
            Value::String(text) => text.contains(path.as_str()),
            _ => return Err(Internal("adapters is not a list".into())),
        };
        if !present {
            new_adapters += 1;
        }
    }
    let m_slots = lora_share::member_slots(profile)? as f64;
    let m_cps = lora_share::member_ctx_per_slot(profile)? as f64;
    let want_slots = opt_num(sh, "slots_in_use")? + m_slots;
    let mut want_cps = opt_num(sh, "ctx_per_slot_in_use")?;
    if m_cps > want_cps {
        want_cps = m_cps;
    }
    if new_adapters == 0
        && want_slots <= opt_num(sh, "slots")?
        && want_cps <= opt_num(sh, "ctx_per_slot")?
    {
        return Ok(0.0);
    }
    let per_adapter = match opt(profile, "lora_mb")? {
        Some(v) => gguf::to_f64(v)?,
        None => SHARED_LORA_DEFAULT_MB,
    };
    let mut kv_delta = 0.0;
    if let Some(cand) = cand {
        let attempt = || -> HResult<f64> {
            let kv = gguf::kv_or_f16(profile)?;
            let new_ctx = (want_cps * want_slots).trunc() as i64;
            let cur_ctx = opt_num(sh, "context")?.trunc() as i64;
            Ok(
                gguf::estimate_from_ingredients(cand, new_ctx, &kv)?.kv_total_mb
                    - gguf::estimate_from_ingredients(cand, cur_ctx, &kv)?.kv_total_mb,
            )
        };
        kv_delta = attempt().unwrap_or(0.0);
    }
    if kv_delta < 0.0 {
        kv_delta = 0.0;
    }
    Ok(kv_delta + per_adapter * f64::from(new_adapters))
}

const CATALOG_COLUMNS: &str = "select node_id, path, size_mb, architecture, n_layers, n_heads, \
     n_kv_heads, embedding_length, claimed_context from node_models";

/// `find_shared_join(profile_name, profile, explicit_model)`.
pub(crate) async fn find_shared_join(
    app: &Arc<App>,
    profile_name: &Value,
    profile: &Value,
    explicit_model: Option<&Value>,
    only: Option<&Value>,
) -> HResult<Option<Pick>> {
    if !lora_share::is_sharing_profile(profile)? {
        return Ok(None);
    }
    let group = Value::String(concat(field(profile, "share_group")?));
    let pin = opt(profile, "pin")?;
    let agents = list_all_agents(&app.db(), app.config.stale_node_seconds)?;
    for (node_id, agent_url) in agents {
        if !on_node(only, &node_id) {
            continue;
        }
        if let Some(pin) = pin
            && !same(&node_id, field(pin, "node_id")?)
        {
            continue;
        }
        let Ok(response) = rpc::get_fast(app, &format!("{agent_url}/services")).await else {
            continue;
        };
        if !rpc::is_2xx(&response) {
            continue;
        }
        let Ok((_, entries)) = parse_body(&response.body) else {
            continue;
        };
        let Value::Array(entries) = entries else {
            continue;
        };
        for s in &entries {
            let sh = opt(s, "shared")?.cloned().unwrap_or(Value::Null);
            if opt(&sh, "role")?.and_then(Value::as_str) != Some("server")
                || opt(&sh, "group")? != Some(&group)
                || opt(s, "alive")? != Some(&Value::Bool(true))
            {
                continue;
            }
            let db = app.db();
            let mut model = explicit_model.cloned();
            let mut cand = None;
            if model.is_none()
                && let Some(alias) = opt(profile, "model_alias")?
            {
                let found = rows(
                    &db,
                    &format!("{CATALOG_COLUMNS} where alias = ? and node_id = ?"),
                    vec![bind(alias)?, bind(&node_id)?],
                )?;
                if let Some(row) = found.into_iter().next() {
                    model = Some(field(&row, "path")?.clone());
                    cand = Some(row);
                }
            }
            if model.is_none() {
                model = opt(profile, "default_model")?.cloned();
            }
            let Some(model) = model else { continue };
            if !same(&model, field(s, "model_path")?) {
                continue;
            }
            if cand.is_none() {
                let found = rows(
                    &db,
                    &format!("{CATALOG_COLUMNS} where path = ? and node_id = ?"),
                    vec![bind(&model)?, bind(&node_id)?],
                )?;
                cand = found.into_iter().next();
            }
            let gpus = opt(s, "gpus")?.cloned().unwrap_or_else(|| json!([]));
            let target_gpus = crate::reservations::extract_gpu_indices(Some(&gpus));
            if crate::reservations::blocking_reservation(&db, &concat(&node_id), &target_gpus)?
                .is_some()
            {
                continue;
            }
            if let Some(pin) = pin
                && HValue::from_serde(&gpus).stringify()
                    != HValue::from_serde(field(pin, "gpus")?).stringify()
            {
                continue;
            }
            let need = shared_join_cost_mb(profile, &sh, cand.as_ref())?;
            let gpu_list = as_list(&gpus)?;
            let key = concat(field(&sh, "key")?);
            if !gpu_list.is_empty() && need > 0.0 {
                let free = gpu_free_mb(&db, &node_id, gpu_list)?;
                if free < need * (1.0 + MULTI_GPU_OVERHEAD_FRACTION) {
                    println!(
                        "[share] {}: shared server {key} on {} lacks headroom (join needs ~{} MB, \
                         {free} MB free) — placing normally",
                        concat(profile_name),
                        concat(&node_id),
                        need.trunc()
                    );
                    continue;
                }
            }
            println!(
                "[share] {} → joins {key} on {} (adds ~{} MB)",
                concat(profile_name),
                concat(&node_id),
                need.trunc()
            );
            let _joined = field(s, "id")?;
            return Ok(Some(Pick {
                node_id,
                agent_url,
                gpu_indices: gpus,
                tensor_split: Value::Null,
                est_mb: f64_value(need),
                model_path: model,
                decl: Value::Null,
            }));
        }
    }
    Ok(None)
}

// ── local services ────────────────────────────────────────────────────

/// `local_decl_on_node(node_id, name)`.
pub fn local_decl_on_node(
    db: &Connection,
    node_id: &Value,
    name: Option<&Value>,
) -> HResult<Option<Value>> {
    let found = rows(
        db,
        "select local_services_json from nodes where node_id = ?",
        vec![bind(node_id)?],
    )?;
    let Some(json) = found
        .first()
        .and_then(|r| r.get("local_services_json"))
        .filter(|v| !v.is_null())
    else {
        return Ok(None);
    };
    let Ok(Value::Array(list)) = parse_json(json) else {
        return Ok(None);
    };
    for entry in list {
        if opt(&entry, "name")? == name {
            return Ok(Some(entry));
        }
    }
    Ok(None)
}

/// `pick_placement_local(profile)`; C83 (#26): `only` keeps the search
/// to that node.
pub(crate) fn pick_placement_local(
    app: &App,
    profile: &Value,
    only: Option<&Value>,
) -> HResult<Result<Pick, (u16, String)>> {
    pick_placement_local_with(app, profile, only, None)
}

pub(crate) fn pick_placement_local_with(
    app: &App,
    profile: &Value,
    only: Option<&Value>,
    ignore_reservation_id: Option<&str>,
) -> HResult<Result<Pick, (u16, String)>> {
    let name = opt(profile, "local_service")?;
    let label = concat_or_null(name);
    let db = app.db();
    let nodes = rows(
        &db,
        "select node_id, agent_url, hardware_json from nodes where agent_url is not null \
         and state = 'active' and last_seen_at > datetime('now', ?) \
         order by registered_at desc",
        vec![stale_window(app)],
    )?;
    let mut declared = false;
    let mut need = json!(0);
    let mut reserved_skip: Option<(String, crate::reservations::Reservation)> = None;
    for row in nodes {
        let node_id = field(&row, "node_id")?.clone();
        if !on_node(only, &node_id) {
            continue;
        }
        let Some(decl) = local_decl_on_node(&db, &node_id, name)? else {
            continue;
        };
        declared = true;
        let node_id_s = concat(&node_id);
        let res_state = crate::reservations::node_reservation_state(&db, &node_id_s)?;
        if let Some(res) = res_state.whole_node.clone()
            && ignore_reservation_id != Some(res.id.as_str())
        {
            if reserved_skip.is_none() {
                reserved_skip = Some((node_id_s, res));
            }
            continue;
        }
        need = opt(&decl, "vram_mb")?.cloned().unwrap_or_else(|| json!(0));
        let need_mb = number(&need)?;
        let agent_url = concat(field(&row, "agent_url")?);
        let model_path = Value::String(format!("local:{label}"));
        if is_zero(gpu_layers(profile)?.as_ref()) || need_mb <= 0.0 {
            return Ok(Ok(Pick {
                node_id,
                agent_url,
                gpu_indices: json!([]),
                tensor_split: Value::Null,
                est_mb: json!(0),
                model_path,
                decl,
            }));
        }
        let hw = parse_json(field(&row, "hardware_json")?)?;
        let mut best: Option<(&Value, f64)> = None;
        if let Some(gpus) = opt(&hw, "gpus")? {
            for g in as_list(gpus)? {
                let idx = field(g, "index")?.as_i64().or_else(|| {
                    field(g, "index")
                        .ok()
                        .and_then(|v| v.as_str())
                        .and_then(|s| s.parse().ok())
                });
                if let Some(i) = idx
                    && let Some(res) = res_state.reserved_gpus.get(&i)
                    && ignore_reservation_id != Some(res.id.as_str())
                {
                    if reserved_skip.is_none() {
                        reserved_skip = Some((node_id_s.clone(), res.clone()));
                    }
                    continue;
                }
                let free = number(field(g, "free_mb")?)?;
                if free >= need_mb && best.is_none_or(|(_, b)| free > b) {
                    best = Some((g, free));
                }
            }
        }
        if let Some((g, _)) = best {
            return Ok(Ok(Pick {
                node_id,
                agent_url,
                gpu_indices: json!([field(g, "index")?]),
                tensor_split: Value::Null,
                est_mb: need.clone(),
                model_path,
                decl,
            }));
        }
    }
    if !declared {
        return Ok(Err((
            503,
            format!(
                "no live node declares local service '{label}' (add {label}.json to an \
                 agent's WITCHGRID_LOCAL_SERVICES dir)"
            ),
        )));
    }
    if let Some((node, res)) = reserved_skip {
        return Ok(Err((
            503,
            crate::reservations::format_block_reason(&node, &res),
        )));
    }
    Ok(Err((
        503,
        format!(
            "no single GPU has {} MB free for local service '{label}'",
            concat(&need)
        ),
    )))
}

// ── ports ─────────────────────────────────────────────────────────────

/// `extract_port(agent_url)`: 0 without a port; a non-numeric port throws.
pub fn extract_port(agent_url: &str) -> HResult<i64> {
    let mut rest = agent_url;
    if let Some(i) = rest.find("://") {
        rest = &rest[i + 3..];
    }
    if let Some(i) = rest.find('/') {
        rest = &rest[..i];
    }
    let Some(colon) = rest.find(':') else {
        return Ok(0);
    };
    hval::to_i64(&Value::String(rest[colon + 1..].to_owned()))
}

/// `port_free_on_agent`: only a 2xx `{available: false}`-ish answer means
/// taken; anything else (old agent, error, bad body) is optimistic.
async fn port_free_on_agent(app: &Arc<App>, agent_url: &str, port: &Value) -> bool {
    let body = HValue::Obj(vec![("port".into(), HValue::from_serde(port))]);
    match rpc::post_json(app, &format!("{agent_url}/port_check"), &body).await {
        Ok(response) if rpc::is_2xx(&response) => match parse_body(&response.body) {
            Ok((_, parsed)) => match opt(&parsed, "available") {
                Ok(available) => available == Some(&Value::Bool(true)),
                Err(_) => true,
            },
            Err(_) => true,
        },
        _ => true,
    }
}

/// Hemlock `port + 1`.
fn next_port(port: &Value) -> HResult<Value> {
    match port {
        Value::Number(n) => match n.as_i64() {
            Some(i) => Ok(json!(i + 1)),
            None => Ok(f64_value(n.as_f64().unwrap_or(f64::NAN) + 1.0)),
        },
        Value::String(text) => Ok(Value::String(format!("{text}1"))),
        _ => Err(Internal("cannot add 1 to a non-number port".into())),
    }
}

/// `pick_port(agent_url, default_port)`.
pub(crate) async fn pick_port(
    app: &Arc<App>,
    agent_url: &str,
    default_port: &Value,
) -> HResult<Value> {
    // `default_port: i32` is a typed parameter: the conversion runs (and a
    // string, null, array or object throws) before the body, so before
    // the agent is asked anything (rust-cp difference 12, matched).
    let default_port = json!(
        crate::bench::to_i32_param(&crate::hjson::HValue::from_serde(default_port))
            .map_err(Internal)?
    );
    let mut used = HashSet::new();
    let agent_port = extract_port(agent_url)?;
    if agent_port > 0 {
        used.insert(agent_port.to_string());
    }
    if let Ok(response) = rpc::get(app, &format!("{agent_url}/services")).await
        && rpc::is_2xx(&response)
        && let Ok((_, Value::Array(services))) = parse_body(&response.body)
    {
        for s in &services {
            match field(s, "port") {
                Ok(port) => {
                    used.insert(concat(port));
                }
                Err(_) => break,
            }
        }
    }
    let mut port = default_port.clone();
    for _ in 0..PORT_PROBE_MAX_ATTEMPTS {
        if !used.contains(&concat(&port)) && port_free_on_agent(app, agent_url, &port).await {
            return Ok(port);
        }
        port = next_port(&port)?;
    }
    Ok(default_port)
}

// ── device ────────────────────────────────────────────────────────────

fn is_valid_device(d: &Value) -> bool {
    matches!(d.as_str(), Some("cpu" | "gpu" | "auto"))
}

fn blank(d: Option<&Value>) -> bool {
    d.is_none_or(|d| d.as_str() == Some(""))
}

/// `resolve_device(req_device, profile)`.
pub(crate) fn resolve_device(req_device: Option<&Value>, profile: &Value) -> HResult<Value> {
    let mut d = req_device.cloned();
    if blank(d.as_ref()) {
        d = opt(profile, "default_device")?.cloned();
    }
    if blank(d.as_ref()) {
        d = Some(Value::String("auto".into()));
    }
    Ok(d.unwrap_or(Value::Null))
}

/// `apply_device(profile, device)` on the ordered profile.
pub(crate) fn apply_device(profile: &mut HValue, device: &Value) -> HResult<()> {
    if device.as_str() == Some("auto") || device.is_null() {
        return Ok(());
    }
    let view = profile.to_serde();
    let current = opt(&view, "intent")?;
    let layers = match current {
        Some(intent) => opt(intent, "gpu_layers")?.cloned(),
        None => None,
    }
    .unwrap_or_else(|| json!(0));
    let mut intent = profile
        .field("intent")
        .cloned()
        .unwrap_or(HValue::Obj(Vec::new()));
    let value = if device.as_str() == Some("cpu") {
        HValue::Int(0)
    } else if number(&layers)? > 0.0 {
        HValue::from_serde(&layers)
    } else {
        HValue::Int(99)
    };
    intent.set("gpu_layers", value).map_err(Internal)?;
    profile.set("intent", intent).map_err(Internal)?;
    Ok(())
}

/// C82 (#25): the spawn reply's `device`, from the `gpus` the CP sent the
/// agent: a non-empty list (or, as Hemlock's `.length` reads it, a
/// non-empty string) is `"gpu"`, anything else `"cpu"`. v0.9.7 reads
/// `intent.gpu_layers` alone (`device_label`), so the reply could say
/// `"cpu"` with GPUs sent or `"gpu"` with none.
fn device_for_gpus(gpus: Option<&Value>) -> &'static str {
    match gpus {
        Some(Value::Array(items)) if !items.is_empty() => "gpu",
        Some(Value::String(text)) if !text.is_empty() => "gpu",
        _ => "cpu",
    }
}

/// C82 (#25): with no device in the request, a stored `default_device`
/// that is not `auto`, `cpu` or `gpu` (nor unset: absent, `""`, `null`)
/// is refused with the reason, naming the bad value. v0.9.7 acts on it as
/// `"gpu"` (`apply_device` forces `gpu_layers: 99`).
pub(crate) fn stored_device_error(
    req_device: Option<&Value>,
    profile: &Value,
    profile_name: &str,
) -> HResult<Option<String>> {
    if !blank(req_device) {
        return Ok(None);
    }
    let Some(stored) = opt(profile, "default_device")? else {
        return Ok(None);
    };
    if stored.is_null() || blank(Some(stored)) || is_valid_device(stored) {
        return Ok(None);
    }
    Ok(Some(format!(
        "profile {profile_name} has an invalid default_device '{}' (expected auto|cpu|gpu); \
         fix it with PUT /api/profiles/{profile_name} or pass device in the request",
        concat(stored)
    )))
}

fn invalid_device(device: &Value) -> Reply {
    Reply::value(
        400,
        &json!({"error": format!("invalid device '{}' (expected auto|cpu|gpu)", concat(device))}),
    )
}

fn error_reply(status: u16, message: String) -> Reply {
    Reply::value(status, &json!({"error": message}))
}

/// GPU free-VRAM summaries across all live active nodes (filtered by `only`).
fn live_nodes_vram(app: &App, only: Option<&Value>) -> HResult<Vec<NodeVramSummary>> {
    let nodes = rows(
        &app.db(),
        "select node_id, hardware_json from nodes where agent_url is not null \
         and state = 'active' and last_seen_at > datetime('now', ?) \
         order by registered_at asc, node_id asc",
        vec![stale_window(app)],
    )?;
    let mut out = Vec::new();
    for row in nodes {
        let node_id = field(&row, "node_id")?;
        if !on_node(only, node_id) {
            continue;
        }
        out.push(node_gpu_summary(
            concat(node_id),
            field(&row, "hardware_json")?,
        )?);
    }
    Ok(out)
}

/// System RAM summaries across all live active nodes (filtered by `only`).
fn live_nodes_ram(app: &App, only: Option<&Value>) -> HResult<Vec<NodeRamSummary>> {
    let nodes = rows(
        &app.db(),
        "select node_id, role, hardware_json from nodes where agent_url is not null \
         and state = 'active' and last_seen_at > datetime('now', ?) \
         order by registered_at asc, node_id asc",
        vec![stale_window(app)],
    )?;
    let mut out = Vec::new();
    for row in nodes {
        let node_id = field(&row, "node_id")?;
        if !on_node(only, node_id) {
            continue;
        }
        let role = row.get("role").map(concat).unwrap_or_default();
        out.push(node_ram_summary(
            concat(node_id),
            role,
            field(&row, "hardware_json")?,
        )?);
    }
    Ok(out)
}

/// The 503 for a spawn/auto-spawn whose model path resolved (via
/// `default_model` or explicit `model`) but that no live node's GPUs (or RAM
/// for CPU placement) can hold, or when no live active node exists.
pub fn path_no_capacity_reply(
    app: &App,
    profile_name: &str,
    model_path: Option<&Value>,
    profile: &Value,
    only: Option<&Value>,
    auto_spawn: bool,
) -> HResult<Reply> {
    let on = only.map_or(String::new(), |n| format!(" on node {}", concat(n)));
    let cpu_only = is_zero(gpu_layers(profile)?.as_ref());
    let (context, kv) = gguf::profile_context_and_kv(profile)?;
    let est_mb = match model_path.and_then(Value::as_str) {
        Some(p) if Path::new(p).exists() => gguf::estimate_model_path(Path::new(p), context, &kv)
            .ok()
            .map(|e| e.total_mb),
        _ => None,
    };
    if cpu_only {
        let candidates = live_nodes_ram(app, only)?;
        if candidates.is_empty() {
            let prefix = if auto_spawn {
                "auto-spawn declined: "
            } else {
                ""
            };
            return Ok(error_reply(
                503,
                format!("{prefix}no live active node{on} is available for {profile_name}"),
            ));
        }
        let avail = candidates
            .iter()
            .map(format_node_ram)
            .collect::<Vec<_>>()
            .join(", ");
        let base = if auto_spawn {
            format!(
                "auto-spawn declined: no node{on} has enough free RAM for {profile_name} at \
                 context {context}"
            )
        } else {
            format!(
                "no node{on} has enough free RAM for {profile_name} + this model at context \
                 {context}"
            )
        };
        let mut body = Map::new();
        let msg = if let Some(est) = est_mb {
            let req = required_vram_mb(est);
            body.insert("est_mb".into(), json!(est.trunc() as i64));
            body.insert("required_mb".into(), json!(req.ceil() as i64));
            format!(
                "{base}: {}; available: {avail}",
                format_vram_need(est, req, false),
            )
        } else {
            format!("{base}; available: {avail}")
        };
        body.insert("error".into(), Value::String(msg));
        body.insert("context".into(), json!(context));
        body.insert("candidates".into(), ram_candidates_json(&candidates));
        return Ok(Reply::value(503, &Value::Object(body)));
    }
    let candidates = live_nodes_vram(app, only)?;
    if candidates.is_empty() {
        let prefix = if auto_spawn {
            "auto-spawn declined: "
        } else {
            ""
        };
        return Ok(error_reply(
            503,
            format!("{prefix}no live active node{on} is available for {profile_name}"),
        ));
    }
    let avail = candidates
        .iter()
        .map(format_node_vram)
        .collect::<Vec<_>>()
        .join(", ");
    let base = if auto_spawn {
        format!(
            "auto-spawn declined: no GPU{on} has enough free VRAM for {profile_name} at context \
             {context}"
        )
    } else {
        format!(
            "no GPU{on} has enough free VRAM for {profile_name} + this model at context {context}"
        )
    };
    let mut body = Map::new();
    let msg = if let Some(est) = est_mb {
        let req = required_vram_mb(est);
        body.insert("est_mb".into(), json!(est.trunc() as i64));
        body.insert("required_mb".into(), json!(req.ceil() as i64));
        format!(
            "{base}: {}; available: {avail}",
            format_vram_need(est, req, false),
        )
    } else {
        format!("{base}; available: {avail}")
    };
    body.insert("error".into(), Value::String(msg));
    body.insert("context".into(), json!(context));
    body.insert("candidates".into(), candidates_json(&candidates));
    Ok(Reply::value(503, &Value::Object(body)))
}

/// C83 (#26): why a requested `node_id` cannot be placed on, as `(status, message)`.
/// Unknown or URL-less is v0.9.7's `404 no agent for node_id`; a node that is
/// stale or not `active` (draining, disabled) is a 503 naming why.
fn requested_node_reason(app: &App, node: &Value) -> HResult<Option<(u16, String)>> {
    requested_node_reason_with(app, node, None)
}

fn requested_node_reason_with(
    app: &App,
    node: &Value,
    ignore_reservation_id: Option<&str>,
) -> HResult<Option<(u16, String)>> {
    let found = rows(
        &app.db(),
        "select agent_url, state, last_seen_at > datetime('now', ?) as fresh \
         from nodes where node_id = ?",
        vec![stale_window(app), bind(node)?],
    )?;
    let Some(row) = found
        .first()
        .filter(|r| r.get("agent_url").is_some_and(|u| !u.is_null()))
    else {
        return Ok(Some((
            404,
            format!("no agent for node_id: {}", concat(node)),
        )));
    };
    let state = row.get("state").map(concat).unwrap_or_default();
    if state != "active" {
        return Ok(Some((
            503,
            format!(
                "node {} is {state}, not active: placement skips it (set it active, or omit \
                 node_id to place elsewhere)",
                concat(node)
            ),
        )));
    }
    if !row.get("fresh").is_some_and(|f| same(f, &json!(1))) {
        return Ok(Some((
            503,
            format!(
                "node {} is stale (no heartbeat within {} s): placement skips it (omit node_id \
                 to place elsewhere)",
                concat(node),
                app.config.stale_node_seconds
            ),
        )));
    }
    let node_s = concat(node);
    let res_state = crate::reservations::node_reservation_state(&app.db(), &node_s)?;
    if let Some(res) = res_state.whole_node.as_ref()
        && ignore_reservation_id != Some(res.id.as_str())
    {
        return Ok(Some((
            503,
            crate::reservations::format_block_reason(&node_s, res),
        )));
    }
    Ok(None)
}

fn requested_node_error(
    app: &App,
    node: &Value,
    ignore_reservation_id: Option<&str>,
) -> HResult<Option<Reply>> {
    Ok(
        requested_node_reason_with(app, node, ignore_reservation_id)?
            .map(|(status, msg)| error_reply(status, msg)),
    )
}

/// C83 (#26): the port for an explicit spawn on `node`: `pick_port` from
/// `default`, as placement picks one.
async fn explicit_port(app: &Arc<App>, node: &Value, default: &Value) -> HResult<Value> {
    let agent_url = lookup_agent(&app.db(), &bind(node)?)?;
    match agent_url {
        Some(agent_url) => pick_port(app, &agent_url, default).await,
        None => Ok(default.clone()),
    }
}

// ── POST /services ────────────────────────────────────────────────────

pub async fn spawn(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    spawn_reporting_port(app, req, &mut None).await
}

/// [`spawn`], also setting `sent_port` to the port the CP asked the agent
/// for (`None` when it asked for none, or never asked).
pub(crate) async fn spawn_reporting_port(
    app: &Arc<App>,
    req: &Req,
    sent_port: &mut Option<Value>,
) -> HResult<Reply> {
    let (_, payload) = parse_body(&req.body)?;
    let profile_name = opt(&payload, "profile")?.cloned();
    let mut model = opt(&payload, "model")?.cloned();
    let Some(profile_name) = profile_name else {
        return Ok(Reply::json(400, r#"{"error":"profile required"}"#));
    };
    // C83 (#26): an explicit `null` node_id/gpus is "not given".
    let mut node_id = opt(&payload, "node_id")?.cloned().filter(|v| !v.is_null());
    let mut gpus = opt(&payload, "gpus")?.cloned().filter(|v| !v.is_null());
    let mut port = opt(&payload, "port")?.cloned();
    let mut tensor_split = opt(&payload, "tensor_split")?.cloned();
    let reservation_id = match opt(&payload, "reservation_id")? {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        Some(Value::String(_)) => None,
        Some(_) => return Ok(error_reply(400, "reservation_id must be a string".into())),
    };

    let stored = fetch_profile_by_name(&app.db(), &profile_name)?;
    let Some(mut profile_h) = stored else {
        let name = concat(&profile_name);
        return Ok(error_reply(
            400,
            format!("unknown profile: {name} (PUT /api/profiles/{name} to create)"),
        ));
    };
    let req_device = opt(&payload, "device")?;
    if let Some(d) = req_device
        && d.as_str() != Some("")
        && !is_valid_device(d)
    {
        return Ok(invalid_device(d));
    }
    if let Some(reason) =
        stored_device_error(req_device, &profile_h.to_serde(), &concat(&profile_name))?
    {
        return Ok(error_reply(400, reason));
    }
    let mut device = resolve_device(req_device, &profile_h.to_serde())?;
    apply_device(&mut profile_h, &device)?;
    let mut profile = profile_h.to_serde();

    // C83 (#26): `gpus` names GPUs of a node, so it needs `node_id`;
    // v0.9.7 ignores a lone `gpus` and places as if neither were given.
    if gpus.is_some() && node_id.is_none() {
        return Ok(error_reply(
            400,
            "gpus requires node_id: pass node_id with gpus to place explicitly, node_id alone \
             to place on that node, or neither"
                .into(),
        ));
    }
    if let Some(rid) = &reservation_id {
        let Some(held) = crate::reservations::get_active(&app.db(), rid)? else {
            return Ok(error_reply(
                409,
                format!("reservation '{rid}' not found or expired"),
            ));
        };
        if let Some(node) = &node_id
            && concat(node) != held.node_id
        {
            return Ok(error_reply(
                409,
                format!(
                    "reservation '{rid}' belongs to node '{}', not '{}'",
                    held.node_id,
                    concat(node)
                ),
            ));
        }
    }
    // C83 (#26): a requested node must be placeable: known with an agent
    // (else the 404 v0.9.7 answers at send time), heartbeating and active.
    if let Some(node) = &node_id
        && let Some(reply) = requested_node_error(app, node, reservation_id.as_deref())?
    {
        return Ok(reply);
    }
    // C83 (#26): `node_id` alone places on that node only.
    let only = if gpus.is_none() {
        node_id.clone()
    } else {
        None
    };
    let explicit = node_id.is_some() && gpus.is_some();
    // Auto-adapt `device: "auto"` to CPU when targeting a CPU-only node so
    // an operator can deploy a GPU-default profile onto a CPU box without
    // overriding `device` manually. Explicit `device: "gpu"` still fails with
    // a clear VRAM error.
    if let Some(target) = &only
        && opt(&profile, "binary")?.and_then(Value::as_str) != Some("local")
        && device.as_str() == Some("auto")
        && node_is_cpu_only(&app.db(), target)?
    {
        device = Value::String("cpu".into());
        apply_device(&mut profile_h, &device)?;
        profile = profile_h.to_serde();
    }

    let mut pinned_by_profile = false;
    let mut joined = false;
    if node_id.is_none()
        && gpus.is_none()
        && let Some(pin) = opt(&profile, "pin")?
        && opt(&payload, "ignore_pin")? != Some(&Value::Bool(true))
    {
        node_id = Some(field(pin, "node_id")?.clone());
        gpus = Some(field(pin, "gpus")?.clone());
        if port.is_none() {
            port = opt(pin, "port")?.cloned();
        }
        pinned_by_profile = true;
        let target = concat_or_null(node_id.as_ref());
        let live = node_is_live(&app.db(), app.config.stale_node_seconds, &target)?;
        if !live {
            return Ok(error_reply(
                503,
                format!(
                    "profile {} is pinned to node {target} which is not live (stale, disabled or \
                     unknown); pass ignore_pin: true to place it elsewhere",
                    concat(&profile_name)
                ),
            ));
        }
        // C83 (#27): a pinned sharing profile first joins a shared server on
        // its pinned node and GPUs (find_shared_join keeps to the pin), and
        // spawns its own only if none is joinable; v0.9.7 never looks.
        if lora_share::is_sharing_profile(&profile)?
            && let Some(pick) =
                find_shared_join(app, &profile_name, &profile, model.as_ref(), None).await?
        {
            joined = true;
            node_id = Some(pick.node_id.clone());
            gpus = Some(pick.gpu_indices.clone());
            tensor_split = None;
            model = Some(pick.model_path.clone());
            if port.is_none() {
                let default = field(&profile, "default_port")?.clone();
                port = Some(pick_port(app, &pick.agent_url, &default).await?);
            }
        }
    }

    let binary = opt(&profile, "binary")?.and_then(Value::as_str);
    if binary == Some("local") {
        let name = opt(&profile, "local_service")?.cloned();
        if node_id.is_none() || gpus.is_none() {
            let lp = match pick_placement_local_with(
                app,
                &profile,
                only.as_ref(),
                reservation_id.as_deref(),
            )? {
                Ok(lp) => lp,
                Err((status, message)) => return Ok(error_reply(status, message)),
            };
            node_id = Some(lp.node_id.clone());
            gpus = Some(lp.gpu_indices.clone());
            if port.is_none() {
                let default = match opt(&profile, "default_port")? {
                    Some(p) => p.clone(),
                    None => field(&lp.decl, "port")?.clone(),
                };
                port = Some(pick_port(app, &lp.agent_url, &default).await?);
            }
        } else {
            let node = node_id.clone().unwrap_or(Value::Null);
            let decl = local_decl_on_node(&app.db(), &node, name.as_ref())?;
            // C83 (#26): an explicit node must declare the service; v0.9.7
            // sends it to an agent that cannot run it.
            if explicit && decl.is_none() {
                return Ok(error_reply(
                    400,
                    format!(
                        "node {} does not declare local service '{}' (add {}.json to its \
                         WITCHGRID_LOCAL_SERVICES dir, or omit node_id/gpus to place it)",
                        concat(&node),
                        concat_or_null(name.as_ref()),
                        concat_or_null(name.as_ref())
                    ),
                ));
            }
            if port.is_none() {
                let default = match opt(&profile, "default_port")? {
                    Some(p) => Some(p.clone()),
                    None => match &decl {
                        Some(decl) => opt(decl, "port")?.cloned(),
                        None => None,
                    },
                };
                // C83 (#26): an explicit spawn picks a free port as
                // placement does; v0.9.7 forwards the default unprobed.
                port = match (explicit, default) {
                    (true, Some(default)) => Some(explicit_port(app, &node, &default).await?),
                    (_, default) => default,
                };
            }
        }
        tensor_split = None;
        model = Some(Value::String(format!(
            "local:{}",
            concat_or_null(name.as_ref())
        )));
    } else if joined {
        // C83 (#27): placed by the shared join above.
    } else if node_id.is_none() || gpus.is_none() {
        let mut pick = None;
        let mut resolved_model = model.clone();
        if lora_share::is_sharing_profile(&profile)? {
            pick = find_shared_join(
                app,
                &profile_name,
                &profile,
                resolved_model.as_ref(),
                only.as_ref(),
            )
            .await?;
            if let Some(p) = &pick {
                resolved_model = Some(p.model_path.clone());
            }
        }
        if pick.is_none()
            && resolved_model.is_none()
            && let Some(alias) = opt(&profile, "model_alias")?
        {
            pick = pick_placement_via_alias(app, alias, &profile, only.as_ref())?;
            if let Some(p) = &pick {
                resolved_model = Some(p.model_path.clone());
            }
            if pick.is_none() && opt(&profile, "default_model")?.is_none() {
                match diagnose_alias_miss(app, alias, &profile, only.as_ref())? {
                    AliasPlacementMiss::NotInCatalog => {}
                    AliasPlacementMiss::Unsized { reason } => {
                        return Ok(error_reply(503, reason));
                    }
                    AliasPlacementMiss::NoLiveNode { unavailable } => {
                        return Ok(alias_unavailable_reply(
                            &concat(&profile_name),
                            alias,
                            &unavailable,
                            only.as_ref(),
                            false,
                        ));
                    }
                    miss @ AliasPlacementMiss::InsufficientVram { .. } => {
                        return Ok(alias_insufficient_vram_reply(
                            &concat(&profile_name),
                            alias,
                            &miss,
                            only.as_ref(),
                            false,
                        ));
                    }
                    miss @ AliasPlacementMiss::InsufficientRam { .. } => {
                        return Ok(alias_insufficient_ram_reply(
                            &concat(&profile_name),
                            alias,
                            &miss,
                            only.as_ref(),
                            false,
                        ));
                    }
                }
            }
        }
        if pick.is_none() {
            if resolved_model.is_none() {
                resolved_model = opt(&profile, "default_model")?.cloned();
            }
            let Some(path) = resolved_model.as_ref() else {
                let message = if let Some(node) = only.as_ref() {
                    format!(
                        "no model resolved for {} on node {} (request had no model, profile's \
                         model_alias isn't in that node's catalog, and no default_model)",
                        concat(&profile_name),
                        concat(node)
                    )
                } else {
                    format!(
                        "no model resolved for {} (request had no model, profile has no \
                         model_alias in catalog, and no default_model)",
                        concat(&profile_name)
                    )
                };
                return Ok(error_reply(400, message));
            };
            match pick_placement(app, path, &profile, only.as_ref())? {
                Err((status, message)) => return Ok(error_reply(status, message)),
                Ok(found) => pick = found,
            }
        }
        let Some(pick) = pick else {
            return path_no_capacity_reply(
                app,
                &concat(&profile_name),
                resolved_model.as_ref(),
                &profile,
                only.as_ref(),
                false,
            );
        };
        node_id = Some(pick.node_id.clone());
        gpus = Some(pick.gpu_indices.clone());
        tensor_split = Some(pick.tensor_split.clone()).filter(|v| !v.is_null());
        model = resolved_model;
        if port.is_none() {
            let default = field(&profile, "default_port")?.clone();
            port = Some(pick_port(app, &pick.agent_url, &default).await?);
        }
    } else {
        let node = node_id.clone().unwrap_or(Value::Null);
        if model.is_none()
            && let Some(alias) = opt(&profile, "model_alias")?
        {
            let found = rows(
                &app.db(),
                "select path from node_models where alias = ? and node_id = ?",
                vec![bind(alias)?, bind(&node)?],
            )?;
            if let Some(row) = found.first() {
                model = Some(field(row, "path")?.clone());
            }
        }
        if model.is_none() {
            model = opt(&profile, "default_model")?.cloned();
        }
        if model.is_none() {
            return Ok(error_reply(
                400,
                format!(
                    "no model resolved for {} on node {} (request had no model, profile's \
                     model_alias isn't in that node's catalog, and no default_model)",
                    concat(&profile_name),
                    concat(&node)
                ),
            ));
        }
        // C83 (#26): an explicit spawn without a port gets one picked as
        // placement does; v0.9.7 forwards `port: null`. (A pin's own port,
        // or its absence, is kept: the pin is the record of where it runs.)
        if explicit
            && port.is_none()
            && let Some(default) = opt(&profile, "default_port")?
        {
            port = Some(explicit_port(app, &node, &default.clone()).await?);
        }
    }

    // C82 (#25): a forced `device: cpu` runs on no GPU, also when the pin
    // or the request names GPUs (v0.9.7 sends those, with `gpu_layers: 0`).
    if device.as_str() == Some("cpu") {
        gpus = Some(json!([]));
        tensor_split = None;
    }
    let node = node_id.clone().unwrap_or(Value::Null);
    let target_gpus = crate::reservations::extract_gpu_indices(gpus.as_ref());
    if let Err((status, msg)) = crate::reservations::check_spawn_allowed(
        &app.db(),
        &concat(&node),
        &target_gpus,
        reservation_id.as_deref(),
    )? {
        return Ok(error_reply(status, msg));
    }
    let Some(agent_url) = lookup_agent(&app.db(), &bind(&node)?)? else {
        return Ok(error_reply(
            404,
            format!("no agent for node_id: {}", concat(&node)),
        ));
    };
    let h = |v: &Option<Value>| v.as_ref().map_or(HValue::Null, HValue::from_serde);
    let agent_payload = HValue::Obj(vec![
        ("profile_name".into(), HValue::from_serde(&profile_name)),
        ("profile".into(), profile_h.clone()),
        ("model".into(), h(&model)),
        ("port".into(), h(&port)),
        ("gpus".into(), h(&gpus)),
        ("tensor_split".into(), h(&tensor_split)),
    ]);
    let url = format!("{agent_url}/services");
    *sent_port = port.clone().filter(|p| !p.is_null());
    let response = match rpc::post_json(app, &url, &agent_payload).await {
        Ok(response) => response,
        Err(error) => return Ok(unreachable(&error)),
    };
    if !rpc::is_2xx(&response) {
        return Ok(crate::proxies::relay(response));
    }
    // C78 (#28): only a JSON object is a spawn reply the CP can tag.
    let mut body = match crate::hjson::parse_str(&response.body) {
        Ok(body @ HValue::Obj(_)) => body,
        other => {
            // The port the agent binds: the one sent, else the profile's.
            let bound = port
                .as_ref()
                .filter(|p| !p.is_null())
                .or(opt(&profile, "default_port")?);
            return Ok(non_object_spawn_reply(
                &node,
                bound,
                &response,
                other.ok().as_ref(),
            ));
        }
    };
    let tagged = (|| -> Result<String, String> {
        body.set("node_id", HValue::from_serde(&node))?;
        let placed_by = if pinned_by_profile { "pin" } else { "cp" };
        body.set("placed_by", HValue::Str(placed_by.into()))?;
        let gpus_out = gpus.clone().unwrap_or_else(|| json!([]));
        body.set("gpus", HValue::from_serde(&gpus_out))?;
        // C82 (#25): `device` agrees with the `gpus` sent, for every binary.
        let device = device_for_gpus(Some(&gpus_out));
        body.set("device", HValue::Str(device.into()))?;
        Ok(body.stringify())
    })();
    Ok(match tagged {
        Ok(body) => Reply::json(response.status, body),
        Err(error) => unreachable(&error),
    })
}

/// C78 (#28): the agent accepted a spawn (2xx) but its reply is not a JSON
/// object (`parsed` is `None` when it is empty or not JSON). v0.9.7 calls
/// that `502 agent unreachable`, or tags an array, number, boolean or
/// `null` by Hemlock's indexing rules and answers 200. It is the agent
/// breaking the protocol: a 502 that says so. The CP records nothing for
/// a spawn (the agent's `GET /services` is the record), so nothing is left
/// to undo; the answer names the node and the port the agent binds (`port`,
/// `null` if unknown) to look at, since the agent may have started it.
fn non_object_spawn_reply(
    node: &Value,
    port: Option<&Value>,
    response: &crate::client::Response,
    parsed: Option<&HValue>,
) -> Reply {
    let what = match parsed {
        None if response.body.trim().is_empty() => "an empty body",
        None => "invalid JSON",
        Some(HValue::Arr(_)) => "a JSON array",
        Some(HValue::Str(_)) => "a JSON string",
        Some(HValue::Int(_) | HValue::Float(_)) => "a JSON number",
        Some(HValue::Bool(_)) => "a JSON boolean",
        Some(HValue::Null) => "JSON null",
        Some(HValue::Obj(_)) => "a JSON object",
    };
    let node_text = concat(node);
    Reply::value(
        502,
        &json!({
            "error": format!(
                "agent on node {node_text} accepted the spawn (HTTP {}) but its reply is not a \
                 JSON object (got {what}); the service may be running: check GET /services",
                response.status
            ),
            "node_id": node,
            "port": port.cloned().unwrap_or(Value::Null),
            "agent_status": response.status,
        }),
    )
}

fn unreachable(error: &str) -> Reply {
    Reply::value(
        502,
        &json!({"error": format!("agent unreachable: {error}")}),
    )
}

// ── POST /api/placement_preview ───────────────────────────────────────

pub fn preview(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let (_, payload) = parse_body(&req.body)?;
    let profile_name = opt(&payload, "profile_name")?.cloned();
    let Some(profile_name) = profile_name.filter(|p| p.as_str() != Some("")) else {
        return Ok(Reply::value(
            400,
            &json!({"error": "profile_name required"}),
        ));
    };
    // C84 (#33): an alias name previews its target profile, resolved as
    // /v1/llama and /resolve do; the 404 still names what was asked for.
    let requested = profile_name;
    let profile_name = match requested.as_str() {
        Some(name) => Value::String(resolve_profile_name(&app.db(), name)?),
        None => requested.clone(),
    };
    let stored = fetch_profile_by_name(&app.db(), &profile_name)?;
    let Some(mut profile_h) = stored else {
        return Ok(Reply::value(
            404,
            &json!({"ok": false, "reason": format!("no profile named {}", concat(&requested))}),
        ));
    };
    let req_device = opt(&payload, "device")?;
    if let Some(d) = req_device
        && d.as_str() != Some("")
        && !is_valid_device(d)
    {
        return Ok(invalid_device(d));
    }
    // C82 (#25): preview refuses what spawn refuses.
    if let Some(reason) =
        stored_device_error(req_device, &profile_h.to_serde(), &concat(&profile_name))?
    {
        return Ok(error_reply(400, reason));
    }
    let only = opt(&payload, "node_id")?
        .cloned()
        .filter(|v| !v.is_null() && v.as_str() != Some(""));
    let device = resolve_device(req_device, &profile_h.to_serde())?;
    apply_device(&mut profile_h, &device)?;
    let mut profile = profile_h.to_serde();
    let failed = |reason: String| Reply::value(200, &json!({"ok": false, "reason": reason}));

    if let Some(node) = &only
        && let Some((_, reason)) = requested_node_reason(app, node)?
    {
        return Ok(failed(reason));
    }
    if let Some(target) = &only
        && opt(&profile, "binary")?.and_then(Value::as_str) != Some("local")
        && device.as_str() == Some("auto")
        && node_is_cpu_only(&app.db(), target)?
    {
        apply_device(&mut profile_h, &Value::String("cpu".into()))?;
        profile = profile_h.to_serde();
    }

    if opt(&profile, "binary")?.and_then(Value::as_str) == Some("local") {
        return Ok(match pick_placement_local(app, &profile, only.as_ref())? {
            Err((_, reason)) => failed(reason),
            Ok(lp) => Reply::value(
                200,
                &json!({
                    "ok": true,
                    "node_id": lp.node_id,
                    "cpu_only": as_list(&lp.gpu_indices)?.is_empty(),
                    "gpu_indices": lp.gpu_indices,
                    "est_mb": lp.est_mb,
                    "model_path": lp.model_path,
                }),
            ),
        });
    }
    let Some(alias) = opt(&profile, "model_alias")?.cloned() else {
        // C84 (#33): a default_model-only profile is placed the way POST
        // /services and auto-spawn place it: `pick_placement` on that path.
        let Some(default_model) = opt(&profile, "default_model")?.cloned() else {
            return Ok(failed(format!(
                "no model resolved for {} (profile has no model_alias and no default_model)",
                concat(&profile_name)
            )));
        };
        return match pick_placement(app, &default_model, &profile, only.as_ref())? {
            Err((_, reason)) => Ok(failed(reason)),
            Ok(Some(mut pick)) => {
                pick.model_path = default_model;
                placed_preview(app, &pick)
            }
            Ok(None) => {
                let (context, kv) = gguf::profile_context_and_kv(&profile)?;
                let needed =
                    gguf::estimate_model_path(Path::new(&concat(&default_model)), context, &kv)?
                        .total_mb;
                let required = required_vram_mb(needed);
                let on = only
                    .as_ref()
                    .map_or(String::new(), |n| format!(" on node {}", concat(n)));
                if is_zero(gpu_layers(&profile)?.as_ref()) {
                    let live = live_nodes_ram(app, only.as_ref())?;
                    let reason = if live.is_empty() {
                        format!(
                            "no live active node{on} is available for {}",
                            concat(&profile_name)
                        )
                    } else {
                        let avail = live
                            .iter()
                            .map(format_node_ram)
                            .collect::<Vec<_>>()
                            .join(", ");
                        format!(
                            "no node{on} has free RAM to fit the model + KV cache ({}; available: \
                             {avail})",
                            format_vram_need(needed, required, false),
                        )
                    };
                    return Ok(Reply::value(
                        200,
                        &json!({
                            "ok": false,
                            "reason": reason,
                            "est_mb": f64_value(needed),
                            "required_mb": json!(required.ceil() as i64),
                            "candidates": ram_candidates_json(&live),
                        }),
                    ));
                }
                let live = live_nodes_vram(app, only.as_ref())?;
                let reason = if live.is_empty() {
                    format!(
                        "no live active node{on} is available for {}",
                        concat(&profile_name)
                    )
                } else {
                    let avail = live
                        .iter()
                        .map(format_node_vram)
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!(
                        "no node{on} has free VRAM to fit the model + KV cache ({}; available: \
                         {avail})",
                        format_vram_need(needed, required, false),
                    )
                };
                Ok(Reply::value(
                    200,
                    &json!({
                        "ok": false,
                        "reason": reason,
                        "est_mb": f64_value(needed),
                        "required_mb": json!(required.ceil() as i64),
                        "candidates": candidates_json(&live),
                    }),
                ))
            }
        };
    };
    let Some(pick) = pick_placement_via_alias(app, &alias, &profile, only.as_ref())? else {
        return match diagnose_alias_miss(app, &alias, &profile, only.as_ref())? {
            AliasPlacementMiss::NotInCatalog => Ok(failed(match only.as_ref() {
                Some(node) => format!(
                    "alias '{}' is not on node {}'s disk. Pull it via the catalog page first.",
                    concat(&alias),
                    concat(node),
                ),
                None => format!(
                    "alias '{}' is not on any node's disk. Pull it via the catalog page first.",
                    concat(&alias)
                ),
            })),
            AliasPlacementMiss::NoLiveNode { unavailable } => Ok(Reply::value(
                200,
                &json!({
                    "ok": false,
                    "reason": format!(
                        "alias '{}' is only on unavailable node(s): {}",
                        concat(&alias),
                        format_unavailable_nodes(&unavailable),
                    ),
                    "est_mb": Value::Null,
                    "unavailable_nodes": unavailable_json(&unavailable),
                }),
            )),
            AliasPlacementMiss::Unsized { reason } => Ok(Reply::value(
                200,
                &json!({"ok": false, "reason": reason, "est_mb": Value::Null}),
            )),
            AliasPlacementMiss::InsufficientVram {
                est_mb,
                required_mb,
                weights_only,
                candidates,
                unavailable,
                ..
            } => {
                let avail = candidates
                    .iter()
                    .map(format_node_vram)
                    .collect::<Vec<_>>()
                    .join(", ");
                let skipped = if unavailable.is_empty() {
                    String::new()
                } else {
                    format!(
                        "; skipped unavailable node(s): {}",
                        format_unavailable_nodes(&unavailable),
                    )
                };
                let reason = if weights_only {
                    format!(
                        "no node has free VRAM to fit the model (~{} MB weights, ~{} MB with 10% \
                         headroom; the catalog entry has no architecture metadata, so the KV \
                         cache is not counted; available: {avail}{skipped})",
                        est_mb.trunc() as i64,
                        required_mb.ceil() as i64,
                    )
                } else {
                    format!(
                        "no node has free VRAM to fit the model + KV cache ({}; available: \
                         {avail}{skipped})",
                        format_vram_need(est_mb, required_mb, false),
                    )
                };
                let mut body = Map::new();
                body.insert("ok".into(), json!(false));
                body.insert("reason".into(), Value::String(reason));
                body.insert("est_mb".into(), f64_value(est_mb));
                body.insert("required_mb".into(), json!(required_mb.ceil() as i64));
                body.insert("candidates".into(), candidates_json(&candidates));
                if !unavailable.is_empty() {
                    body.insert("unavailable_nodes".into(), unavailable_json(&unavailable));
                }
                Ok(Reply::value(200, &Value::Object(body)))
            }
            AliasPlacementMiss::InsufficientRam {
                est_mb,
                required_mb,
                weights_only,
                candidates,
                unavailable,
                ..
            } => {
                let avail = candidates
                    .iter()
                    .map(format_node_ram)
                    .collect::<Vec<_>>()
                    .join(", ");
                let skipped = if unavailable.is_empty() {
                    String::new()
                } else {
                    format!(
                        "; skipped unavailable node(s): {}",
                        format_unavailable_nodes(&unavailable),
                    )
                };
                let reason = if weights_only {
                    format!(
                        "no node has free RAM to fit the model (~{} MB weights, ~{} MB with 10% \
                         headroom; the catalog entry has no architecture metadata, so the KV \
                         cache is not counted; available: {avail}{skipped})",
                        est_mb.trunc() as i64,
                        required_mb.ceil() as i64,
                    )
                } else {
                    format!(
                        "no node has free RAM to fit the model + KV cache ({}; available: \
                         {avail}{skipped})",
                        format_vram_need(est_mb, required_mb, false),
                    )
                };
                let mut body = Map::new();
                body.insert("ok".into(), json!(false));
                body.insert("reason".into(), Value::String(reason));
                body.insert("est_mb".into(), f64_value(est_mb));
                body.insert("required_mb".into(), json!(required_mb.ceil() as i64));
                body.insert("candidates".into(), ram_candidates_json(&candidates));
                if !unavailable.is_empty() {
                    body.insert("unavailable_nodes".into(), unavailable_json(&unavailable));
                }
                Ok(Reply::value(200, &Value::Object(body)))
            }
        };
    };
    placed_preview(app, &pick)
}

/// The `ok: true` preview of `pick`, with the free memory it was picked on.
fn placed_preview(app: &App, pick: &Pick) -> HResult<Reply> {
    let indices = as_list(&pick.gpu_indices)?.clone();
    let cpu_only = indices.is_empty();
    let mut free_total = 0.0;
    let db = app.db();
    let found = rows(
        &db,
        "select hardware_json from nodes where node_id = ?",
        vec![bind(&pick.node_id)?],
    )?;
    if let Some(row) = found.first() {
        let hw = parse_json(field(row, "hardware_json")?)?;
        if cpu_only {
            free_total = opt(&hw, "ram_free_mb")?.map_or(Ok(0.0), number)?.trunc();
        } else if let Some(gpus) = opt(&hw, "gpus")? {
            for g in as_list(gpus)? {
                for idx in &indices {
                    if same(field(g, "index")?, idx) {
                        free_total += number(field(g, "free_mb")?)?;
                    }
                }
            }
        }
    }
    Ok(Reply::value(
        200,
        &json!({
            "ok": true,
            "node_id": pick.node_id,
            "gpu_indices": pick.gpu_indices,
            "cpu_only": cpu_only,
            "est_mb": pick.est_mb,
            "free_mb_on_picked_gpus": f64_value(free_total),
            "model_path": pick.model_path,
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gpus(free: &[i64]) -> Value {
        Value::Array(
            free.iter()
                .enumerate()
                .map(|(i, f)| json!({"index": i, "free_mb": f}))
                .collect(),
        )
    }

    #[test]
    fn subset_prefers_fewest_cards_then_most_headroom() {
        let pick = pick_gpu_subset(&gpus(&[4000, 9000, 9000]), 8000.0)
            .unwrap()
            .unwrap();
        assert_eq!(pick.indices, [json!(1)]);
        let pick = pick_gpu_subset(&gpus(&[6000, 5000, 6000]), 10000.0)
            .unwrap()
            .unwrap();
        assert_eq!(pick.indices, [json!(0), json!(2)]);
        assert_eq!(pick.tensor_split, [json!(6000), json!(6000)]);
        assert!(pick_gpu_subset(&gpus(&[100]), 1000.0).unwrap().is_none());
        assert!(pick_gpu_subset(&json!([]), 1.0).unwrap().is_none());
        assert!(pick_gpu_subset(&json!([{"index": 0}]), 1.0).is_err());
    }

    #[test]
    fn catalog_placement_ignores_node_models_insertion_order_c89() {
        // Two live nodes that both fit: the pick is the same whichever node's
        // rows were written last (a heartbeat rewrites its node's rows). Rank:
        // earliest registered_at, then node_id; a catalog row of a node with
        // no nodes row sorts last.
        let pick_for =
            |order: &[&str], registered: [&str; 2], free_a: i64| -> (Vec<Value>, Option<Value>) {
                let db = Connection::open_in_memory().unwrap();
                crate::db::init(&db).unwrap();
                for (node, registered_at) in ["a", "b"].into_iter().zip(registered) {
                    let free = if node == "a" { free_a } else { 20000 };
                    let hw = json!({"gpus": [{"index": 0, "total_mb": 24000, "free_mb": free}]});
                    db.execute(
                        "insert into nodes (node_id, hostname, role, hardware_json, agent_url, \
                     registered_at, last_seen_at, state) values (?1, ?1, 'gpu', ?2, \
                     'http://127.0.0.1:1', ?3, datetime('now'), 'active')",
                        (node, hw.to_string(), registered_at),
                    )
                    .unwrap();
                }
                for node in order {
                    db.execute(
                        "insert into node_models (node_id, alias, path, size_mb) \
                     values (?1, 'm', '/' || ?1, 5000)",
                        [node],
                    )
                    .unwrap();
                }
                let config = crate::config::Config {
                    host: "127.0.0.1".into(),
                    port: 0,
                    data_dir: None,
                    stale_node_seconds: 90,
                    measure_min_uptime_s: 45,
                    auth: crate::config::AuthConfig::default(),
                    curl_search_path: None,
                };
                let app = crate::App::new(config, db);
                let profile =
                    json!({"intent": {"gpu_layers": 99}, "context": 4096, "kv_type": "f16"});
                let ranked = nodes_with_alias(&app.db(), &json!("m"))
                    .unwrap()
                    .into_iter()
                    .map(|r| r["node_id"].clone())
                    .collect();
                let pick = pick_placement_via_alias(&app, &json!("m"), &profile, None)
                    .unwrap()
                    .map(|p| p.node_id);
                (ranked, pick)
            };
        let (old, new) = ("2026-01-01 00:00:00", "2026-01-02 00:00:00");
        for order in [
            &["a", "b"][..],
            &["b", "a"],
            &["ghost", "b", "a"],
            &["b", "ghost", "a"],
        ] {
            let ghost = order.contains(&"ghost");
            let with_ghost = |mut v: Vec<Value>| {
                if ghost {
                    v.push(json!("ghost"));
                }
                v
            };
            // a registered first: a, whatever the rowid order.
            assert_eq!(
                pick_for(order, [old, new], 20000),
                (with_ghost(vec![json!("a"), json!("b")]), Some(json!("a"))),
                "{order:?}"
            );
            // b registered first: b.
            assert_eq!(
                pick_for(order, [new, old], 20000),
                (with_ghost(vec![json!("b"), json!("a")]), Some(json!("b"))),
                "{order:?}"
            );
            // Same second: node_id breaks the tie.
            assert_eq!(
                pick_for(order, [old, old], 20000),
                (with_ghost(vec![json!("a"), json!("b")]), Some(json!("a"))),
                "{order:?}"
            );
            // Only b fits: b, though a ranks first.
            assert_eq!(
                pick_for(order, [old, new], 1000).1,
                Some(json!("b")),
                "{order:?}"
            );
        }
    }

    #[test]
    fn greedy_matches_exhaustive_enumeration() {
        let mut seed = 0x9e37_79b9_u64;
        for _ in 0..2000 {
            let n = (seed % 7 + 1) as usize;
            let entries: Vec<(Value, Value, f64)> = (0..n)
                .map(|i| {
                    seed = seed
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    let free = ((seed >> 33) % 5) as f64 * 1000.0;
                    (json!(i), json!(free), free)
                })
                .collect();
            let needed = ((seed >> 20) % 15000) as f64;
            assert_eq!(
                exhaustive(&entries, needed),
                greedy(&entries, needed),
                "{entries:?} {needed}"
            );
        }
    }

    #[test]
    fn ports_and_devices() {
        assert_eq!(extract_port("http://10.0.0.5:8766").unwrap(), 8766);
        assert_eq!(extract_port("http://host/x").unwrap(), 0);
        assert!(extract_port("http://[::1]:9").is_err());
        assert_eq!(next_port(&json!(18080)).unwrap(), json!(18081));
        assert!(next_port(&Value::Null).is_err());
        let mut p = crate::hjson::parse_str(
            r#"{"binary":"x","intent":{"context":1,"gpu_layers":20},"k":1}"#,
        )
        .unwrap();
        apply_device(&mut p, &json!("cpu")).unwrap();
        assert_eq!(
            p.stringify(),
            r#"{"binary":"x","intent":{"context":1,"gpu_layers":0},"k":1}"#
        );
        apply_device(&mut p, &json!("gpu")).unwrap();
        assert_eq!(
            p.stringify(),
            r#"{"binary":"x","intent":{"context":1,"gpu_layers":99},"k":1}"#
        );
        let mut bare = crate::hjson::parse_str(r#"{"binary":"x"}"#).unwrap();
        apply_device(&mut bare, &json!("tpu")).unwrap();
        assert_eq!(
            bare.stringify(),
            r#"{"binary":"x","intent":{"gpu_layers":99}}"#
        );
        assert_eq!(
            resolve_device(Some(&json!("")), &json!({"default_device": "cpu"})).unwrap(),
            json!("cpu")
        );
        assert_eq!(resolve_device(None, &json!({})).unwrap(), json!("auto"));
    }

    #[test]
    fn spawn_device_follows_the_gpus_sent_c82() {
        // The reply's device is the gpus the CP sent, not intent.gpu_layers.
        assert_eq!(device_for_gpus(Some(&json!([0]))), "gpu");
        assert_eq!(device_for_gpus(Some(&json!([0, 1]))), "gpu");
        assert_eq!(device_for_gpus(Some(&json!([]))), "cpu");
        assert_eq!(device_for_gpus(Some(&json!("0"))), "gpu");
        assert_eq!(device_for_gpus(Some(&json!(""))), "cpu");
        assert_eq!(device_for_gpus(Some(&Value::Null)), "cpu");
        assert_eq!(device_for_gpus(None), "cpu");
    }

    #[test]
    fn unknown_stored_default_device_is_refused_c82() {
        let err = |req: Option<&Value>, profile: Value| {
            stored_device_error(req, &profile, "chat").unwrap()
        };
        let tpu = json!({"default_device": "tpu"});
        assert_eq!(
            err(None, tpu.clone()).as_deref(),
            Some(
                "profile chat has an invalid default_device 'tpu' (expected auto|cpu|gpu); fix \
                 it with PUT /api/profiles/chat or pass device in the request"
            )
        );
        assert!(err(Some(&json!("")), tpu.clone()).is_some());
        assert!(err(None, json!({"default_device": 5})).is_some());
        // A request device overrides the stored one.
        assert_eq!(err(Some(&json!("gpu")), tpu), None);
        // Unset and valid stored values are accepted.
        for ok in [
            json!({}),
            json!({"default_device": null}),
            json!({"default_device": ""}),
            json!({"default_device": "auto"}),
            json!({"default_device": "cpu"}),
            json!({"default_device": "gpu"}),
        ] {
            assert_eq!(err(None, ok.clone()), None, "{ok}");
        }
    }

    #[test]
    fn non_object_spawn_replies_are_named_502s_c78() {
        let reply = |status: u16, body: &str| {
            let response = crate::client::Response {
                status,
                body: body.into(),
                content_type: None,
            };
            let parsed = crate::hjson::parse_str(body).ok();
            let r = non_object_spawn_reply(
                &json!("gpu2"),
                Some(&json!(18080)),
                &response,
                parsed.as_ref(),
            );
            assert_eq!(r.status, 502, "{body}");
            let v: Value = serde_json::from_str(&r.body).unwrap();
            assert_eq!(v["node_id"], "gpu2");
            assert_eq!(v["port"], 18080);
            assert_eq!(v["agent_status"], status);
            let error = v["error"].as_str().unwrap().to_owned();
            assert!(!error.contains("unreachable"), "{error}");
            assert!(
                error.ends_with("); the service may be running: check GET /services"),
                "{error}"
            );
            error
        };
        for (status, body, what) in [
            (204, "", "an empty body"),
            (200, "  ", "an empty body"),
            (200, "not json", "invalid JSON"),
            (200, "[1]", "a JSON array"),
            (200, "[]", "a JSON array"),
            (200, "5", "a JSON number"),
            (200, "1.5", "a JSON number"),
            (200, "true", "a JSON boolean"),
            (200, "null", "JSON null"),
            (202, "\"str\"", "a JSON string"),
        ] {
            let error = reply(status, body);
            assert!(
                error.starts_with(&format!(
                    "agent on node gpu2 accepted the spawn (HTTP {status}) but its reply is not a \
                     JSON object (got {what}); "
                )),
                "{error}"
            );
        }
    }
}
