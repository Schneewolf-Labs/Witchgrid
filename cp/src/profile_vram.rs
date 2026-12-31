//! Measured VRAM per profile (`profile_vram`) and the sizing the layout
//! planner derives from it, following v0.9.7 `cp/cp.hml`:
//! `measurement_key`, `record_measurements` (with the `est_mb` refresh),
//! `record_profile_vram`, `record_startup_s`, `profile_vram_row`,
//! `catalog_row_for`, `catalog_estimate_mb`, `profile_ctx`, `profile_kv`,
//! `spawn_shape`, `profile_fp_of`, `default_startup_s`, `estimate_service`,
//! `estimate_shared` and `with_recorded_peak`.
//!
//! Spawn and the placement preview do not read this table in v0.9.7: they
//! size by the GGUF estimate only. Measured reuse is the planner's.

use std::path::Path;

use rusqlite::Connection;
use rusqlite::types::Value as Sql;
use serde_json::{Value, json};

use crate::fingerprint::profile_fingerprint;
use crate::gguf;
use crate::hjson::HValue;
use crate::hval::{self, HResult, Internal, bind, concat, concat_opt, opt, req as field};
use crate::layout::{OMap, same_gpus, sorted_ints, spread_mb};
use crate::lora_share;
use crate::placement::{apply_device, local_decl_on_node, resolve_device, rows};
use crate::profiles::fetch_profile_by_name;

pub const MULTI_GPU_OVERHEAD_FRACTION: f64 = 0.10;
const SHARED_LORA_DEFAULT_MB: f64 = 512.0;

// ── keys and recording ────────────────────────────────────────────────

/// `measurement_key(e)`: `(key, fp)` for a measured service entry. A shared
/// server is keyed by its member set (`shared:<group>|a=fp,b=fp`), and that
/// key is also its fingerprint. `None` for a server with no members.
pub fn measurement_key(e: &Value) -> HResult<Option<(String, String)>> {
    let profile = concat_opt(opt(e, "profile")?);
    if profile.starts_with("shared:") {
        let mut parts = Vec::new();
        if let Some(members) = opt(e, "members")? {
            // `for (m in members)`: array elements, object values (stored
            // key order), string characters (the first property access
            // throws; "" walks nothing), anything else throws.
            let members: Vec<&Value> = match members {
                Value::Array(items) => items.iter().collect(),
                Value::Object(map) => map.values().collect(),
                Value::String(text) if text.is_empty() => Vec::new(),
                Value::String(_) => {
                    return Err(Internal(
                        "Property access requires object (from type rune)".into(),
                    ));
                }
                _ => return Err(Internal("for-in requires array, object, or string".into())),
            };
            for m in members {
                parts.push(format!(
                    "{}={}",
                    concat(field(m, "profile")?),
                    concat(field(m, "fp")?)
                ));
            }
        }
        if parts.is_empty() {
            return Ok(None);
        }
        parts.sort();
        let key = format!("{profile}|{}", parts.join(","));
        return Ok(Some((key.clone(), key)));
    }
    Ok(Some((profile, concat_opt(opt(e, "profile_fp")?))))
}

/// `record_measurements(node_id, entries)`: record each running entry that
/// has been up long enough, then refresh the row's `est_mb` with the GGUF
/// estimate of the profile it was measured under (non-shared entries whose
/// fingerprint is the stored profile's).
pub fn record_measurements(
    db: &Connection,
    min_uptime_s: i64,
    node_id: &Value,
    entries: &Value,
) -> HResult<()> {
    let items: &[Value] = match entries {
        Value::Array(items) => items,
        Value::Object(map) if map.is_empty() => &[],
        _ => return Err(Internal("cannot iterate service_vram".into())),
    };
    for e in items {
        if opt(e, "state")?.and_then(Value::as_str) != Some("running") {
            continue;
        }
        let total = hval::to_i64(opt(e, "vram_total_mb")?.unwrap_or(&json!(0)))?;
        if total <= 0 {
            continue;
        }
        if hval::to_i64(opt(e, "uptime_s")?.unwrap_or(&json!(0)))? < min_uptime_s {
            continue;
        }
        let Some((key, fp)) = measurement_key(e)? else {
            continue;
        };
        if fp.is_empty() {
            continue;
        }
        let gpus = opt(e, "gpus")?.cloned().unwrap_or_else(|| json!([]));
        let vram = opt(e, "vram_mb")?.cloned().unwrap_or_else(|| json!({}));
        record_profile_vram(db, &key, &fp, node_id, &gpus, &vram, total)?;
        let profile = field(e, "profile")?;
        if concat(profile).starts_with("shared:") {
            continue;
        }
        let Some(p) = fetch_profile_by_name(db, profile)? else {
            continue;
        };
        if profile_fp_of(&p)? != fp {
            continue;
        }
        let view = p.to_serde();
        let ngpus = match &gpus {
            Value::Array(items) => items.len(),
            _ => 0,
        };
        let est = catalog_estimate_mb(db, node_id, &view, profile_ctx(&view)?, ngpus)?;
        if est > 0 {
            db.execute(
                "update profile_vram set est_mb = ? where key = ?",
                (est as f64, &key),
            )?;
        }
    }
    Ok(())
}

/// `record_profile_vram`: keep the largest measurement for the same
/// fingerprint and GPU set; a new fingerprint or GPU set replaces it.
fn record_profile_vram(
    db: &Connection,
    key: &str,
    fp: &str,
    node_id: &Value,
    gpus: &Value,
    vram: &Value,
    total: i64,
) -> HResult<()> {
    let gpus_json = gpus.to_string();
    let existing: Option<(String, Option<String>, i64)> = db
        .query_row(
            "select fp, gpus_json, total_mb from profile_vram where key = ?",
            [key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok();
    if let Some((old_fp, old_gpus, old_total)) = existing
        && old_fp == fp
        && old_gpus.as_deref() == Some(gpus_json.as_str())
        && old_total >= total
    {
        return Ok(());
    }
    db.execute(
        "insert into profile_vram (key, fp, node_id, gpus_json, vram_json, total_mb, measured_at) \
         values (?, ?, ?, ?, ?, ?, datetime('now')) on conflict(key) do update set \
         fp = excluded.fp, node_id = excluded.node_id, gpus_json = excluded.gpus_json, \
         vram_json = excluded.vram_json, total_mb = excluded.total_mb, \
         measured_at = excluded.measured_at",
        (key, fp, bind(node_id)?, gpus_json, vram.to_string(), total),
    )?;
    Ok(())
}

/// `record_startup_s(key, secs)`: written by layout apply after a start.
pub fn record_startup_s(db: &Connection, key: &str, secs: f64) -> HResult<()> {
    db.execute(
        "insert into profile_vram (key, fp, vram_json, total_mb, startup_s, measured_at) \
         values (?, '', '{}', 0, ?, datetime('now')) \
         on conflict(key) do update set startup_s = excluded.startup_s",
        (key, secs),
    )?;
    Ok(())
}

/// A `profile_vram` row with its JSON columns parsed.
#[derive(Clone, Debug, PartialEq)]
pub struct VramRow {
    pub fp: String,
    pub gpus: Value,
    pub gpus_json: String,
    pub vram: Value,
    pub total_mb: i64,
    pub startup_s: Option<f64>,
    pub est_mb: Option<f64>,
    pub measured_at: String,
}

/// `profile_vram_row(key)`.
pub fn profile_vram_row(db: &Connection, key: &str) -> HResult<Option<VramRow>> {
    let found = rows(
        db,
        "select key, fp, node_id, gpus_json, vram_json, total_mb, startup_s, est_mb, measured_at \
         from profile_vram where key = ?",
        vec![Sql::Text(key.to_owned())],
    )?;
    let Some(row) = found.into_iter().next() else {
        return Ok(None);
    };
    let text = |k: &str| row.get(k).map(concat_opt_null).unwrap_or_default();
    let parse = |k: &str, empty: Value| {
        row.get(k)
            .and_then(Value::as_str)
            .and_then(|t| serde_json::from_str::<Value>(t).ok())
            .unwrap_or(empty)
    };
    let real = |k: &str| row.get(k).and_then(Value::as_f64);
    Ok(Some(VramRow {
        fp: text("fp"),
        gpus: parse("gpus_json", json!([])),
        gpus_json: text("gpus_json"),
        vram: parse("vram_json", json!({})),
        total_mb: row
            .get("total_mb")
            .map(|v| hval::to_i64(v).unwrap_or(0))
            .unwrap_or(0),
        startup_s: real("startup_s"),
        est_mb: real("est_mb"),
        measured_at: text("measured_at"),
    }))
}

fn concat_opt_null(value: &Value) -> String {
    if value.is_null() {
        "null".to_owned()
    } else {
        concat(value)
    }
}

// ── profile shape ─────────────────────────────────────────────────────

fn intent_field<'a>(profile: &'a Value, key: &str) -> HResult<Option<&'a Value>> {
    match opt(profile, "intent")? {
        Some(intent) => opt(intent, key),
        None => Ok(None),
    }
}

/// `profile_ctx(p)`: `i32(intent.context ?? context ?? 4096)`.
pub fn profile_ctx(profile: &Value) -> HResult<i64> {
    let fallback = json!(4096);
    let value = match intent_field(profile, "context")? {
        Some(v) => v,
        None => opt(profile, "context")?.unwrap_or(&fallback),
    };
    hval::to_i64(value)
}

/// `profile_kv(p)`: `"" + (intent.kv_cache_k ?? kv_type ?? "f16")`.
pub fn profile_kv(profile: &Value) -> HResult<String> {
    Ok(match intent_field(profile, "kv_cache_k")? {
        Some(v) => concat(v),
        None => match opt(profile, "kv_type")? {
            Some(v) => concat(v),
            None => "f16".to_owned(),
        },
    })
}

/// `spawn_shape(p)`: the profile as a spawn would inline it (device
/// default applied), which is what the agent fingerprints.
pub fn spawn_shape(profile: &HValue) -> HResult<HValue> {
    let mut copy = profile.clone();
    let device = resolve_device(None, &copy.to_serde())?;
    apply_device(&mut copy, &device)?;
    Ok(copy)
}

/// `profile_fp_of(p)`.
pub fn profile_fp_of(profile: &HValue) -> HResult<String> {
    if *profile == HValue::Null {
        return Ok(String::new());
    }
    Ok(profile_fingerprint(&spawn_shape(profile)?))
}

/// `default_startup_s(profile, node_id)`: seconds to healthy for a profile
/// that has never been timed.
pub fn default_startup_s(db: &Connection, profile: &Value, node_id: &Value) -> HResult<f64> {
    Ok(match opt(profile, "binary")?.and_then(Value::as_str) {
        Some("sd-server") => 20.0,
        Some("whisper-server" | "piper") => 5.0,
        Some("local") => match local_decl_on_node(db, node_id, opt(profile, "local_service")?)? {
            Some(decl) => match opt(&decl, "startup_timeout_s")? {
                Some(t) => gguf::to_f64(t)? / 2.0,
                None => 30.0,
            },
            None => 30.0,
        },
        _ => 30.0,
    })
}

// ── GGUF estimate ─────────────────────────────────────────────────────

/// `catalog_row_for(node_id, profile)`: catalog row for the profile's
/// model on a node (alias first, then path).
fn catalog_row_for(db: &Connection, node_id: &Value, profile: &Value) -> HResult<Option<Value>> {
    const COLUMNS: &str = "select node_id, path, size_mb, architecture, n_layers, n_heads, \
                           n_kv_heads, embedding_length, claimed_context from node_models ";
    if let Some(alias) = opt(profile, "model_alias")? {
        let found = rows(
            db,
            &format!("{COLUMNS}where alias = ? and node_id = ?"),
            vec![bind(alias)?, bind(node_id)?],
        )?;
        if let Some(row) = found.into_iter().next() {
            return Ok(Some(row));
        }
    }
    if let Some(path) = opt(profile, "default_model")? {
        let found = rows(
            db,
            &format!("{COLUMNS}where path = ? and node_id = ?"),
            vec![bind(path)?, bind(node_id)?],
        )?;
        if let Some(row) = found.into_iter().next() {
            return Ok(Some(row));
        }
    }
    Ok(None)
}

/// `catalog_estimate_mb(node_id, profile, ctx, ngpus)`: the GGUF estimate
/// (MB, whole service), 0 for a CPU profile, or -1 when there is none.
/// The catalog row first; else the GGUF header of a `default_model` the
/// CP can read. Multi-GPU adds the 10% overhead.
pub fn catalog_estimate_mb(
    db: &Connection,
    node_id: &Value,
    profile: &Value,
    ctx: i64,
    ngpus: usize,
) -> HResult<i64> {
    let binary = opt(profile, "binary")?;
    if binary.is_some_and(|b| !matches!(b.as_str(), Some("llama-server" | "sabrewing"))) {
        return Ok(-1);
    }
    if let Some(Value::Number(layers)) = intent_field(profile, "gpu_layers")?
        && layers.as_f64() == Some(0.0)
    {
        return Ok(0);
    }
    let row = catalog_row_for(db, node_id, profile)?;
    let default_model = opt(profile, "default_model")?;
    let readable = default_model
        .and_then(Value::as_str)
        .is_some_and(|p| Path::new(p).exists());
    if row.is_none() && !readable {
        return Ok(-1);
    }
    let kv = Value::String(profile_kv(profile)?);
    let estimate = (|| -> HResult<f64> {
        Ok(match &row {
            Some(row) => gguf::estimate_from_ingredients(row, ctx, &kv)?.total_mb,
            None => {
                let path = default_model.and_then(Value::as_str).unwrap_or("");
                gguf::estimate_model_path(Path::new(path), ctx, &kv)?.total_mb
            }
        })
    })();
    let Ok(mut total) = estimate else {
        return Ok(-1);
    };
    if ngpus > 1 {
        total *= 1.0 + MULTI_GPU_OVERHEAD_FRACTION;
    }
    Ok(total.trunc() as i64)
}

/// Estimated system RAM (MB) required to run a llama/sabrewing profile on CPU
/// (`gpus: []`), ignoring `gpu_layers == 0`. Returns `None` if no GGUF metadata
/// is available for the model on `node_id`.
pub fn cpu_ram_estimate_mb(
    db: &Connection,
    node_id: &Value,
    profile: &Value,
) -> HResult<Option<i64>> {
    let binary = opt(profile, "binary")?;
    if binary.is_some_and(|b| !matches!(b.as_str(), Some("llama-server" | "sabrewing"))) {
        return Ok(None);
    }
    let row = catalog_row_for(db, node_id, profile)?;
    let default_model = opt(profile, "default_model")?;
    let readable = default_model
        .and_then(Value::as_str)
        .is_some_and(|p| Path::new(p).exists());
    if row.is_none() && !readable {
        return Ok(None);
    }
    let ctx = profile_ctx(profile)?;
    let kv = Value::String(profile_kv(profile)?);
    let estimate = (|| -> HResult<Option<f64>> {
        Ok(match &row {
            Some(row) => gguf::estimate_catalog_row(row, ctx, &kv)?.total_mb(),
            None => {
                let path = default_model.and_then(Value::as_str).unwrap_or("");
                Some(gguf::estimate_model_path(Path::new(path), ctx, &kv)?.total_mb)
            }
        })
    })();
    match estimate {
        Ok(Some(total)) if total.is_finite() && total > 0.0 => Ok(Some(total.trunc() as i64)),
        _ => Ok(None),
    }
}

// ── sizing for the planner ────────────────────────────────────────────

/// A sizing: per-GPU MB (as shown), where it came from, and a note when
/// nothing was known.
#[derive(Clone, Debug, PartialEq)]
pub struct Sized {
    pub mb: Value,
    pub source: String,
    pub note: Option<String>,
}

fn spread(total: i64, gpus: &[i64]) -> Value {
    spread_mb(total, gpus).to_value()
}

fn measured(row: &VramRow) -> String {
    format!("measured {}", row.measured_at)
}

fn respread(row: &VramRow) -> String {
    format!("measured on GPUs {}, respread", row.gpus_json)
}

/// `estimate_service(name, profile, entry, node_id, gpus)`: request
/// `vram_mb`, profile `vram_mb`, the measured row (same fingerprint: as
/// measured, or respread over another GPU set; older fingerprint: scaled
/// by the GGUF estimates), a local declaration, the GGUF estimate.
pub fn estimate_service(
    db: &Connection,
    name: &str,
    profile: &HValue,
    entry: &Value,
    node_id: &Value,
    gpus: &[i64],
) -> HResult<Sized> {
    let view = profile.to_serde();
    let g = sorted_ints(&Value::Array(gpus.iter().map(|i| json!(i)).collect()));
    let sized = |mb: Value, source: &str| Sized {
        mb,
        source: source.to_owned(),
        note: None,
    };
    if g.is_empty() {
        return Ok(sized(json!({}), "cpu (no GPU)"));
    }
    if let Some(vm) = opt(entry, "vram_mb")? {
        if vm.is_object() {
            return Ok(sized(vm.clone(), "request vram_mb"));
        }
        return Ok(sized(spread(hval::to_i64(vm)?, &g), "request vram_mb"));
    }
    if let Some(vm) = opt(&view, "vram_mb")? {
        return Ok(sized(spread(hval::to_i64(vm)?, &g), "profile vram_mb"));
    }
    let fp = profile_fp_of(profile)?;
    if let Some(pv) = profile_vram_row(db, name)?
        && pv.total_mb > 0
    {
        if pv.fp == fp {
            if same_gpus(&pv.gpus, &json!(g)) {
                return Ok(sized(pv.vram.clone(), &measured(&pv)));
            }
            let mut total = pv.total_mb;
            let measured_on = match &pv.gpus {
                Value::Array(items) => items.len(),
                _ => 0,
            };
            if g.len() > measured_on {
                total = (total as f64 * (1.0 + MULTI_GPU_OVERHEAD_FRACTION)).trunc() as i64;
            }
            return Ok(sized(spread(total, &g), &respread(&pv)));
        }
        let est_new = catalog_estimate_mb(db, node_id, &view, profile_ctx(&view)?, g.len())?;
        if est_new > 0
            && let Some(est_old) = pv.est_mb.filter(|e| *e > 0.0)
        {
            let scaled = (pv.total_mb as f64 * est_new as f64 / est_old).trunc() as i64;
            return Ok(sized(
                spread(scaled, &g),
                "measured under an older profile version, scaled by the GGUF estimate",
            ));
        }
    }
    if opt(&view, "binary")?.and_then(Value::as_str) == Some("local") {
        let decl = local_decl_on_node(db, node_id, opt(&view, "local_service")?)?;
        let need = match &decl {
            Some(d) => opt(d, "vram_mb")?.map_or(Ok(0), hval::to_i64)?,
            None => 0,
        };
        return Ok(sized(spread(need, &g), "local declaration vram_mb"));
    }
    let est = catalog_estimate_mb(db, node_id, &view, profile_ctx(&view)?, g.len())?;
    if est >= 0 {
        return Ok(sized(
            spread(est, &g),
            "GGUF estimate (overestimates hybrid models; pass vram_mb)",
        ));
    }
    Ok(Sized {
        mb: spread(0, &g),
        source: "unknown".into(),
        note: Some(format!(
            "{name}: no measurement or estimate; counted as 0 MB — pass vram_mb"
        )),
    })
}

/// One member of a shared server being sized.
pub struct SharedMember<'a> {
    pub name: &'a str,
    pub profile: &'a HValue,
    pub entry: &'a Value,
}

/// `desired_config(member_profs)` (`agent/lora_share.hml`): `(context,
/// adapter count)` of the server the members need.
fn desired_config(profiles: &[Value]) -> HResult<(i64, usize)> {
    let mut adapters: Vec<String> = Vec::new();
    let mut slots = 0;
    let mut cps = 0;
    for p in profiles {
        slots += lora_share::member_slots(p)?;
        cps = cps.max(lora_share::member_ctx_per_slot(p)?);
        for a in lora_share::profile_adapters(p).map_err(Internal)? {
            if !adapters.contains(&a) {
                adapters.push(a);
            }
        }
    }
    Ok((cps * slots, adapters.len()))
}

/// `estimate_shared(group, members, node_id, gpus)`: a request `vram_mb` on
/// any member (whole server), the measured member set, or the GGUF
/// estimate of the first member's model plus each adapter.
pub fn estimate_shared(
    db: &Connection,
    group: &str,
    members: &[SharedMember],
    node_id: &Value,
    gpus: &[i64],
) -> HResult<Sized> {
    let mut g = gpus.to_vec();
    g.sort_unstable();
    let source = "request vram_mb (whole shared server)";
    for m in members {
        if let Some(vm) = opt(m.entry, "vram_mb")? {
            let mb = if vm.is_object() {
                vm.clone()
            } else {
                spread(hval::to_i64(vm)?, &g)
            };
            return Ok(Sized {
                mb,
                source: source.into(),
                note: None,
            });
        }
    }
    let mut parts = Vec::new();
    for m in members {
        parts.push(format!("{}={}", m.name, profile_fp_of(m.profile)?));
    }
    parts.sort();
    let key = format!("shared:{group}|{}", parts.join(","));
    if let Some(pv) = profile_vram_row(db, &key)?
        && pv.total_mb > 0
    {
        let (mb, source) = if same_gpus(&pv.gpus, &json!(g)) {
            (pv.vram.clone(), measured(&pv))
        } else {
            (spread(pv.total_mb, &g), respread(&pv))
        };
        return Ok(Sized {
            mb,
            source,
            note: None,
        });
    }
    let views: Vec<Value> = members.iter().map(|m| m.profile.to_serde()).collect();
    let first = views.first().cloned().unwrap_or(Value::Null);
    let (ctx, adapters) = match desired_config(&views) {
        Ok(found) => found,
        Err(_) => (profile_ctx(&first)?, 0),
    };
    let mut per_adapter = SHARED_LORA_DEFAULT_MB;
    for p in &views {
        if let Some(mb) = opt(p, "lora_mb")? {
            per_adapter = gguf::to_f64(mb)?;
        }
    }
    let est = catalog_estimate_mb(db, node_id, &first, ctx, g.len())?;
    if est < 0 {
        return Ok(Sized {
            mb: spread(0, &g),
            source: "unknown".into(),
            note: Some(format!(
                "shared:{group}: no measurement or estimate; pass vram_mb on a member"
            )),
        });
    }
    let total = (est as f64 + per_adapter * adapters as f64).trunc() as i64;
    Ok(Sized {
        mb: spread(total, &g),
        source: "GGUF estimate for the shared server (overestimates hybrid models; pass vram_mb)"
            .into(),
        note: None,
    })
}

/// `with_recorded_peak(profile, fp, gpus, mb)`: a running service's memory
/// raised to the largest value recorded for the same fingerprint and GPU
/// set (an sd-server allocates buffers on its first image).
pub fn with_recorded_peak(
    db: &Connection,
    profile: &str,
    fp: &str,
    gpus: &Value,
    mb: OMap<i64>,
) -> HResult<OMap<i64>> {
    let Some(pv) = profile_vram_row(db, profile)? else {
        return Ok(mb);
    };
    if pv.fp != fp || !same_gpus(&pv.gpus, gpus) {
        return Ok(mb);
    }
    let mut out = mb;
    if let Value::Object(recorded) = &pv.vram {
        for (k, v) in recorded {
            let v = crate::layout::ival(v);
            if v > out.get(k).copied().unwrap_or(0) {
                out.set(k, v);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hjson::parse_str;

    fn db() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        crate::db::init(&db).unwrap();
        db
    }

    fn catalog(db: &Connection) {
        db.execute(
            "insert into node_models (node_id, alias, path, size_mb, architecture, n_layers, \
             n_heads, n_kv_heads, embedding_length) values ('n', 'm7', '/m/m7.gguf', 5000, \
             'llama', 32, 32, 8, 4096)",
            [],
        )
        .unwrap();
    }

    fn profile(json: &str) -> HValue {
        parse_str(json).unwrap()
    }

    const CHAT: &str =
        r#"{"binary":"llama-server","intent":{"context":8192},"kv_type":"f16","model_alias":"m7"}"#;

    #[test]
    fn measurement_keys_for_dedicated_and_shared_services() {
        assert_eq!(
            measurement_key(&json!({"profile": "chat", "profile_fp": "abc"})).unwrap(),
            Some(("chat".into(), "abc".into()))
        );
        assert_eq!(
            measurement_key(&json!({"profile": "chat"})).unwrap(),
            Some(("chat".into(), String::new()))
        );
        let shared = json!({"profile": "shared:g", "members": [
            {"profile": "b", "fp": "2"}, {"profile": "a", "fp": "1"}]});
        let key = "shared:g|a=1,b=2".to_owned();
        assert_eq!(measurement_key(&shared).unwrap(), Some((key.clone(), key)));
        assert_eq!(
            measurement_key(&json!({"profile": "shared:g", "members": []})).unwrap(),
            None
        );
        assert!(measurement_key(&json!({"profile": "shared:g", "members": [{}]})).is_err());
    }

    #[test]
    fn recording_keeps_the_peak_and_refreshes_est_mb() {
        let db = db();
        catalog(&db);
        let p = profile(CHAT);
        db.execute(
            "insert into profiles (name, profile_json, created_at, updated_at) \
             values ('chat', ?, 'x', 'x')",
            [p.stringify()],
        )
        .unwrap();
        let fp = profile_fp_of(&p).unwrap();
        let entry = |total: i64, uptime: i64, fp: &str| {
            json!({"profile": "chat", "state": "running", "vram_total_mb": total, "uptime_s": uptime,
                   "profile_fp": fp, "gpus": [0], "vram_mb": {"0": total}})
        };
        let node = json!("n");
        record_measurements(&db, 45, &node, &json!([entry(6000, 10, &fp)])).unwrap();
        assert_eq!(profile_vram_row(&db, "chat").unwrap(), None, "too young");
        record_measurements(&db, 45, &node, &json!([entry(6000, 100, &fp)])).unwrap();
        let row = profile_vram_row(&db, "chat").unwrap().unwrap();
        assert_eq!((row.total_mb, row.fp.as_str()), (6000, fp.as_str()));
        // 5000 MB weights + 1024 MB KV (8192 tokens, f16) + 1024 MB overhead.
        assert_eq!(row.est_mb, Some(7048.0));
        // Smaller on the same fingerprint and GPUs: the peak is kept.
        record_measurements(&db, 45, &node, &json!([entry(5000, 100, &fp)])).unwrap();
        assert_eq!(
            profile_vram_row(&db, "chat").unwrap().unwrap().total_mb,
            6000
        );
        // Another fingerprint replaces it; est_mb is left alone because the
        // stored profile no longer matches what was measured.
        db.execute("update profile_vram set est_mb = 1 where key = 'chat'", [])
            .unwrap();
        record_measurements(&db, 45, &node, &json!([entry(5000, 100, "other")])).unwrap();
        let row = profile_vram_row(&db, "chat").unwrap().unwrap();
        assert_eq!(
            (row.total_mb, row.fp.as_str(), row.est_mb),
            (5000, "other", Some(1.0))
        );
        record_startup_s(&db, "chat", 4.5).unwrap();
        record_startup_s(&db, "fresh", 2.0).unwrap();
        assert_eq!(
            profile_vram_row(&db, "chat").unwrap().unwrap().startup_s,
            Some(4.5)
        );
        let fresh = profile_vram_row(&db, "fresh").unwrap().unwrap();
        assert_eq!((fresh.total_mb, fresh.fp.as_str()), (0, ""));
    }

    #[test]
    fn sizing_prefers_measurements_and_scales_older_versions() {
        let db = db();
        catalog(&db);
        let node = json!("n");
        let p = profile(CHAT);
        let fp = profile_fp_of(&p).unwrap();
        let none = json!({});
        let est = estimate_service(&db, "chat", &p, &none, &node, &[0]).unwrap();
        assert_eq!(est.mb, json!({"0": 7048}));
        assert!(est.source.starts_with("GGUF estimate"));
        db.execute(
            "insert into profile_vram (key, fp, node_id, gpus_json, vram_json, total_mb, est_mb, \
             measured_at) values ('chat', ?, 'n', '[0]', '{\"0\":7000}', 7000, 7048, \
             '2026-01-02 03:04:05')",
            [&fp],
        )
        .unwrap();
        let est = estimate_service(&db, "chat", &p, &none, &node, &[0]).unwrap();
        assert_eq!(
            (est.mb, est.source.as_str()),
            (json!({"0": 7000}), "measured 2026-01-02 03:04:05")
        );
        let est = estimate_service(&db, "chat", &p, &none, &node, &[1, 0]).unwrap();
        assert_eq!(est.mb, json!({"0": 3850, "1": 3850}));
        assert_eq!(est.source, "measured on GPUs [0], respread");
        // Half the context: 5000 + 512 + 1024 = 6536 MB estimated now, so
        // 7000 × 6536 / 7048.
        let half = profile(&CHAT.replace("8192", "4096"));
        let est = estimate_service(&db, "chat", &half, &none, &node, &[0]).unwrap();
        assert_eq!(est.mb, json!({"0": 6491}));
        assert!(
            est.source
                .starts_with("measured under an older profile version")
        );
        // Request and profile vram_mb win over everything.
        let est =
            estimate_service(&db, "chat", &p, &json!({"vram_mb": 3001}), &node, &[0, 1]).unwrap();
        assert_eq!(
            (est.mb, est.source.as_str()),
            (json!({"0": 1501, "1": 1500}), "request vram_mb")
        );
        let fixed = profile(r#"{"binary":"llama-server","vram_mb":100}"#);
        let est = estimate_service(&db, "x", &fixed, &none, &node, &[0]).unwrap();
        assert_eq!(est.source, "profile vram_mb");
        assert_eq!(
            estimate_service(&db, "x", &fixed, &none, &node, &[])
                .unwrap()
                .source,
            "cpu (no GPU)"
        );
        let unknown = estimate_service(&db, "u", &profile("{}"), &none, &node, &[0]).unwrap();
        assert_eq!(unknown.source, "unknown");
        assert!(unknown.note.unwrap().starts_with("u: no measurement"));
        // A running service is planned at its recorded peak.
        let mut now = OMap::new();
        now.set("0", 5000);
        let peak = with_recorded_peak(&db, "chat", &fp, &json!([0]), now.clone()).unwrap();
        assert_eq!(peak.get("0"), Some(&7000));
        let other = with_recorded_peak(&db, "chat", "x", &json!([0]), now.clone()).unwrap();
        assert_eq!(other, now);
    }

    #[test]
    fn shared_servers_are_sized_by_member_set() {
        let db = db();
        catalog(&db);
        let node = json!("n");
        let a = profile(
            r#"{"binary":"llama-server","share_group":"g","lora":"/l/a","model_alias":"m7",
                "intent":{"context":4096,"parallel_slots":1}}"#,
        );
        let none = json!({});
        let members = [SharedMember {
            name: "a",
            profile: &a,
            entry: &none,
        }];
        let est = estimate_shared(&db, "g", &members, &node, &[0]).unwrap();
        // 5000 + 512 MB KV + 1024 + one 512 MB adapter.
        assert_eq!(est.mb, json!({"0": 7048}));
        let key = format!("shared:g|a={}", profile_fp_of(&a).unwrap());
        db.execute(
            "insert into profile_vram (key, fp, gpus_json, vram_json, total_mb, measured_at) \
             values (?, ?, '[0]', '{\"0\":9000}', 9000, 't')",
            [&key, &key],
        )
        .unwrap();
        let est = estimate_shared(&db, "g", &members, &node, &[0]).unwrap();
        assert_eq!(
            (est.mb, est.source.as_str()),
            (json!({"0": 9000}), "measured t")
        );
        let est = estimate_shared(&db, "g", &members, &node, &[0, 1]).unwrap();
        assert_eq!(est.mb, json!({"0": 4500, "1": 4500}));
    }

    #[test]
    fn startup_defaults_per_engine() {
        let db = db();
        let node = json!("n");
        for (binary, secs) in [("sd-server", 20.0), ("piper", 5.0), ("llama-server", 30.0)] {
            assert_eq!(
                default_startup_s(&db, &json!({"binary": binary}), &node).unwrap(),
                secs
            );
        }
        assert_eq!(default_startup_s(&db, &json!({}), &node).unwrap(), 30.0);
        assert_eq!(
            default_startup_s(
                &db,
                &json!({"binary": "local", "local_service": "v"}),
                &node
            )
            .unwrap(),
            30.0
        );
    }
}
