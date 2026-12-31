//! `/ui/*` fragment handlers: the data each v0.9.7 handler gathers in
//! `cp/cp.hml` (`nodes_for_dashboard`, `samples_for_dashboard`,
//! `unmanaged_by_node`, `services_by_node`, `compute_stats`,
//! `missing_models`, `handle_ui_*`), rendered by [`crate::dashboard`].
//! Every fragment is `200 text/html; charset=utf-8`; a throw anywhere is
//! the dispatcher's `500 {"error":"internal"}`, as in the release, except
//! where one malformed agent or profile value made the release fail a
//! fleet-wide view (fixed release defects C55-C59, C62 and C64,
//! rust-agent/DEVIATIONS.md):
//! those entries are skipped or drawn with placeholders.
//!
//! Reused, not forked: the `/services` collection with its stale cache
//! (`services::collect_services`), `profiles::all_profiles_map`,
//! `models::{aggregated_capabilities, aggregated_transfers,
//! catalog_grouped}`, `llama::known_sources_for`,
//! `registry::{list_all_agents, extract_host}` and `rpc::get_fast`.
//! Agents are asked concurrently and merged in registry order (as for
//! `/api/state`, difference 26).

use std::sync::Arc;

use rusqlite::Connection;
use rusqlite::types::Value as Sql;

use crate::App;
use crate::dashboard::{
    self as d, DashNode, Missing, NodeView, R, Samples, Stats, Unmanaged, UnmanagedByGpu,
};
use crate::hjson::{self, HValue};
use crate::hrt::{self, Item};
use crate::http::Reply;
use crate::hval::{HResult, Internal};
use crate::metrics::hemlock_stored;
use crate::registry::{extract_host, list_all_agents};
use crate::rpc;

/// The budget the `/ui/capabilities` and `/ui/transfers` fan-outs use
/// (C92): `cp_get_fast`, like `/ui/services`; v0.9.7 used `cp_get` (60 s).
/// A slow or silent agent drops out of the fragment as an unreachable one.
pub const FAN_OUT_BUDGET: crate::models::Budget = crate::models::Budget::Dashboard;

/// `SAMPLE_HISTORY_POINTS`.
const SAMPLE_HISTORY_POINTS: i64 = 60;

fn e(error: String) -> Internal {
    Internal(error)
}

/// A cell as the release's sqlite module reads it: text through a C
/// string (it ends at the first NUL).
fn cell(value: Sql) -> HValue {
    match value {
        Sql::Text(text) => match text.find('\0') {
            Some(nul) => HValue::Str(text[..nul].to_owned()),
            None => HValue::Str(text),
        },
        other => crate::settings::sql_value(other),
    }
}

/// Hemlock's binding of a value as a SQLite parameter.
fn bind(value: &HValue) -> R<Sql> {
    Ok(match value {
        HValue::Null => Sql::Null,
        HValue::Bool(b) => Sql::Integer(i64::from(*b)),
        HValue::Int(i) => Sql::Integer(*i),
        HValue::Float(f) => Sql::Real(*f),
        HValue::Str(s) => Sql::Text(s.clone()),
        HValue::Arr(_) | HValue::Obj(_) => return Err("cannot bind array or object".into()),
    })
}

/// `select ...` into rows of named cells.
fn query(db: &Connection, sql: &str, params: Vec<Sql>) -> HResult<Vec<Vec<HValue>>> {
    let mut statement = db.prepare(sql)?;
    let columns = statement.column_count();
    let rows = statement
        .query_map(rusqlite::params_from_iter(params), |row| {
            (0..columns)
                .map(|i| row.get::<_, Sql>(i).map(cell))
                .collect::<rusqlite::Result<Vec<_>>>()
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// `try { parse(text) }` of a stored JSON column, read the way the release
/// reads its own stored text.
fn parse_stored(text: &HValue) -> R<HValue> {
    let HValue::Str(text) = text else {
        return Err("Cannot convert type to target type".into());
    };
    let parsed = hjson::parse_str(text)?;
    hemlock_stored(&parsed).map_err(|Internal(e)| e)
}

/// `nodes_for_dashboard()`.
pub fn nodes_for_dashboard(db: &Connection) -> HResult<Vec<DashNode>> {
    let rows = query(
        db,
        "select node_id, hostname, role, hardware_json, agent_url, \
         registered_at, last_seen_at, state, runtime_json, auto_restart, agent_version, \
         cast((julianday('now') - julianday(last_seen_at)) * 86400 as integer) as age_seconds \
         from nodes order by registered_at desc",
        Vec::new(),
    )?;
    let mut reservations_by_node = crate::reservations::active_by_node(db)?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let [
            node_id,
            hostname,
            role,
            hardware,
            _url,
            _registered,
            _seen,
            state,
            runtime,
            auto_restart,
            agent_version,
            age,
        ] = <[HValue; 12]>::try_from(row).map_err(|_| Internal("column count".into()))?;
        let runtime = if runtime == HValue::Null {
            HValue::Null
        } else {
            parse_stored(&runtime).unwrap_or(HValue::Null)
        };
        let node_key = node_id.concat_text();
        let reservations = reservations_by_node
            .remove(&node_key)
            .unwrap_or_default()
            .into_iter()
            .map(|r| r.to_dash_hval())
            .collect();
        out.push(DashNode {
            node_id,
            hostname,
            role,
            // C64: an unparsable stored report is drawn as no report (the
            // release throws and answers 500 for the whole fleet view).
            hardware: parse_stored(&hardware).unwrap_or(HValue::Null),
            age_seconds: age,
            state: if state == HValue::Null {
                HValue::Str("active".into())
            } else {
                state
            },
            runtime,
            auto_restart: match auto_restart {
                HValue::Null => None,
                HValue::Int(i) => Some(i == 1),
                HValue::Float(f) => Some(f == 1.0),
                _ => Some(false),
            },
            agent_version,
            reservations,
        });
    }
    Ok(out)
}

/// `fetch_samples(node_id, metric, series, limit)`, oldest first.
fn fetch_samples(
    db: &Connection,
    node_id: &HValue,
    metric: &str,
    series: Option<&HValue>,
) -> HResult<HValue> {
    let node = Sql::Text(node_id.concat_text());
    let rows = match series {
        None => query(
            db,
            "select value from node_samples where node_id = ? and metric = ? and series is null \
             order by sampled_at desc limit ?",
            vec![
                node,
                Sql::Text(metric.into()),
                Sql::Integer(SAMPLE_HISTORY_POINTS),
            ],
        )?,
        Some(series) => query(
            db,
            "select value from node_samples where node_id = ? and metric = ? and series = ? \
             order by sampled_at desc limit ?",
            vec![
                node,
                Sql::Text(metric.into()),
                bind(series).map_err(e)?,
                Sql::Integer(SAMPLE_HISTORY_POINTS),
            ],
        )?,
    };
    Ok(HValue::Arr(
        rows.into_iter()
            .rev()
            .filter_map(|r| r.into_iter().next())
            .collect(),
    ))
}

/// The items of `hardware[key]`, or none when the report is not an object
/// or the member cannot be iterated.
fn hw_list(hardware: &HValue, key: &str) -> Vec<Item> {
    let empty = HValue::Arr(Vec::new());
    d::opt(hardware, key)
        .map(|v| v.unwrap_or(&empty))
        .and_then(hrt::for_in)
        .unwrap_or_default()
}

/// `samples_for_dashboard(nodes)`. A GPU without `index` or a disk without
/// `path` has no series and is skipped (C56): the release throws on it
/// and fails the whole fleet view. Database errors still fail it.
fn samples_for_dashboard(db: &Connection, nodes: &[DashNode]) -> HResult<Vec<Samples>> {
    let mut out = Vec::with_capacity(nodes.len());
    for n in nodes {
        let mut bundle = Samples::default();
        for g in hw_list(&n.hardware, "gpus") {
            let Some(index) = d::value(&g).ok().and_then(|g| g.get("index")) else {
                continue;
            };
            let key = HValue::Str(index.concat_text());
            let k = key.concat_text();
            bundle.gpu.push((
                k.clone(),
                fetch_samples(db, &n.node_id, "gpu_free_mb", Some(&key))?,
            ));
            bundle.gpu_power.push((
                k.clone(),
                fetch_samples(db, &n.node_id, "gpu_power_w", Some(&key))?,
            ));
            bundle
                .gpu_temp
                .push((k, fetch_samples(db, &n.node_id, "gpu_temp_c", Some(&key))?));
        }
        bundle.ram = fetch_samples(db, &n.node_id, "ram_free_mb", None)?;
        bundle.cpu_temp = fetch_samples(db, &n.node_id, "cpu_temp_c", None)?;
        for disk in hw_list(&n.hardware, "disks") {
            let path = d::value(&disk).ok().and_then(|d| d.get("path"));
            let Some(path) = path.filter(|p| !matches!(p, HValue::Arr(_) | HValue::Obj(_))) else {
                continue;
            };
            let series = fetch_samples(db, &n.node_id, "disk_free_mb", Some(path))?;
            bundle.disk.push((path.concat_text(), series));
        }
        out.push(bundle);
    }
    Ok(out)
}

/// `unmanaged_by_node()`: `[(node_id, {gpu_index_str → [proc]})]`.
fn unmanaged_by_node(db: &Connection) -> HResult<Vec<(String, UnmanagedByGpu)>> {
    let rows = query(
        db,
        "select node_id, pid, process_name, vram_mb, gpu_index, owner_name, \
         owner_uid, ports, cmdline from node_unmanaged_procs order by vram_mb desc",
        Vec::new(),
    )?;
    let mut out: Vec<(String, UnmanagedByGpu)> = Vec::new();
    for row in rows {
        let [
            node_id,
            pid,
            process_name,
            vram_mb,
            gpu_index,
            owner_name,
            owner_uid,
            ports,
            cmdline,
        ] = <[HValue; 9]>::try_from(row).map_err(|_| Internal("column count".into()))?;
        let node = node_id.concat_text();
        let key = if gpu_index == HValue::Null {
            "-1".to_owned()
        } else {
            gpu_index.concat_text()
        };
        let ports = match &ports {
            HValue::Null => HValue::Arr(Vec::new()),
            HValue::Str(text) => match hjson::parse_str(text) {
                Ok(HValue::Null) | Err(_) => HValue::Arr(Vec::new()),
                Ok(parsed) => parsed,
            },
            _ => HValue::Arr(Vec::new()),
        };
        let entry = Unmanaged {
            pid,
            process_name,
            vram_mb,
            owner_name,
            owner_uid,
            ports,
            cmdline,
        };
        let groups = match out.iter_mut().position(|(n, _)| *n == node) {
            Some(i) => &mut out[i].1,
            None => {
                out.push((node, Vec::new()));
                let last = out.len() - 1;
                &mut out[last].1
            }
        };
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some((_, list)) => list.push(entry),
            None => groups.push((key, vec![entry])),
        }
    }
    Ok(out)
}

/// `cp_get_fast(<agent>/services)` on every fresh agent, concurrently;
/// 2xx bodies come back in `list_all_agents` order.
async fn listings(app: &Arc<App>) -> HResult<Vec<(serde_json::Value, String, Option<String>)>> {
    let agents = list_all_agents(&app.db(), app.config.stale_node_seconds)?;
    let mut tasks = tokio::task::JoinSet::new();
    for (index, (_, url)) in agents.iter().enumerate() {
        let app = Arc::clone(app);
        let url = format!("{url}/services");
        tasks.spawn(async move { (index, rpc::get_fast(&app, &url).await) });
    }
    let mut bodies: Vec<Option<String>> = vec![None; agents.len()];
    while let Some(joined) = tasks.join_next().await {
        if let Ok((index, Ok(response))) = joined
            && rpc::is_2xx(&response)
            && let Some(slot) = bodies.get_mut(index)
        {
            *slot = Some(response.body);
        }
    }
    Ok(agents
        .into_iter()
        .zip(bodies)
        .map(|((node, url), body)| (node, url, body))
        .collect())
}

/// One agent's enriched listing, or the error that drops the node (a body
/// that is not JSON or cannot be iterated).
///
/// Entries that are not objects are skipped, and an entry whose `profile`
/// is missing or null is kept with the default binary (C58): the release
/// throws on it (`fetch_profile(profile_name: string)`) and so drops every
/// service of that node from its card.
fn enrich(db: &Connection, body: &str, host: &str) -> R<Vec<HValue>> {
    let entries = hjson::parse_str(body)?;
    let mut list = Vec::new();
    for item in hrt::for_in(&entries)? {
        let Item::Value(mut entry @ HValue::Obj(_)) = item else {
            continue;
        };
        entry.set("agent_host", HValue::Str(host.to_owned()))?;
        let profile = match hrt::opt(&entry, "profile")? {
            None => None,
            Some(name) => crate::profiles::fetch_profile_by_name(
                db,
                &serde_json::Value::String(name.concat_text()),
            )
            .map_err(|Internal(e)| e)?,
        };
        let binary = match &profile {
            Some(p) => hrt::opt(p, "binary")?.cloned(),
            None => None,
        };
        entry.set(
            "binary",
            binary.unwrap_or_else(|| HValue::Str("llama-server".into())),
        )?;
        list.push(entry);
    }
    Ok(list)
}

/// `services_by_node()`: `[(node_id, enriched listing)]`.
async fn services_by_node(app: &Arc<App>) -> HResult<Vec<(String, Vec<HValue>)>> {
    let mut out = Vec::new();
    for (node, url, body) in listings(app).await? {
        let Some(body) = body else { continue };
        if let Ok(list) = enrich(&app.db(), &body, extract_host(&url)) {
            out.push((crate::hval::concat(&node), list));
        }
    }
    Ok(out)
}

fn html(result: R<String>) -> HResult<Reply> {
    result.map(d::fragment).map_err(Internal)
}

/// `GET /ui/nodes`.
pub async fn nodes(app: &Arc<App>) -> HResult<Reply> {
    let (nodes, samples, unmanaged) = {
        let db = app.db();
        let nodes = nodes_for_dashboard(&db)?;
        let samples = samples_for_dashboard(&db, &nodes)?;
        (nodes, samples, unmanaged_by_node(&db)?)
    };
    let services = services_by_node(app).await?;
    let views: Vec<NodeView<'_>> = nodes
        .iter()
        .zip(&samples)
        .map(|(node, samples)| {
            let id = node.node_id.concat_text();
            NodeView {
                node,
                samples,
                unmanaged: unmanaged.iter().find(|(n, _)| *n == id).map(|(_, g)| g),
                services: services
                    .iter()
                    .find(|(n, _)| *n == id)
                    .map(|(_, list)| list.as_slice()),
            }
        })
        .collect();
    html(d::render_nodes(&views, app.config.stale_node_seconds))
}

/// `a - b` on two JSON numbers.
fn subtract(a: &HValue, b: &HValue) -> R<HValue> {
    Ok(match (a, b) {
        (HValue::Int(x), HValue::Int(y)) => HValue::Int(x.wrapping_sub(*y)),
        (x, y) => HValue::Float(d::num(x)? - d::num(y)?),
    })
}

/// `gpus_with_usage(gpus, gusage, svram)` with a non-null `gusage`.
fn gpus_with_usage(gpus: &HValue, svram: &HValue) -> R<Vec<HValue>> {
    let mut out = Vec::new();
    for g in hrt::for_in(gpus)? {
        let mut g = d::value(&g)?.clone();
        let used = match d::opt(&g, "used_mb")? {
            Some(used) => used.clone(),
            None => subtract(d::get(&g, "total_mb")?, d::get(&g, "free_mb")?)?,
        };
        let mut services = Vec::new();
        let mut svc_mb: i64 = 0;
        for entry in hrt::for_in(svram)? {
            let entry = d::value(&entry)?;
            let mb = match d::opt(entry, "vram_mb")? {
                None => None,
                Some(HValue::Obj(_)) => {
                    let key = d::get(&g, "index")?.concat_text();
                    d::opt(d::opt(entry, "vram_mb")?.unwrap_or(&HValue::Null), &key)?
                }
                Some(_) => return Err("Index must be an integer".into()),
            };
            let Some(mb) = mb else { continue };
            let mb = d::to_i32(mb)?;
            if mb <= 0 {
                continue;
            }
            services.push(HValue::Obj(vec![
                ("id".into(), d::get(entry, "id")?.clone()),
                ("profile".into(), d::get(entry, "profile")?.clone()),
                ("port".into(), d::get(entry, "port")?.clone()),
                ("mb".into(), HValue::Int(mb)),
                (
                    "state".into(),
                    d::opt(entry, "state")?.cloned().unwrap_or(HValue::Null),
                ),
            ]));
            svc_mb += mb;
        }
        let mut other = subtract(&used, &HValue::Int(svc_mb))?;
        if d::num(&other)? < 0.0 {
            other = HValue::Int(0);
        }
        g.set("used_mb", used)?;
        g.set("services", HValue::Arr(services))?;
        g.set("services_mb", HValue::Int(svc_mb))?;
        g.set("other_mb", other)?;
        out.push(g);
    }
    Ok(out)
}

/// The members of a shared server listed in `service_vram_json`.
fn label_members(gpus: &mut [HValue], svram: &HValue) -> R<()> {
    for g in gpus.iter_mut() {
        let Some(HValue::Arr(services)) = g.get_mut("services") else {
            continue;
        };
        for s in services.iter_mut() {
            for entry in hrt::for_in(svram)? {
                let entry = d::value(&entry)?;
                let same = match (d::opt(entry, "id")?, d::get(s, "id")?) {
                    (Some(a), b) => a == b,
                    (None, b) => *b == HValue::Null,
                };
                if let (true, Some(members)) = (same, d::opt(entry, "members")?) {
                    let mut names = Vec::new();
                    for m in hrt::for_in(members)? {
                        names.push(d::get(d::value(&m)?, "profile")?.clone());
                    }
                    s.set("members", HValue::Arr(names))?;
                }
            }
        }
    }
    Ok(())
}

/// `GET /ui/layout`: last heartbeat's measurements, no agent calls.
pub fn layout(app: &Arc<App>) -> HResult<Reply> {
    let rows = query(
        &app.db(),
        "select node_id, hardware_json, service_vram_json, gpu_usage_json from nodes \
         where last_seen_at > datetime('now', ?) order by node_id asc",
        vec![Sql::Text(format!(
            "-{} seconds",
            app.config.stale_node_seconds
        ))],
    )?;
    let build = || -> R<String> {
        let mut view = Vec::new();
        for row in rows {
            let [node_id, hw, sv, _gu] =
                <[HValue; 4]>::try_from(row).map_err(|_| "column count".to_owned())?;
            let hw = parse_stored(&hw).unwrap_or(HValue::Obj(Vec::new()));
            let sv = match sv {
                HValue::Null => HValue::Arr(Vec::new()),
                text => match parse_stored(&text) {
                    Ok(HValue::Null) | Err(_) => HValue::Arr(Vec::new()),
                    Ok(parsed) => parsed,
                },
            };
            let empty = HValue::Arr(Vec::new());
            let gpus = d::opt(&hw, "gpus")?.unwrap_or(&empty);
            if d::len(gpus)? == 0 {
                continue;
            }
            let mut gl = gpus_with_usage(gpus, &sv)?;
            label_members(&mut gl, &sv)?;
            view.push((node_id, gl));
        }
        d::render_layout(&view)
    };
    html(build())
}

/// `GET /ui/services`.
pub async fn services(app: &Arc<App>) -> HResult<Reply> {
    let collected = crate::services::collect_services(app).await?;
    let live = crate::profiles::all_profiles_map(&app.db())?;
    let services: Vec<HValue> = collected.services.iter().map(HValue::from_serde).collect();
    html(d::render_services(&services, &live, &collected.unreachable))
}

/// `GET /ui/profiles`.
pub fn profiles(app: &Arc<App>) -> HResult<Reply> {
    let profiles = crate::profiles::all_profiles_map(&app.db())?;
    html(d::render_profiles(&profiles))
}

/// `GET /ui/capabilities`.
pub async fn capabilities(app: &Arc<App>) -> HResult<Reply> {
    let (caps, _) = crate::models::aggregated_capabilities(app, FAN_OUT_BUDGET).await?;
    html(d::render_capabilities(&caps))
}

/// The nodes the catalog and missing rows offer as distribute/pull targets:
/// only those `/models/distribute` and `/models/pull_hf` accept (C91, #61;
/// `registry::pull_target_ids`: an agent URL, a fresh heartbeat, not
/// disabled), where v0.9.7 offers every registered node. The rows' "on
/// nodes" column still shows every node holding the model.
fn target_node_ids(app: &App, db: &Connection) -> HResult<Vec<HValue>> {
    Ok(
        crate::registry::pull_target_ids(db, app.config.stale_node_seconds)?
            .iter()
            .map(HValue::from_serde)
            .collect(),
    )
}

/// `GET /ui/catalog`.
pub fn catalog(app: &Arc<App>) -> HResult<Reply> {
    let db = app.db();
    let catalog = crate::models::catalog_grouped(&db)?;
    let nodes = target_node_ids(app, &db)?;
    html(d::render_catalog(&catalog, &nodes))
}

/// `GET /ui/transfers`.
pub async fn transfers(app: &Arc<App>) -> HResult<Reply> {
    let (merged, _) = crate::models::aggregated_transfers(app, FAN_OUT_BUDGET).await?;
    html(d::render_transfers(&merged))
}

/// `missing_models()`.
fn missing_models(app: &App, db: &Connection) -> HResult<Vec<Missing>> {
    let profiles = crate::profiles::all_profiles_map(db)?;
    let mut by_alias: Vec<(HValue, Vec<HValue>)> = Vec::new();
    for name in d::keys(&profiles).map_err(e)? {
        let p = profiles.get(&name).unwrap_or(&HValue::Null);
        let Some(alias) = d::opt(p, "model_alias").map_err(e)? else {
            continue;
        };
        let key = alias.concat_text();
        match by_alias.iter_mut().find(|(a, _)| a.concat_text() == key) {
            Some((_, list)) => list.push(HValue::Str(name.clone())),
            None => by_alias.push((alias.clone(), vec![HValue::Str(name.clone())])),
        }
    }
    let mut out = Vec::new();
    for (alias, profiles) in by_alias {
        // nodes_with_alias(alias: string)
        let alias_text = match &alias {
            HValue::Str(s) => s.clone(),
            HValue::Arr(_) | HValue::Obj(_) | HValue::Null => {
                return Err(Internal("Cannot convert type to target type".into()));
            }
            other => other.concat_text(),
        };
        let held: i64 = db.query_row(
            "select count(*) from node_models where alias = ?",
            [&alias_text],
            |r| r.get(0),
        )?;
        if held > 0 {
            continue;
        }
        let sources =
            crate::llama::known_sources_for(app, db, &serde_json::Value::String(alias_text), None)?;
        out.push(Missing {
            alias: HValue::Str(alias.concat_text()),
            profiles,
            known_sources: HValue::from_serde(&sources),
        });
    }
    Ok(out)
}

/// `GET /ui/missing`.
pub fn missing(app: &Arc<App>) -> HResult<Reply> {
    let db = app.db();
    let missing = missing_models(app, &db)?;
    let nodes = target_node_ids(app, &db)?;
    html(d::render_missing(&missing, &nodes))
}

/// The `alive == true` count of one agent's listing, up to the first
/// entry the release would throw on.
fn running_in(body: &str) -> i64 {
    let Ok(entries) = hjson::parse_str(body) else {
        return 0;
    };
    let Ok(items) = hrt::for_in(&entries) else {
        return 0;
    };
    let mut running = 0;
    for item in &items {
        match item.opt("alive") {
            Ok(Some(HValue::Bool(true))) => running += 1,
            Ok(_) => {}
            Err(_) => break,
        }
    }
    running
}

/// `compute_stats()`. A GPU entry without usable VRAM numbers is counted
/// but left out of the VRAM sums (C62).
async fn compute_stats(app: &Arc<App>) -> HResult<Stats> {
    let mut stats = Stats::default();
    {
        let db = app.db();
        let live = list_all_agents(&db, app.config.stale_node_seconds)?;
        stats.nodes_live = live.len() as i64;
        let nodes = nodes_for_dashboard(&db)?;
        stats.nodes = nodes.len() as i64;
        for n in &nodes {
            // C62: every GPU object is counted; its VRAM is summed only when
            // both `free_mb` and `total_mb` are finite numbers (the release
            // throws on a missing or non-numeric one, and on a `gpus` that
            // cannot be iterated, and answers 500).
            for g in hw_list(&n.hardware, "gpus") {
                let Item::Value(g @ HValue::Obj(_)) = &g else {
                    continue;
                };
                stats.total_gpus += 1;
                let (Some(free), Some(total)) = (
                    g.get("free_mb").filter(|v| d::is_finite_number(v)),
                    g.get("total_mb").filter(|v| d::is_finite_number(v)),
                ) else {
                    continue;
                };
                stats.vram_free_mb = d::add_i64(stats.vram_free_mb, free).map_err(e)?;
                stats.vram_total_mb = d::add_i64(stats.vram_total_mb, total).map_err(e)?;
            }
        }
        let catalog = crate::models::catalog_grouped(&db)?;
        stats.catalog_models = d::len(&catalog).map_err(e)?;
        for entry in hrt::for_in(&catalog).map_err(e)? {
            let entry = d::value(&entry).map_err(e)?;
            stats.catalog_total_mb =
                d::add_i64(stats.catalog_total_mb, d::get(entry, "size_mb").map_err(e)?)
                    .map_err(e)?;
        }
    }
    for (_, _, body) in listings(app).await? {
        if let Some(body) = body {
            stats.services_running += running_in(&body);
        }
    }
    Ok(stats)
}

/// `GET /ui/stats`.
pub async fn stats(app: &Arc<App>) -> HResult<Reply> {
    let stats = compute_stats(app).await?;
    Ok(d::fragment(d::render_stats(&stats)))
}

const BENCH_KEYS: [&str; 16] = [
    "id",
    "node_id",
    "profile_name",
    "build_hash",
    "prompt",
    "n_predict",
    "repetitions",
    "ttft_ms_median",
    "tok_per_sec_median",
    "total_ms_median",
    "tokens_predicted_median",
    "output_excerpt",
    "status",
    "error",
    "started_at",
    "completed_at",
];

/// `GET /ui/bench`: the newest 100 rows.
pub fn bench(app: &Arc<App>) -> HResult<Reply> {
    let rows = query(
        &app.db(),
        &format!(
            "select {} from bench_runs order by started_at desc limit 100",
            BENCH_KEYS.join(", ")
        ),
        Vec::new(),
    )?;
    let rows: Vec<HValue> = rows
        .into_iter()
        .map(|cells| {
            HValue::Obj(
                BENCH_KEYS
                    .iter()
                    .map(|k| (*k).to_owned())
                    .zip(cells)
                    .collect(),
            )
        })
        .collect();
    html(d::render_bench(&rows))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn running_counts_stop_at_the_first_throw() {
        assert_eq!(
            running_in(r#"[{"alive":true},{"alive":1},{"alive":true}]"#),
            2
        );
        assert_eq!(running_in(r#"[{"alive":true},5,{"alive":true}]"#), 1);
        assert_eq!(running_in(r#"[null,{"alive":true}]"#), 1);
        assert_eq!(running_in("nope"), 0);
        assert_eq!(running_in(r#"{"a":{"alive":true}}"#), 1);
    }

    #[test]
    fn gpu_usage_attributes_measured_services() {
        let gpus = hjson::parse_str(r#"[{"index":0,"total_mb":24000,"free_mb":20000}]"#).unwrap();
        let sv = hjson::parse_str(
            r#"[{"id":"a","profile":"p","port":1,"vram_mb":{"0":3000}},{"id":"b","profile":"q","port":2,"vram_mb":{"1":5}}]"#,
        )
        .unwrap();
        let out = gpus_with_usage(&gpus, &sv).unwrap();
        assert_eq!(
            out[0].stringify(),
            r#"{"index":0,"total_mb":24000,"free_mb":20000,"used_mb":4000,"services":[{"id":"a","profile":"p","port":1,"mb":3000,"state":null}],"services_mb":3000,"other_mb":1000}"#
        );
        let bad = hjson::parse_str(r#"[{"id":"a","vram_mb":[1]}]"#).unwrap();
        assert!(gpus_with_usage(&gpus, &bad).is_err());
    }

    #[test]
    fn listings_keep_entries_without_a_profile() {
        let db = crate::db::open(std::path::Path::new(":memory:")).unwrap();
        let list = enrich(
            &db,
            r#"[{"id":"s","profile":"chat-mahou"},{"id":"t","profile":"zz"}]"#,
            "h",
        )
        .unwrap();
        assert_eq!(list[0].get("agent_host"), Some(&HValue::Str("h".into())));
        assert_eq!(
            list[0].get("binary"),
            Some(&HValue::Str("llama-server".into()))
        );
        assert_eq!(
            list[1].get("binary"),
            Some(&HValue::Str("llama-server".into()))
        );
        // C58: a missing or null profile keeps the entry (and the node's
        // other entries); entries that are not objects are skipped.
        let list = enrich(
            &db,
            r#"[{"id":"s"},{"id":"t","profile":null},5,"x",{"id":"u","profile":"chat-mahou"}]"#,
            "h",
        )
        .unwrap();
        let ids: Vec<String> = list
            .iter()
            .map(|e| e.get("id").unwrap().concat_text())
            .collect();
        assert_eq!(ids, ["s", "t", "u"]);
        assert_eq!(
            list[0].get("binary"),
            Some(&HValue::Str("llama-server".into()))
        );
        assert!(enrich(&db, r#"["x"]"#, "h").unwrap().is_empty());
        assert!(enrich(&db, "nope", "h").is_err());
        assert!(enrich(&db, "5", "h").is_err());
    }
}
