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
    client::request("GET", url, &headers, None, client::FAST).await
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
fn stop_timeouts(grace: Option<&Value>) -> Timeouts {
    let grace = grace
        .and_then(Value::as_f64)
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
    match client::request("POST", &url, &headers, Some(&body), stop_timeouts(grace)).await {
        Ok(response) => Ok(Reply::json(response.status, response.body)),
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

/// `find_service_for_profile`: the first live (`alive == true`) service
/// with this profile, asking agents one at a time in registry order.
pub(crate) async fn find_service_for_profile(
    app: &Arc<App>,
    profile_name: &str,
) -> HResult<Option<Target>> {
    let agents = list_all_agents(&app.db(), app.config.stale_node_seconds)?;
    for (_, agent_url) in agents {
        let Ok(response) = agent_get(app, &format!("{agent_url}/services")).await else {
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
                if opt(e, "profile")?.and_then(Value::as_str) == Some(profile_name)
                    && opt(e, "alive")? == Some(&Value::Bool(true))
                {
                    return Ok(Some(field(e, "port")?.clone()));
                }
            }
            Ok(None)
        })();
        // A malformed listing counts as an unreachable agent in the release.
        if let Ok(Some(port)) = matched {
            return Ok(Some(Target {
                host: extract_host(&agent_url).to_owned(),
                port,
            }));
        }
    }
    Ok(None)
}

fn alias_from(path: &str, prefix: &str) -> Option<String> {
    if path.len() <= prefix.len() {
        return None;
    }
    let raw = &path[prefix.len()..];
    Some(raw.split('/').next().unwrap_or("").to_owned())
}

pub async fn resolve(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    const MISSING: &str = r#"{"error":"profile required: /resolve/{profile-or-alias}"}"#;
    let Some(alias) = alias_from(&req.path, "/resolve/").filter(|a| !a.is_empty()) else {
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
    let Some(alias) = alias_from(&req.path, "/api/ready/") else {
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
        client::request("GET", &url, &[], None, client::PROBE).await,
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
}
