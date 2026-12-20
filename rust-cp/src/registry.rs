//! Node registry: `POST /register`, `GET /nodes`, `PATCH /api/nodes/{id}`,
//! `GET /healthz` and the staleness rule, following v0.9.7 `cp/cp.hml`
//! (`handle_register`, `handle_list_nodes`, `handle_patch_node`,
//! `handle_health`, `node_is_live`, `list_all_agents`).
//!
//! Statements run in the release order without an enclosing transaction,
//! so a payload that fails halfway leaves the same partial state and the
//! same 500 as the release.

use std::sync::Arc;

use rusqlite::types::Value as Sql;
use rusqlite::{Connection, params_from_iter};
use serde_json::{Map, Value, json};

use crate::App;
use crate::config::WITCHGRID_VERSION;
use crate::db::iso_now;
use crate::http::{Reply, Req};
use crate::hval::{self, HResult, Internal, bind, bind_opt, concat, concat_opt, opt, req as field};

const SAMPLE_RETENTION_SECONDS: i64 = 3600;
const MAX_LOCAL_SERVICES_PER_NODE: usize = 256;
/// `AUTOSPAWN_READY_TIMEOUT_SECONDS`, the default local startup timeout.
const DEFAULT_STARTUP_TIMEOUT_S: i64 = 60;

pub fn health() -> Reply {
    Reply::value(200, &json!({"status": "ok", "version": WITCHGRID_VERSION}))
}

/// `extract_host`: strip scheme, path and port from an agent URL.
pub fn extract_host(agent_url: &str) -> &str {
    let mut rest = agent_url;
    if let Some(i) = rest.find("://") {
        rest = &rest[i + 3..];
    }
    if let Some(i) = rest.find('/') {
        rest = &rest[..i];
    }
    if let Some(i) = rest.find(':') {
        rest = &rest[..i];
    }
    rest
}

/// `host_is_lan`: hostnames pass; dotted IPv4 literals must be loopback or
/// RFC 1918. Everything else, including link-local, is refused.
pub fn host_is_lan(host: &str) -> bool {
    if host.is_empty() {
        return false;
    }
    if !host.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return true;
    }
    let parts: Vec<&str> = host.split('.').collect();
    if parts.len() != 4 {
        return false;
    }
    let mut octets = [0i64; 4];
    for (octet, part) in octets.iter_mut().zip(&parts) {
        match part.parse::<i32>() {
            Ok(value) => *octet = i64::from(value),
            Err(_) => return false,
        }
    }
    let [a, b, c, d] = octets;
    if [a, b, c, d].iter().any(|o| !(0..=255).contains(o)) {
        return false;
    }
    a == 127 || a == 10 || (a == 192 && b == 168) || (a == 172 && (16..=31).contains(&b))
}

/// Same rule as the agent's `local_services.valid_service_name`.
fn valid_local_name(name: &str) -> bool {
    let count = name.chars().count();
    if count == 0 || count > 63 {
        return false;
    }
    name.chars().enumerate().all(|(i, c)| {
        c.is_ascii_lowercase() || c.is_ascii_digit() || (i > 0 && matches!(c, '-' | '_' | '.'))
    })
}

/// `sanitize_local_services`: keep well-formed entries, reduced to the
/// public fields, serialized in the release key order.
fn sanitize_local_services(list: Option<&Value>) -> HResult<Option<String>> {
    let Some(Value::Array(list)) = list else {
        return Ok(None);
    };
    let mut out = Vec::new();
    for entry in list {
        if out.len() >= MAX_LOCAL_SERVICES_PER_NODE {
            break;
        }
        if !entry.is_object() {
            continue;
        }
        let Some(Value::String(name)) = opt(entry, "name")? else {
            continue;
        };
        if !valid_local_name(name) {
            continue;
        }
        let Some(port) = hval::as_int(opt(entry, "port")?).filter(|p| (1..=65535).contains(p))
        else {
            continue;
        };
        let health_path = match opt(entry, "health_path")? {
            Some(Value::String(hp))
                if hp.chars().count() <= 256
                    && hp.starts_with('/')
                    && !hp.contains([' ', '\r', '\n']) =>
            {
                hp.clone()
            }
            _ => "/health".to_owned(),
        };
        let vram = match opt(entry, "vram_mb")? {
            None => 0,
            some => hval::as_int(some)
                .filter(|v| (0..=1_048_576).contains(v))
                .unwrap_or(0),
        };
        let timeout = match opt(entry, "startup_timeout_s")? {
            None => DEFAULT_STARTUP_TIMEOUT_S,
            some => hval::as_int(some)
                .filter(|v| (1..=3600).contains(v))
                .unwrap_or(DEFAULT_STARTUP_TIMEOUT_S),
        };
        let fields: [(&str, Value); 7] = [
            ("name", Value::String(name.clone())),
            (
                "description",
                Value::String(concat_opt(opt(entry, "description")?)),
            ),
            ("program", Value::String(concat_opt(opt(entry, "program")?))),
            ("port", Value::from(port)),
            ("health_path", Value::String(health_path)),
            ("vram_mb", Value::from(vram)),
            ("startup_timeout_s", Value::from(timeout)),
        ];
        let members: Vec<String> = fields
            .iter()
            .map(|(k, v)| format!("{}:{}", Value::String((*k).to_owned()), v))
            .collect();
        out.push(format!("{{{}}}", members.join(",")));
    }
    Ok(Some(format!("[{}]", out.join(","))))
}

fn exec(db: &Connection, sql: &str, values: Vec<Sql>) -> HResult<()> {
    db.execute(sql, params_from_iter(values))?;
    Ok(())
}

fn text(value: impl Into<String>) -> Sql {
    Sql::Text(value.into())
}

pub fn register(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let payload: Value = serde_json::from_str(&req.body)?;
    let node_id = opt(&payload, "node_id")?;
    let hostname = opt(&payload, "hostname")?;
    let (Some(node_id), Some(hostname)) = (node_id, hostname) else {
        return Ok(Reply::json(400, r#"{"error":"node_id+hostname required"}"#));
    };

    let hw_json = opt(&payload, "hardware")?
        .cloned()
        .unwrap_or_else(|| json!({}))
        .to_string();
    let runtime_json = opt(&payload, "runtime")?.map(Value::to_string);
    let agent_url = opt(&payload, "agent_url")?;
    if let Some(url) = agent_url.filter(|v| v.as_str() != Some("")) {
        let u = concat(url);
        if !(u.starts_with("http://") || u.starts_with("https://"))
            || u.chars().count() > 2048
            || u.contains([' ', '\r', '\n'])
        {
            return Ok(Reply::json(
                400,
                r#"{"error":"agent_url must be a plain http(s) URL"}"#,
            ));
        }
        if !host_is_lan(extract_host(&u)) {
            return Ok(Reply::json(
                400,
                r#"{"error":"agent_url host must be a LAN address (private or loopback)"}"#,
            ));
        }
    }

    let db = app.db();
    let now = iso_now(&db)?;
    let auto_restart = match opt(&payload, "auto_restart")? {
        None => Sql::Null,
        Some(Value::Bool(true)) => Sql::Integer(1),
        Some(_) => Sql::Integer(0),
    };
    let local_json = sanitize_local_services(opt(&payload, "local_services")?)?;
    let svram = opt(&payload, "service_vram")?.filter(|v| v.is_array());
    let gusage = opt(&payload, "gpu_usage")?.filter(|v| v.is_array());
    let role = opt(&payload, "role")?
        .cloned()
        .unwrap_or_else(|| json!("worker"));
    exec(
        &db,
        "insert into nodes (node_id, hostname, role, hardware_json, agent_url, registered_at, \
         last_seen_at, runtime_json, auto_restart, agent_version, local_services_json) \
         values (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         on conflict(node_id) do update set \
         hostname=excluded.hostname, role=excluded.role, \
         hardware_json=excluded.hardware_json, agent_url=excluded.agent_url, \
         last_seen_at=excluded.last_seen_at, \
         runtime_json=excluded.runtime_json, \
         auto_restart=coalesce(excluded.auto_restart, nodes.auto_restart), \
         agent_version=coalesce(excluded.agent_version, nodes.agent_version), \
         local_services_json=excluded.local_services_json",
        vec![
            bind(node_id)?,
            bind(hostname)?,
            bind(&role)?,
            text(hw_json),
            bind_opt(agent_url)?,
            text(now.clone()),
            text(now.clone()),
            runtime_json.map_or(Sql::Null, text),
            auto_restart,
            bind_opt(opt(&payload, "agent_version")?)?,
            local_json.map_or(Sql::Null, text),
        ],
    )?;
    let node_key = bind(node_id)?;
    if svram.is_some() || gusage.is_some() {
        exec(
            &db,
            "update nodes set service_vram_json = ?, gpu_usage_json = ? where node_id = ?",
            vec![
                svram.map_or(Sql::Null, |v| text(v.to_string())),
                gusage.map_or(Sql::Null, |v| text(v.to_string())),
                node_key.clone(),
            ],
        )?;
        if let Some(entries) = svram
            && let Err(Internal(error)) = record_measurements(app, &db, &node_key, entries)
        {
            eprintln!(
                "[vram] recording measurements from {} failed: {error}",
                concat(node_id)
            );
        }
    }

    // Catalog ingest: replace-all for this node.
    let models = opt(&payload, "models")?;
    let mut catalog_count = 0usize;
    if let Some(models) = models {
        exec(
            &db,
            "delete from node_models where node_id = ?",
            vec![node_key.clone()],
        )?;
        let Value::Array(models) = models else {
            // The release iterates an empty object without error and then
            // fails on `models.length`; any non-array ends in a 500.
            return Err(Internal("Object has no field 'length'".to_owned()));
        };
        for m in models {
            let mut values = vec![
                node_key.clone(),
                bind(field(m, "alias")?)?,
                bind(field(m, "path")?)?,
                bind(field(m, "size_mb")?)?,
            ];
            for key in [
                "architecture",
                "n_layers",
                "n_heads",
                "n_kv_heads",
                "embedding_length",
                "claimed_context",
                "general_name",
                "source_url",
            ] {
                values.push(bind_opt(opt(m, key)?)?);
            }
            exec(
                &db,
                "insert into node_models (node_id, alias, path, size_mb, \
                 architecture, n_layers, n_heads, n_kv_heads, embedding_length, \
                 claimed_context, general_name, source_url) \
                 values (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                values,
            )?;
        }
        catalog_count = models.len();
    }

    // Unmanaged-process ingest: replace-all, one row per pid with memory
    // summed across GPUs.
    if let Some(unmanaged) = opt(&payload, "unmanaged_processes")? {
        exec(
            &db,
            "delete from node_unmanaged_procs where node_id = ?",
            vec![node_key.clone()],
        )?;
        for u in iterate(unmanaged)? {
            let ports = opt(u, "ports")?.map_or(Sql::Null, |p| text(p.to_string()));
            exec(
                &db,
                "insert into node_unmanaged_procs \
                 (node_id, pid, process_name, vram_mb, gpu_index, \
                  owner_uid, owner_name, ports, cmdline, observed_at) \
                 values (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
                 on conflict(node_id, pid) do update set vram_mb = vram_mb + excluded.vram_mb",
                vec![
                    node_key.clone(),
                    bind(field(u, "pid")?)?,
                    bind(field(u, "process_name")?)?,
                    bind(field(u, "vram_mb")?)?,
                    bind_opt(opt(u, "gpu_index")?)?,
                    bind_opt(opt(u, "owner_uid")?)?,
                    bind_opt(opt(u, "owner_name")?)?,
                    ports,
                    bind_opt(opt(u, "cmdline")?)?,
                    text(now.clone()),
                ],
            )?;
        }
    }

    // Hardware time series, pruned to the retention window.
    let empty = json!({});
    let hw = opt(&payload, "hardware")?.unwrap_or(&empty);
    let sample = |metric: &str, series: Sql, value: &Value| -> HResult<()> {
        exec(
            &db,
            &format!(
                "insert into node_samples (node_id, metric, series, value, sampled_at) \
                 values (?, '{metric}', ?, ?, ?)"
            ),
            vec![node_key.clone(), series, bind(value)?, text(now.clone())],
        )
    };
    if let Some(gpus) = opt(hw, "gpus")? {
        for g in iterate(gpus)? {
            let series = text(concat(field(g, "index")?));
            sample("gpu_free_mb", series.clone(), field(g, "free_mb")?)?;
            if let Some(power) = opt(g, "power_draw_w")? {
                sample("gpu_power_w", series.clone(), power)?;
            }
            if let Some(temp) = opt(g, "temp_c")? {
                sample("gpu_temp_c", series.clone(), temp)?;
            }
        }
    }
    if let Some(ram) = opt(hw, "ram_free_mb")? {
        sample("ram_free_mb", Sql::Null, ram)?;
    }
    if let Some(temp) = opt(hw, "cpu_temp_c")? {
        sample("cpu_temp_c", Sql::Null, temp)?;
    }
    if let Some(disks) = opt(hw, "disks")? {
        for d in iterate(disks)? {
            sample(
                "disk_free_mb",
                bind(field(d, "path")?)?,
                field(d, "free_mb")?,
            )?;
        }
    }
    exec(
        &db,
        "delete from node_samples where node_id = ? and sampled_at < datetime('now', ?)",
        vec![
            node_key,
            text(format!("-{SAMPLE_RETENTION_SECONDS} seconds")),
        ],
    )?;

    let mut out = Map::new();
    out.insert("node_id".into(), node_id.clone());
    out.insert("registered_at".into(), Value::String(now));
    out.insert("welcome".into(), json!("joined the grid"));
    out.insert("catalog_count".into(), json!(catalog_count));
    Ok(Reply::value(200, &Value::Object(out)))
}

/// `for (x in v)` over an inventory list. Arrays iterate; an empty object
/// iterates nothing; other shapes are not produced by any agent and are
/// treated as handler errors.
fn iterate(value: &Value) -> HResult<Box<dyn Iterator<Item = &Value> + '_>> {
    match value {
        Value::Array(items) => Ok(Box::new(items.iter())),
        Value::Object(map) if map.is_empty() => Ok(Box::new(std::iter::empty())),
        _ => Err(Internal("cannot iterate inventory value".to_owned())),
    }
}

/// `record_measurements` / `record_profile_vram`: keep the largest measured
/// VRAM per profile fingerprint and GPU set. The release also refreshes
/// `est_mb` from the GGUF estimate; that belongs to the placement slice.
fn record_measurements(app: &App, db: &Connection, node_key: &Sql, entries: &Value) -> HResult<()> {
    for e in iterate(entries)? {
        if opt(e, "state")?.and_then(Value::as_str) != Some("running") {
            continue;
        }
        let total = hval::to_i64(opt(e, "vram_total_mb")?.unwrap_or(&json!(0)))?;
        if total <= 0 {
            continue;
        }
        if hval::to_i64(opt(e, "uptime_s")?.unwrap_or(&json!(0)))? < app.config.measure_min_uptime_s
        {
            continue;
        }
        let profile = concat_opt(opt(e, "profile")?);
        let (key, fp) = if profile.starts_with("shared:") {
            let mut parts = Vec::new();
            if let Some(members) = opt(e, "members")? {
                for m in iterate(members)? {
                    parts.push(format!(
                        "{}={}",
                        concat(field(m, "profile")?),
                        concat(field(m, "fp")?)
                    ));
                }
            }
            if parts.is_empty() {
                continue;
            }
            parts.sort();
            let key = format!("{profile}|{}", parts.join(","));
            (key.clone(), key)
        } else {
            (profile, concat_opt(opt(e, "profile_fp")?))
        };
        if fp.is_empty() {
            continue;
        }
        let gpus_json = opt(e, "gpus")?
            .cloned()
            .unwrap_or_else(|| json!([]))
            .to_string();
        let vram_json = opt(e, "vram_mb")?
            .cloned()
            .unwrap_or_else(|| json!({}))
            .to_string();
        let existing: Option<(String, Option<String>, i64)> = db
            .query_row(
                "select fp, gpus_json, total_mb from profile_vram where key = ?",
                [&key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .ok();
        if let Some((old_fp, old_gpus, old_total)) = existing
            && old_fp == fp
            && old_gpus.as_deref() == Some(gpus_json.as_str())
            && old_total >= total
        {
            continue;
        }
        exec(
            db,
            "insert into profile_vram (key, fp, node_id, gpus_json, vram_json, total_mb, measured_at) \
             values (?, ?, ?, ?, ?, ?, datetime('now')) on conflict(key) do update set \
             fp = excluded.fp, node_id = excluded.node_id, gpus_json = excluded.gpus_json, \
             vram_json = excluded.vram_json, total_mb = excluded.total_mb, \
             measured_at = excluded.measured_at",
            vec![
                text(key),
                text(fp),
                node_key.clone(),
                text(gpus_json),
                text(vram_json),
                Sql::Integer(total),
            ],
        )?;
    }
    Ok(())
}

fn parse_opt(text: Option<String>) -> Option<Value> {
    text.and_then(|t| serde_json::from_str(&t).ok())
}

fn as_number(value: &Value) -> HResult<f64> {
    value
        .as_f64()
        .ok_or_else(|| Internal("arithmetic on a non-number".to_owned()))
}

fn number(value: f64, integral: bool) -> Value {
    if integral {
        Value::from(value as i64)
    } else {
        serde_json::Number::from_f64(value).map_or(Value::Null, Value::Number)
    }
}

/// `gpus_with_usage`: per-GPU view with measured per-service usage.
fn gpus_with_usage(gpus: &Value, gusage: Option<&Value>, svram: Option<&Value>) -> HResult<Value> {
    let mut out = Vec::new();
    let empty = json!([]);
    for g in iterate(gpus)? {
        let used = match opt(g, "used_mb")? {
            Some(used) => used.clone(),
            None => {
                let total = field(g, "total_mb")?;
                let free = field(g, "free_mb")?;
                let integral = total.is_i64() && free.is_i64();
                number(as_number(total)? - as_number(free)?, integral)
            }
        };
        let mut services = Vec::new();
        let mut services_mb: i64 = 0;
        for e in iterate(svram.unwrap_or(&empty))? {
            // The release evaluates `"" + g.index` per service entry only.
            let mb = match opt(e, "vram_mb")? {
                Some(map) => opt(map, &concat(field(g, "index")?))?,
                None => None,
            };
            let Some(mb) = mb else { continue };
            let mb = hval::to_i64(mb)?;
            if mb <= 0 {
                continue;
            }
            let mut svc = Map::new();
            svc.insert("id".into(), field(e, "id")?.clone());
            svc.insert("profile".into(), field(e, "profile")?.clone());
            svc.insert("port".into(), field(e, "port")?.clone());
            svc.insert("mb".into(), json!(mb));
            svc.insert(
                "state".into(),
                opt(e, "state")?.cloned().unwrap_or(Value::Null),
            );
            services.push(Value::Object(svc));
            services_mb += mb;
        }
        let used_number = as_number(&used)?;
        let other = (used_number - services_mb as f64).max(0.0);
        let mut g = g.clone();
        let map = g
            .as_object_mut()
            .ok_or_else(|| Internal("gpu entry is not an object".to_owned()))?;
        map.insert("used_mb".into(), used.clone());
        if gusage.is_some() {
            map.insert("services".into(), Value::Array(services));
            map.insert("services_mb".into(), json!(services_mb));
            map.insert("other_mb".into(), number(other, used.is_i64()));
        }
        out.push(g);
    }
    Ok(Value::Array(out))
}

pub fn list_nodes(app: &Arc<App>) -> HResult<Reply> {
    let db = app.db();
    let mut statement = db.prepare(
        "select node_id, hostname, role, hardware_json, agent_url, \
         registered_at, last_seen_at, state, runtime_json, auto_restart, agent_version, \
         local_services_json, service_vram_json, gpu_usage_json \
         from nodes order by registered_at desc",
    )?;
    let rows: Vec<Vec<Sql>> = statement
        .query_map([], |row| (0..14).map(|i| row.get::<_, Sql>(i)).collect())?
        .collect::<Result<_, _>>()?;
    let mut out = Vec::new();
    for row in rows {
        let cell = |i: usize| hval::from_sql(row[i].clone());
        let as_text = |i: usize| match &row[i] {
            Sql::Text(t) => Some(t.clone()),
            _ => None,
        };
        let mut hardware: Value = serde_json::from_str(
            as_text(3)
                .as_deref()
                .ok_or_else(|| Internal("hardware_json".into()))?,
        )?;
        let svram = parse_opt(as_text(12));
        let gusage = parse_opt(as_text(13));
        if let Some(gpus) = opt(&hardware, "gpus")?.cloned() {
            let view = gpus_with_usage(&gpus, gusage.as_ref(), svram.as_ref())?;
            hardware
                .as_object_mut()
                .expect("opt() succeeded on an object")
                .insert("gpus".into(), view);
        }
        let runtime = parse_opt(as_text(8)).unwrap_or(Value::Null);
        let local_services = match as_text(11) {
            Some(t) => serde_json::from_str(&t).unwrap_or_else(|_| json!([])),
            None => json!([]),
        };
        let state = match cell(7) {
            Value::Null => json!("active"),
            other => other,
        };
        let auto_restart = match &row[9] {
            Sql::Null => Value::Null,
            Sql::Integer(i) => Value::Bool(*i == 1),
            Sql::Real(r) => Value::Bool(*r == 1.0),
            _ => Value::Bool(false),
        };
        let mut node = Map::new();
        node.insert("node_id".into(), cell(0));
        node.insert("hostname".into(), cell(1));
        node.insert("role".into(), cell(2));
        node.insert("hardware".into(), hardware);
        node.insert("agent_url".into(), cell(4));
        node.insert("registered_at".into(), cell(5));
        node.insert("last_seen_at".into(), cell(6));
        node.insert("state".into(), state);
        node.insert("runtime".into(), runtime);
        node.insert("auto_restart".into(), auto_restart);
        node.insert("agent_version".into(), cell(10));
        node.insert("local_services".into(), local_services);
        out.push(Value::Object(node));
    }
    Ok(Reply::value(200, &Value::Array(out)))
}

pub fn patch_node(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let node_id = &req.path["/api/nodes/".len()..];
    if node_id.is_empty() {
        return Ok(Reply::json(400, r#"{"error":"node_id required"}"#));
    }
    let Ok(payload) = serde_json::from_str::<Value>(&req.body) else {
        return Ok(Reply::json(400, r#"{"error":"bad json"}"#));
    };
    let state = opt(&payload, "state")?.and_then(Value::as_str);
    let Some(state) = state.filter(|s| matches!(*s, "active" | "disabled" | "draining")) else {
        return Ok(Reply::value(
            400,
            &json!({"error": "state must be one of: active, disabled, draining"}),
        ));
    };
    let db = app.db();
    let exists = db
        .prepare("select node_id from nodes where node_id = ?")?
        .exists([node_id])?;
    if !exists {
        return Ok(Reply::value(
            404,
            &json!({"error": format!("no such node: {node_id}")}),
        ));
    }
    db.execute(
        "update nodes set state = ? where node_id = ?",
        [state, node_id],
    )?;
    Ok(Reply::value(
        200,
        &json!({"node_id": node_id, "state": state}),
    ))
}

/// `node_is_live`: heartbeating within the stale window, operator state
/// `active`, and an agent URL. Placement (a later slice) gates on this;
/// `GET /services` and `/resolve` use `list_all_agents`, which ignores the
/// operator state.
pub fn node_is_live(db: &Connection, stale_seconds: i64, node_id: &str) -> HResult<bool> {
    Ok(db
        .prepare(
            "select node_id from nodes where node_id = ? and agent_url is not null \
             and state = 'active' and last_seen_at > datetime('now', ?)",
        )?
        .exists((node_id, format!("-{stale_seconds} seconds")))?)
}

/// `list_all_agents`: `(node_id, agent_url)` for every node seen within the
/// stale window, in table scan order.
pub fn list_all_agents(db: &Connection, stale_seconds: i64) -> HResult<Vec<(Value, String)>> {
    let mut statement = db.prepare(
        "select node_id, agent_url from nodes \
         where agent_url is not null \
         and last_seen_at > datetime('now', ?)",
    )?;
    let rows = statement
        .query_map([format!("-{stale_seconds} seconds")], |row| {
            Ok((
                hval::from_sql(row.get::<_, Sql>(0)?),
                hval::from_sql(row.get::<_, Sql>(1)?),
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows
        .into_iter()
        .map(|(node, url)| (node, concat(&url)))
        .collect())
}

/// `lookup_agent`: the registered agent URL, or `None`.
pub fn lookup_agent(db: &Connection, node_key: &Sql) -> HResult<Option<String>> {
    let url: Option<Sql> = db
        .query_row(
            "select agent_url from nodes where node_id = ?",
            [node_key],
            |r| r.get(0),
        )
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other),
        })?;
    Ok(match url {
        None | Some(Sql::Null) => None,
        Some(value) => Some(concat(&hval::from_sql(value))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lan_rules_match_release() {
        for host in [
            "127.0.0.1",
            "10.1.2.3",
            "192.168.8.154",
            "172.16.0.1",
            "172.31.255.255",
            "merlin",
            "[::1]",
            "my-host.lan",
        ] {
            assert!(host_is_lan(host), "{host}");
        }
        for host in [
            "",
            "8.8.8.8",
            "169.254.169.254",
            "172.32.0.1",
            "172.15.0.1",
            "192.169.0.1",
            "10.0.0",
            "10..0.1",
            "256.0.0.1",
            "1.2.3.4.5",
        ] {
            assert!(!host_is_lan(host), "{host}");
        }
        assert_eq!(extract_host("http://10.0.0.20:8766"), "10.0.0.20");
        assert_eq!(extract_host("http://localhost:8766/x"), "localhost");
        assert_eq!(extract_host("https://h"), "h");
        assert_eq!(extract_host("http://u@8.8.8.8:1"), "u@8.8.8.8");
    }

    #[test]
    fn local_service_sanitizing() {
        let input = json!([
            {"name": "ok", "port": 9000, "description": 5, "program": true, "vram_mb": 1.0},
            {"name": "Bad", "port": 9000},
            {"name": "x", "port": 0},
            {"name": "y", "port": 70000},
            {"name": "z", "port": 1.0},
            7,
            {"name": "hp", "port": 1, "health_path": "/a b", "startup_timeout_s": 0},
            {"name": "hp2", "port": 1, "health_path": "/ready", "vram_mb": 2048, "startup_timeout_s": 3600}
        ]);
        let stored = sanitize_local_services(Some(&input)).unwrap().unwrap();
        assert_eq!(
            stored,
            concat!(
                r#"[{"name":"ok","description":"5","program":"true","port":9000,"health_path":"/health","vram_mb":0,"startup_timeout_s":60},"#,
                r#"{"name":"hp","description":"","program":"","port":1,"health_path":"/health","vram_mb":0,"startup_timeout_s":60},"#,
                r#"{"name":"hp2","description":"","program":"","port":1,"health_path":"/ready","vram_mb":2048,"startup_timeout_s":3600}]"#
            )
        );
        assert_eq!(sanitize_local_services(Some(&json!({}))).unwrap(), None);
        assert_eq!(sanitize_local_services(None).unwrap(), None);
        assert!(valid_local_name("a.b-c_d"));
        assert!(!valid_local_name("-a"));
        assert!(!valid_local_name(&"a".repeat(64)));
    }
}
