//! Node registry: `POST /register`, `GET /nodes`, `PATCH /api/nodes/{id}`,
//! `GET /healthz` and the staleness rule, following v0.9.7 `cp/cp.hml`
//! (`handle_register`, `handle_list_nodes`, `handle_patch_node`,
//! `handle_health`, `node_is_live`, `list_all_agents`).
//!
//! Statements run in the release order without an enclosing transaction,
//! so a payload that fails halfway leaves the same partial state and the
//! same 500 as the release. Hardware is the exception (fixed release
//! defect C81, #19): a sample the CP cannot read is skipped, not a 500, and
//! `GET /nodes` leaves out a GPU entry it cannot build instead of failing
//! the whole listing.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use rusqlite::types::Value as Sql;
use rusqlite::{Connection, params_from_iter};
use serde_json::{Map, Value, json};

use crate::App;
use crate::config::VERSION;
use crate::db::iso_now;
use crate::http::{Reply, Req};
use crate::hval::{self, HResult, Internal, bind, bind_opt, concat, concat_opt, opt, req as field};

const SAMPLE_RETENTION_SECONDS: i64 = 3600;
const MAX_LOCAL_SERVICES_PER_NODE: usize = 256;
/// `AUTOSPAWN_READY_TIMEOUT_SECONDS`, the default local startup timeout.
const DEFAULT_STARTUP_TIMEOUT_S: i64 = 60;

pub fn health() -> Reply {
    Reply::value(200, &json!({"status": "ok", "version": VERSION}))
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
    if rest.starts_with('[') {
        return match rest.find(']') {
            Some(i) => &rest[..=i],
            None => rest,
        };
    }
    if let Some(i) = rest.find(':') {
        rest = &rest[..i];
    }
    rest
}

/// `host_is_lan`: hostnames pass; IP literals must be LAN by [`ip_is_lan`].
///
/// Safety deviation (rust-agent/DEVIATIONS.md C52): the release treats
/// any host with a character outside `[0-9.]` as a hostname, so IPv6
/// literals (`[2001:4860:4860::8888]`, `::ffff:8.8.8.8`) and the numeric
/// forms `inet_aton`/`getaddrinfo` accept (`0x08080808`, `010.0.0.1` =
/// 8.0.0.1, `134744072`) passed and later received the bearer. Here:
///
/// - an IPv6 literal (bare, bracketed, optionally with a `%zone`) is
///   judged by its address;
/// - a host made only of digits and dots must be four parts, each read the
///   way `inet_aton` reads it (a leading `0` means octal), and the
///   resulting address must be LAN;
/// - any other host `inet_aton` would accept as a number (hex parts, fewer
///   than four parts) is refused outright;
/// - anything else is a DNS name and passes, as in the release.
///   [`crate::client`] checks the address it resolves to before connecting.
pub fn host_is_lan(host: &str) -> bool {
    if host.is_empty() {
        return false;
    }
    if let Some(v6) = ipv6_literal(host) {
        return ip_is_lan(IpAddr::V6(v6));
    }
    if host.chars().all(|c| c.is_ascii_digit() || c == '.') {
        // The release's dotted-quad case, read with inet_aton's radix rules.
        return host.split('.').count() == 4
            && inet_aton(host).is_some_and(|v4| ip_is_lan(IpAddr::V4(v4)));
    }
    // Hex or short numeric forms: never how an agent URL is written.
    inet_aton(host).is_none()
}

/// The LAN set shared by registration and the connect-time check:
/// IPv4 127/8, 10/8, 192.168/16, 172.16/12; IPv6 `::1`, `fc00::/7`,
/// `fe80::/10`; IPv4-mapped and IPv4-compatible IPv6 judged as their IPv4.
pub fn ip_is_lan(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            a == 127 || a == 10 || (a == 192 && b == 168) || (a == 172 && (16..=31).contains(&b))
        }
        IpAddr::V6(v6) => {
            if v6 == Ipv6Addr::LOCALHOST {
                return true;
            }
            // `to_ipv4` covers both `::ffff:a.b.c.d` and `::a.b.c.d`.
            if let Some(v4) = v6.to_ipv4() {
                return ip_is_lan(IpAddr::V4(v4));
            }
            let first = v6.segments()[0];
            (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
        }
    }
}

/// `host` as an IPv6 literal: bare or in brackets, with an optional
/// `%zone` suffix.
fn ipv6_literal(host: &str) -> Option<Ipv6Addr> {
    let inner = match host.strip_prefix('[') {
        Some(rest) => rest.strip_suffix(']')?,
        None => host,
    };
    let address = inner.split_once('%').map_or(inner, |(address, _)| address);
    address.parse().ok()
}

/// glibc `inet_aton`: one to four `.`-separated parts, each decimal, octal
/// (leading `0`) or hex (`0x`); the last part fills the remaining bytes.
pub fn inet_aton(text: &str) -> Option<Ipv4Addr> {
    let parts: Vec<&str> = text.split('.').collect();
    if parts.len() > 4 {
        return None;
    }
    let mut values = Vec::with_capacity(parts.len());
    for part in &parts {
        values.push(inet_aton_part(part)?);
    }
    let (last, leading) = values.split_last()?;
    if leading.iter().any(|v| *v > 0xff) {
        return None;
    }
    let width = 8 * (4 - leading.len() as u32);
    if width < 32 && *last >> width != 0 {
        return None;
    }
    let mut value = *last;
    for (i, byte) in leading.iter().enumerate() {
        value |= byte << (24 - 8 * i as u32);
    }
    u32::try_from(value).ok().map(Ipv4Addr::from)
}

fn inet_aton_part(part: &str) -> Option<u64> {
    if !part.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let (digits, radix) =
        if let Some(hex) = part.strip_prefix("0x").or_else(|| part.strip_prefix("0X")) {
            (hex, 16)
        } else if part.len() > 1 && part.starts_with('0') {
            (&part[1..], 8)
        } else {
            (part, 10)
        };
    if digits.is_empty() {
        // glibc reads a bare `0x` as 0.
        return Some(0);
    }
    let mut value = 0u64;
    for c in digits.chars() {
        value = value
            .checked_mul(radix)?
            .checked_add(u64::from(c.to_digit(radix as u32)?))?;
        if value > u64::from(u32::MAX) {
            return None;
        }
    }
    Some(value)
}

/// Same rule as the agent's `local_services.valid_service_name`.
pub fn valid_local_name(name: &str) -> bool {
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
        // Safety deviation (rust-cp difference 34): the release LAN-checks
        // `extract_host`, which keeps userinfo and splits only on `/` and
        // `:`, while the client connects to the host after the last `@`
        // of the authority that ends at `/`, `?` or `#`. So
        // `http://x@8.8.8.8:8766` or `http://8.8.8.8#@10.0.0.1` passed as a
        // "hostname" and then got the bearer. Refuse userinfo (as the Rust
        // agent does for peer URLs) and LAN-check the connected host too.
        let (connected, userinfo) = crate::client::connect_host(&u);
        if userinfo {
            return Ok(Reply::json(
                400,
                r#"{"error":"agent_url must not contain userinfo"}"#,
            ));
        }
        if !host_is_lan(extract_host(&u)) || connected.is_some_and(|host| !host_is_lan(&host)) {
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
            && let Err(Internal(error)) = crate::profile_vram::record_measurements(
                &db,
                app.config.measure_min_uptime_s,
                node_id,
                entries,
            )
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
        for m in iterate(models)? {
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
        // `models.length` after the walk: an object has no such field (the
        // walk over its values has already inserted them); an empty string
        // walks nothing and has length 0.
        catalog_count = match models {
            Value::Array(items) => items.len(),
            Value::String(text) => text.chars().count(),
            _ => return Err(Internal("Object has no field 'length'".to_owned())),
        };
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

    // Hardware time series, pruned to the retention window. Fixed release
    // defect C81 (#19): v0.9.7 throws on a sample it cannot read (a GPU
    // entry without `index` or `free_mb`, a disk without `path`, a value
    // that is an array, an object or null, a list it cannot walk, a
    // `hardware` that is not an object) after the node row and its
    // `hardware_json` are written, so the heartbeat answers 500 and every
    // later `GET /nodes` fails. Here each unreadable sample is skipped.
    let sample = |metric: &str, series: Sql, value: Sql| -> HResult<()> {
        exec(
            &db,
            &format!(
                "insert into node_samples (node_id, metric, series, value, sampled_at) \
                 values (?, '{metric}', ?, ?, ?)"
            ),
            vec![node_key.clone(), series, value, text(now.clone())],
        )
    };
    for (metric, series, value) in hardware_samples(opt(&payload, "hardware")?) {
        sample(metric, series, value)?;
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

/// `for (x in v)` over an inventory list, as the release runtime walks it:
/// arrays yield their elements, objects their values (in stored key order,
/// see rust-cp difference 2), strings their characters (so any property
/// access on the first one throws; an empty string walks nothing), and
/// every other type throws.
fn iterate(value: &Value) -> HResult<Box<dyn Iterator<Item = &Value> + '_>> {
    match value {
        Value::Array(items) => Ok(Box::new(items.iter())),
        Value::Object(map) => Ok(Box::new(map.values())),
        Value::String(text) if text.is_empty() => Ok(Box::new(std::iter::empty())),
        Value::String(_) => Err(Internal(
            "Property access requires object (from type rune)".to_owned(),
        )),
        _ => Err(Internal(
            "for-in requires array, object, or string".to_owned(),
        )),
    }
}

/// The hardware time-series samples of one heartbeat, as
/// `(metric, series, value)` in the release's insert order (per GPU
/// `gpu_free_mb`, `gpu_power_w`, `gpu_temp_c`; then `ram_free_mb`,
/// `cpu_temp_c`, per disk `disk_free_mb`). Fixed release defect C81 (#19):
/// where v0.9.7 throws, the sample is skipped and the rest kept. A GPU
/// needs `index` and a storable `free_mb`, a disk `path` and `free_mb`; an
/// optional value (`power_draw_w`, `temp_c`, `ram_free_mb`, `cpu_temp_c`)
/// that cannot be stored is left out alone. A list that cannot be walked,
/// or a `hardware` that is not an object, yields nothing. Readable values
/// are stored exactly as the release stores them.
fn hardware_samples(hardware: Option<&Value>) -> Vec<(&'static str, Sql, Sql)> {
    fn entries(list: Option<&Value>) -> Vec<&Value> {
        list.and_then(|l| iterate(l).ok())
            .map(|it| it.collect())
            .unwrap_or_default()
    }
    // A value the release binds into the `not null` value column.
    let value = |v: Option<&Value>| match v.map(bind) {
        Some(Ok(Sql::Null)) | Some(Err(_)) | None => None,
        Some(Ok(sql)) => Some(sql),
    };
    let mut out = Vec::new();
    let Some(Value::Object(hw)) = hardware else {
        return out;
    };
    let get = |key: &str| hw.get(key).filter(|v| !v.is_null());
    for g in entries(get("gpus")) {
        let (Ok(index), Ok(free)) = (field(g, "index"), field(g, "free_mb")) else {
            continue;
        };
        let Some(free) = value(Some(free)) else {
            continue;
        };
        let series = text(concat(index));
        out.push(("gpu_free_mb", series.clone(), free));
        for (metric, key) in [("gpu_power_w", "power_draw_w"), ("gpu_temp_c", "temp_c")] {
            if let Some(v) = value(opt(g, key).ok().flatten()) {
                out.push((metric, series.clone(), v));
            }
        }
    }
    for (metric, key) in [("ram_free_mb", "ram_free_mb"), ("cpu_temp_c", "cpu_temp_c")] {
        if let Some(v) = value(get(key)) {
            out.push((metric, Sql::Null, v));
        }
    }
    for d in entries(get("disks")) {
        let (Ok(path), Ok(free)) = (field(d, "path"), field(d, "free_mb")) else {
            continue;
        };
        if let (Ok(series), Some(free)) = (bind(path), value(Some(free))) {
            out.push(("disk_free_mb", series, free));
        }
    }
    out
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
///
/// Fixed release defect C81 (#19): v0.9.7 throws (and `GET /nodes` answers
/// 500 for the whole fleet) on one entry it cannot read. Here a GPU entry
/// whose own view cannot be built (not an object; no `used_mb` and a
/// missing or non-numeric `total_mb`/`free_mb`; a non-numeric `used_mb`)
/// is left out of its node's list, a `gpus` that cannot be walked is an
/// empty list, a `service_vram` entry that cannot be read (not an object, a
/// `vram_mb` that is not an object, a value `i32()` refuses, no `id`,
/// `profile` or `port`) is not attributed to the GPU, and a GPU without
/// `index` has no services attributed to it. Every entry v0.9.7 can build
/// is built exactly as it builds it.
fn gpus_with_usage(gpus: &Value, gusage: Option<&Value>, svram: Option<&Value>) -> Value {
    let entries: Vec<&Value> = iterate(gpus).map(|it| it.collect()).unwrap_or_default();
    let services: Vec<&Value> = svram
        .and_then(|s| iterate(s).ok())
        .map(|it| it.collect())
        .unwrap_or_default();
    Value::Array(
        entries
            .into_iter()
            .filter_map(|g| gpu_view(g, gusage.is_some(), &services).ok())
            .collect(),
    )
}

/// One GPU entry of `gpus_with_usage`; an error leaves the entry out.
fn gpu_view(g: &Value, with_usage: bool, svram: &[&Value]) -> HResult<Value> {
    let used = match opt(g, "used_mb")? {
        Some(used) => used.clone(),
        None => {
            let total = field(g, "total_mb")?;
            let free = field(g, "free_mb")?;
            let integral = total.is_i64() && free.is_i64();
            number(as_number(total)? - as_number(free)?, integral)
        }
    };
    let used_number = as_number(&used)?;
    // The release evaluates `"" + g.index` per service entry only, so a
    // GPU without `index` and no per-GPU service usage is listed as is.
    let key = field(g, "index").ok().map(concat);
    let mut services = Vec::new();
    let mut services_mb: i64 = 0;
    for e in svram {
        let Ok(Some(svc)) = service_on_gpu(e, key.as_deref()) else {
            continue;
        };
        services_mb += svc.1;
        services.push(svc.0);
    }
    let other = (used_number - services_mb as f64).max(0.0);
    let mut g = g.clone();
    let map = g
        .as_object_mut()
        .ok_or_else(|| Internal("gpu entry is not an object".to_owned()))?;
    map.insert("used_mb".into(), used.clone());
    if with_usage {
        map.insert("services".into(), Value::Array(services));
        map.insert("services_mb".into(), json!(services_mb));
        map.insert("other_mb".into(), number(other, used.is_i64()));
    }
    Ok(g)
}

/// A `service_vram` entry's share of the GPU whose `index` spells `key`:
/// `None` when it holds nothing there (as in the release), an error when
/// the entry cannot be read (the release throws; here it is skipped).
fn service_on_gpu(e: &Value, key: Option<&str>) -> HResult<Option<(Value, i64)>> {
    let mb = match opt(e, "vram_mb")? {
        Some(map) => {
            let key = key.ok_or_else(|| Internal("gpu entry has no index".to_owned()))?;
            opt(map, key)?
        }
        None => None,
    };
    let Some(mb) = mb else { return Ok(None) };
    let mb = hval::to_i64(mb)?;
    if mb <= 0 {
        return Ok(None);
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
    Ok(Some((Value::Object(svc), mb)))
}

/// The CP's heartbeat liveness rule as a SQL expression over `nodes`: a
/// heartbeat within the stale window, bound as `?` to
/// [`stale_window`]`(stale_node_seconds)`. The SSE snapshot's `up` and
/// `GET /nodes`' `up` (C95, #20) both use it; true or false/NULL.
pub const HEARTBEAT_LIVE_SQL: &str = "last_seen_at > datetime('now', ?)";

/// The `datetime('now', ?)` modifier for [`HEARTBEAT_LIVE_SQL`].
pub fn stale_window(stale_seconds: i64) -> String {
    format!("-{stale_seconds} seconds")
}

/// `GET /nodes` (and MCP `list_nodes`). C95 (#20): each node also carries
/// `up`, whether its heartbeat is within the stale window
/// ([`HEARTBEAT_LIVE_SQL`]), next to the administrative `state`, which is
/// unchanged; v0.9.7 lists a node that stopped heartbeating long ago as
/// plain `"active"`.
pub fn list_nodes(app: &Arc<App>) -> HResult<Reply> {
    let db = app.db();
    let mut statement = db.prepare(&format!(
        "select node_id, hostname, role, hardware_json, agent_url, \
         registered_at, last_seen_at, state, runtime_json, auto_restart, agent_version, \
         local_services_json, service_vram_json, gpu_usage_json, \
         ({HEARTBEAT_LIVE_SQL}) as up \
         from nodes order by registered_at desc"
    ))?;
    let rows: Vec<Vec<Sql>> = statement
        .query_map([stale_window(app.config.stale_node_seconds)], |row| {
            (0..15).map(|i| row.get::<_, Sql>(i)).collect()
        })?
        .collect::<Result<_, _>>()?;
    let mut reservations_by_node = crate::reservations::active_by_node(&db)?;
    let mut out = Vec::new();
    for row in rows {
        let cell = |i: usize| hval::from_sql(row[i].clone());
        let as_text = |i: usize| match &row[i] {
            Sql::Text(t) => Some(t.clone()),
            _ => None,
        };
        // C81 (#19): a stored `hardware_json` that is not JSON is listed as
        // `{}` (what a node that reports no hardware stores), and one that
        // is not an object as stored; v0.9.7 answers 500 for the fleet.
        let mut hardware: Value = parse_opt(as_text(3)).unwrap_or_else(|| json!({}));
        let svram = parse_opt(as_text(12));
        let gusage = parse_opt(as_text(13));
        if let Value::Object(map) = &mut hardware
            && let Some(gpus) = map.get("gpus").filter(|g| !g.is_null())
        {
            let view = gpus_with_usage(gpus, gusage.as_ref(), svram.as_ref());
            map.insert("gpus".into(), view);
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
        let node_id_val = cell(0);
        let node_id_key = concat(&node_id_val);
        let node_reservations: Vec<Value> = reservations_by_node
            .remove(&node_id_key)
            .unwrap_or_default()
            .into_iter()
            .map(|r| r.to_json())
            .collect();
        let mut node = Map::new();
        node.insert("node_id".into(), node_id_val);
        node.insert("hostname".into(), cell(1));
        node.insert("role".into(), cell(2));
        node.insert("hardware".into(), hardware);
        node.insert("agent_url".into(), cell(4));
        node.insert("registered_at".into(), cell(5));
        node.insert("last_seen_at".into(), cell(6));
        node.insert("state".into(), state);
        node.insert("up".into(), Value::Bool(matches!(row[14], Sql::Integer(1))));
        node.insert("runtime".into(), runtime);
        node.insert("auto_restart".into(), auto_restart);
        node.insert("agent_version".into(), cell(10));
        node.insert("local_services".into(), local_services);
        node.insert("reservations".into(), Value::Array(node_reservations));
        out.push(Value::Object(node));
    }
    Ok(Reply::value(200, &Value::Array(out)))
}

pub fn patch_node(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    // The query is not part of the id (C79, #21).
    let node_id = req
        .route_path()
        .get("/api/nodes/".len()..)
        .unwrap_or_default();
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

/// `DELETE /api/nodes/{node_id}` (optional `?force=true`): remove a stale or
/// disabled node and its cached fleet tables from CP. Refuses with 409 if the
/// node is currently live (`up`) unless `force=true` is passed.
pub fn delete_node(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let node_id = req
        .route_path()
        .get("/api/nodes/".len()..)
        .unwrap_or_default();
    if node_id.is_empty() {
        return Ok(Reply::json(400, r#"{"error":"node_id required"}"#));
    }
    let force = req
        .query()
        .trim_start_matches('?')
        .split('&')
        .any(|pair| matches!(pair, "force=true" | "force=1"));
    let db = app.db();
    let row: Option<(String, i64)> = db
        .query_row(
            &format!("select state, ({HEARTBEAT_LIVE_SQL}) as up from nodes where node_id = ?"),
            (stale_window(app.config.stale_node_seconds), node_id),
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?
                        .unwrap_or_else(|| "active".into()),
                    r.get(1)?,
                ))
            },
        )
        .ok();
    let Some((_state, up)) = row else {
        return Ok(Reply::value(
            404,
            &json!({"error": format!("no such node: {node_id}")}),
        ));
    };
    if up == 1 && !force {
        return Ok(Reply::value(
            409,
            &json!({
                "error": format!(
                    "node {node_id} is currently live; stop its agent or pass ?force=true"
                )
            }),
        ));
    }
    db.execute_batch("begin immediate")?;
    let tx_res = (|| -> HResult<()> {
        for sql in [
            "delete from node_models where node_id = ?",
            "delete from node_services_cache where node_id = ?",
            "delete from node_samples where node_id = ?",
            "delete from node_unmanaged_procs where node_id = ?",
            "delete from node_reservations where node_id = ?",
            "delete from nodes where node_id = ?",
        ] {
            db.execute(sql, [node_id])?;
        }
        Ok(())
    })();
    if let Err(err) = tx_res {
        let _ = db.execute_batch("rollback");
        return Err(err);
    }
    db.execute_batch("commit")?;
    app.target_cache.clear();
    Ok(Reply::value(
        200,
        &json!({"deleted": node_id, "node_id": node_id}),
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

/// Node ids by the query's `where` clause, in `GET /nodes` order (newest
/// registration first).
fn node_ids_where(db: &Connection, stale_seconds: i64, clause: &str) -> HResult<Vec<Value>> {
    let mut statement = db.prepare(&format!(
        "select node_id from nodes where {clause} order by registered_at desc"
    ))?;
    let rows = statement
        .query_map([format!("-{stale_seconds} seconds")], |row| {
            Ok(hval::from_sql(row.get::<_, Sql>(0)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// The nodes a spawn may name: those [`node_is_live`] accepts (an agent
/// URL, operator state `active`, a heartbeat within the stale window).
pub fn spawn_target_ids(db: &Connection, stale_seconds: i64) -> HResult<Vec<Value>> {
    node_ids_where(
        db,
        stale_seconds,
        "agent_url is not null and state = 'active' and last_seen_at > datetime('now', ?)",
    )
}

/// The nodes a model pull or copy may target: those `hf::pull_target`
/// accepts (an agent URL, a heartbeat within the stale window, not
/// `disabled`; draining only stops new spawns).
pub fn pull_target_ids(db: &Connection, stale_seconds: i64) -> HResult<Vec<Value>> {
    node_ids_where(
        db,
        stale_seconds,
        "agent_url is not null and last_seen_at > datetime('now', ?) \
         and (state is null or state != 'disabled')",
    )
}

/// `GET /ui/targets` (C91, #61; not in v0.9.7):
/// `{"spawn": [...], "pull": [...]}`, the node ids the CP accepts as a
/// spawn target ([`spawn_target_ids`]) and as a pull or copy target
/// ([`pull_target_ids`]). The dashboard's node pickers offer only these
/// (spawn form, deploy, bench: `spawn`; HF pull, copy-to: `pull`), where
/// v0.9.7 offers stale, disabled and URL-less nodes too. `GET /nodes` is
/// unchanged and still lists every node.
pub fn ui_targets(app: &Arc<App>) -> HResult<Reply> {
    let db = app.db();
    let stale = app.config.stale_node_seconds;
    let body = json!({
        "spawn": spawn_target_ids(&db, stale)?,
        "pull": pull_target_ids(&db, stale)?,
    });
    Ok(Reply::value(200, &body))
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

    /// Review r31 L-userinfo (rust-cp difference 34).
    #[test]
    fn register_refuses_userinfo_and_checks_the_connected_host() {
        // The release's string check passes these as "hostnames".
        for url in [
            "http://x@8.8.8.8:8766",
            "http://user:pw@8.8.8.8",
            "http://10.0.0.1@8.8.8.8",
            "http://x@8.8.8.8:bad",
            "http://8.8.8.8#@10.0.0.1",
            "http://8.8.8.8?x",
        ] {
            assert!(host_is_lan(extract_host(url)), "{url}");
        }
        assert_eq!(
            crate::client::connect_host("http://x@8.8.8.8:8766"),
            (Some("8.8.8.8".to_owned()), true)
        );
        assert_eq!(
            crate::client::connect_host("http://x@8.8.8.8:bad"),
            (None, true)
        );
        assert_eq!(
            crate::client::connect_host("http://8.8.8.8#@10.0.0.1"),
            (Some("8.8.8.8".to_owned()), false)
        );
        // `@` after the authority is a path byte, not userinfo.
        assert_eq!(
            crate::client::connect_host("http://10.0.0.1:8766/a@b"),
            (Some("10.0.0.1".to_owned()), false)
        );
        let db = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::init(&db).unwrap();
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
        let register_url = |url: &str| {
            let body = json!({"node_id": "n", "hostname": "h", "agent_url": url}).to_string();
            let req = Req {
                method: "POST".into(),
                path: "/register".into(),
                authorization: None,
                raw: body.clone().into_bytes(),
                headers: Default::default(),
                body,
            };
            let reply = register(&app, &req).unwrap();
            (reply.status, reply.body)
        };
        let userinfo = (
            400,
            r#"{"error":"agent_url must not contain userinfo"}"#.to_owned(),
        );
        let lan = (
            400,
            r#"{"error":"agent_url host must be a LAN address (private or loopback)"}"#.to_owned(),
        );
        for url in [
            "http://x@8.8.8.8:8766",
            "http://user:pw@8.8.8.8",
            "http://10.0.0.1@8.8.8.8",
            "http://x@10.0.0.1:8766",
            "http://x@8.8.8.8:bad",
        ] {
            assert_eq!(register_url(url), userinfo, "{url}");
        }
        assert_eq!(register_url("http://8.8.8.8#@10.0.0.1"), lan);
        assert_eq!(register_url("http://8.8.8.8?x"), lan);
        assert_eq!(register_url("http://8.8.8.8:8766"), lan);
        // Ordinary LAN URLs and hostnames still register.
        for url in [
            "http://10.0.0.1:8766",
            "http://10.0.0.1:8766/a@b",
            "https://merlin.lan:8766",
            "http://[::1]:8766",
        ] {
            assert_eq!(register_url(url).0, 200, "{url}");
        }
        assert!(
            app.db()
                .query_row(
                    "select count(*) from nodes where agent_url like '%8.8.8.8%'",
                    [],
                    |r| { r.get::<_, i64>(0) }
                )
                .unwrap()
                == 0
        );
    }

    #[test]
    fn inventory_values_are_walked_like_the_release_for_in() {
        let walk = |v: Value| iterate(&v).map(|it| it.cloned().collect::<Vec<_>>());
        assert_eq!(walk(json!([1, 2])).unwrap(), vec![json!(1), json!(2)]);
        assert_eq!(walk(json!({"a": {"x": 1}})).unwrap(), vec![json!({"x": 1})]);
        assert_eq!(walk(json!("")).unwrap(), Vec::<Value>::new());
        assert!(walk(json!("ab")).is_err());
        assert!(walk(json!(5)).is_err());
    }

    /// C81 (#19): the samples v0.9.7 stores are stored the same; the ones
    /// it throws on are skipped, each alone.
    #[test]
    fn hardware_samples_skip_what_cannot_be_read_c81() {
        let samples = |hw: Value| {
            hardware_samples(Some(&hw))
                .into_iter()
                .map(|(metric, series, value)| {
                    (metric, hval::from_sql(series), hval::from_sql(value))
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            samples(json!({
                "gpus": [
                    {"index": 0, "free_mb": 5, "power_draw_w": 1.5, "temp_c": true},
                    {"free_mb": 1},
                    {"index": 1, "total_mb": 9},
                    {"index": 2, "free_mb": null},
                    {"index": 3, "free_mb": [1]},
                    {"index": 4, "free_mb": 7, "power_draw_w": {"w": 1}, "temp_c": 40},
                    "x", 5
                ],
                "ram_free_mb": {"a": 1}, "cpu_temp_c": 40.5,
                "disks": [{"path": "/", "free_mb": 2}, {"free_mb": 3}, {"path": ["/"], "free_mb": 4},
                          {"path": "/m"}, {"path": null, "free_mb": 6}]
            })),
            vec![
                ("gpu_free_mb", json!("0"), json!(5)),
                ("gpu_power_w", json!("0"), json!(1.5)),
                ("gpu_temp_c", json!("0"), json!(1)),
                ("gpu_free_mb", json!("4"), json!(7)),
                ("gpu_temp_c", json!("4"), json!(40)),
                ("cpu_temp_c", Value::Null, json!(40.5)),
                ("disk_free_mb", json!("/"), json!(2)),
                ("disk_free_mb", Value::Null, json!(6)),
            ]
        );
        // Object lists walk their values, as the release does.
        assert_eq!(
            samples(json!({"gpus": {"a": {"index": 7, "free_mb": 1}}})),
            vec![("gpu_free_mb", json!("7"), json!(1))]
        );
        // Lists that cannot be walked, and a non-object hardware, store nothing.
        for hw in [
            json!({"gpus": "ab", "disks": 5}),
            json!([]),
            json!("x"),
            json!(null),
        ] {
            assert!(samples(hw.clone()).is_empty(), "{hw}");
        }
        assert!(hardware_samples(None).is_empty());
    }

    /// C81 (#19): an entry v0.9.7 can build is built exactly as it builds
    /// it; one it throws on is left out (a GPU) or not attributed (a
    /// service), and every other entry is kept.
    #[test]
    fn gpu_view_skips_unbuildable_entries_c81() {
        let svram = json!([
            {"id": "s1", "profile": "chat", "port": 1, "state": "running", "vram_mb": {"0": 300, "1": 50}},
            {"id": "s2", "profile": "x", "vram_mb": {"0": 10}},
            {"id": "s3", "profile": "y", "port": 3, "vram_mb": [1]},
            {"id": "s4", "profile": "z", "port": 4, "vram_mb": {"0": "abc"}},
            "junk",
            {"id": "s5", "profile": "w", "port": 5}
        ]);
        let gpus = json!([
            {"index": 0, "total_mb": 1000, "free_mb": 400},
            {"index": 1, "total_mb": "x", "free_mb": 4},
            {"index": 2, "free_mb": 4},
            {"index": 3, "used_mb": "lots"},
            {"total_mb": 100, "free_mb": 40},
            "gpu",
            {"index": 4, "used_mb": 10.5}
        ]);
        let view = gpus_with_usage(&gpus, Some(&json!([])), Some(&svram));
        assert_eq!(
            view,
            json!([
                {"index": 0, "total_mb": 1000, "free_mb": 400, "used_mb": 600,
                 "services": [{"id": "s1", "profile": "chat", "port": 1, "mb": 300, "state": "running"}],
                 "services_mb": 300, "other_mb": 300},
                {"total_mb": 100, "free_mb": 40, "used_mb": 60,
                 "services": [], "services_mb": 0, "other_mb": 60},
                {"index": 4, "used_mb": 10.5, "services": [], "services_mb": 0, "other_mb": 10.5}
            ])
        );
        // Without gpu_usage the view only adds used_mb.
        assert_eq!(
            gpus_with_usage(&gpus, None, Some(&svram))[0],
            json!({"index": 0, "total_mb": 1000, "free_mb": 400, "used_mb": 600})
        );
        // A gpus list that cannot be walked is an empty list.
        for bad in [json!("ab"), json!(5), json!(true)] {
            assert_eq!(gpus_with_usage(&bad, None, None), json!([]), "{bad}");
        }
        // An object walks its values (release); an unwalkable service_vram
        // attributes nothing.
        assert_eq!(
            gpus_with_usage(
                &json!({"k": {"index": 0, "total_mb": 3, "free_mb": 1}}),
                Some(&json!([])),
                Some(&json!(5))
            ),
            json!([{"index": 0, "total_mb": 3, "free_mb": 1, "used_mb": 2,
                    "services": [], "services_mb": 0, "other_mb": 2}])
        );
    }

    /// C52: IP literals the release took for hostnames are judged by the
    /// address they denote.
    #[test]
    fn ip_literal_bypasses_are_refused() {
        for host in [
            // IPv6 literals, bracketed and bare.
            "[2001:4860:4860::8888]",
            "2001:4860:4860::8888",
            "[::]",
            "[fec0::1]",
            "[64:ff9b::808:808]",
            // IPv4-mapped / IPv4-compatible public addresses.
            "[::ffff:8.8.8.8]",
            "::ffff:8.8.8.8",
            "[::ffff:808:808]",
            "[::8.8.8.8]",
            "[::ffff:169.254.169.254]",
            // inet_aton numeric forms of public addresses.
            "0x08080808",
            "0X8080808",
            "134744072",
            "0x8.0x8.0x8.0x8",
            "8.0x80808",
            "8.8.2056",
            "010.0.0.1",
            "0127.0.0.1",
        ] {
            assert!(!host_is_lan(host), "{host}");
        }
        // Hex or short forms are refused even when they denote a LAN
        // address: nobody writes an agent URL that way.
        for host in ["0x7f000001", "0x7f.1", "127.1", "10.0.0", "2130706433"] {
            assert!(!host_is_lan(host), "{host}");
        }
        // Legit LAN literals still pass.
        for host in [
            "127.0.0.1",
            "10.0.0.1",
            "10.00.0.01",
            "012.0.0.1",
            "0177.0.0.1",
            // Octal 192.168.0.1 (the release read it as 300.250.0.1).
            "0300.0250.0.1",
            "192.168.1.20",
            "172.20.0.5",
            "[::1]",
            "::1",
            "[fd12:3456::1]",
            "fc00::1",
            "[fe80::1]",
            "[fe80::1%eth0]",
            "febf::1",
            "[::ffff:10.0.0.1]",
            "[::ffff:192.168.0.5]",
            "[::10.0.0.1]",
        ] {
            assert!(host_is_lan(host), "{host}");
        }
        assert!(!host_is_lan("fe7f::1"));
        assert!(!host_is_lan("fbff::1"));
    }

    #[test]
    fn inet_aton_reads_glibc_forms() {
        let ip = |s: &str| inet_aton(s).map(|a| a.to_string());
        assert_eq!(ip("1.2.3.4").as_deref(), Some("1.2.3.4"));
        assert_eq!(ip("0x08080808").as_deref(), Some("8.8.8.8"));
        assert_eq!(ip("134744072").as_deref(), Some("8.8.8.8"));
        assert_eq!(ip("8.0x80808").as_deref(), Some("8.8.8.8"));
        assert_eq!(ip("8.8.2056").as_deref(), Some("8.8.8.8"));
        assert_eq!(ip("010.0.0.1").as_deref(), Some("8.0.0.1"));
        assert_eq!(ip("0x").as_deref(), Some("0.0.0.0"));
        assert_eq!(ip("4294967295").as_deref(), Some("255.255.255.255"));
        for bad in [
            "",
            "4294967296",
            "1.2.3.4.5",
            "256.1.1.1",
            "1.2.65536",
            "08.0.0.1",
            "1..2",
            "1.2.3.",
            "x1",
            "0xg",
            "-1",
            "+1",
            " 1",
        ] {
            assert_eq!(ip(bad), None, "{bad}");
        }
    }

    #[test]
    fn register_refuses_ip_literal_bypasses() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::init(&db).unwrap();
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
        let register_url = |url: &str| {
            let body = json!({"node_id": "n", "hostname": "h", "agent_url": url}).to_string();
            let req = Req {
                method: "POST".into(),
                path: "/register".into(),
                authorization: None,
                raw: body.clone().into_bytes(),
                headers: Default::default(),
                body,
            };
            register(&app, &req).unwrap().status
        };
        for url in [
            "http://[2001:4860:4860::8888]:8766",
            "http://[::ffff:8.8.8.8]:8766",
            "http://[::ffff:808:808]:8766",
            "http://0x08080808:8766",
            "http://134744072:8766",
            "http://8.8.2056:8766",
            "http://010.0.0.1:8766",
            "https://0x8.0x8.0x8.0x8",
        ] {
            assert_eq!(register_url(url), 400, "{url}");
        }
        for url in [
            "http://[::1]:8766",
            "http://[fd00::5]:8766",
            "http://[::ffff:10.0.0.1]:8766",
            "http://localhost:8766",
            "http://merlin.lan:8766",
        ] {
            assert_eq!(register_url(url), 200, "{url}");
        }
    }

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
        assert_eq!(extract_host("http://[::1]:8766"), "[::1]");
        assert_eq!(extract_host("http://[fd00::5]:8766/x"), "[fd00::5]");
        assert_eq!(extract_host("https://[::1]"), "[::1]");
        assert!(!host_is_lan(extract_host(
            "http://[2001:4860:4860::8888]:8766"
        )));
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
