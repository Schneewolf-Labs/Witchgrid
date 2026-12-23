//! Profile and alias CRUD, following v0.9.7 `cp/cp.hml`
//! (`fetch_profile_by_name`, `all_profiles_map`, `handle_list_profiles_v2`,
//! `handle_get_profile`, `validate_profile`, `pin_error`,
//! `handle_create_profile`, `handle_update_profile`, `handle_delete_profile`,
//! `handle_list_profile_aliases`, `handle_upsert_profile_alias`,
//! `handle_delete_profile_alias`).
//!
//! Profile text is read and written with [`crate::hjson`], so stored
//! `profile_json` bytes and served member order match the release.

use std::sync::Arc;

use rusqlite::Connection;
use rusqlite::types::Value as Sql;
use serde_json::{Value, json};

use crate::App;
use crate::db::iso_now;
use crate::hjson::{self, HValue};
use crate::http::{Reply, Req};
use crate::hval::{self, HResult, Internal, bind, concat, opt};
use crate::registry::{list_all_agents, valid_local_name};
use crate::rpc;

const KNOWN_BINARIES: [&str; 5] = [
    "llama-server",
    "sd-server",
    "whisper-server",
    "piper",
    "local",
];

/// `parse(text)` with the release's reader; a failure is a handler throw.
pub fn parse_body(text: &str) -> HResult<(HValue, Value)> {
    let tree = hjson::parse_str(text).map_err(Internal)?;
    let view = tree.to_serde();
    Ok((tree, view))
}

fn sql_to_h(value: Sql) -> HValue {
    match value {
        Sql::Null => HValue::Null,
        Sql::Integer(i) => HValue::Int(i),
        Sql::Real(r) => HValue::Float(r),
        Sql::Text(t) => HValue::Str(t),
        Sql::Blob(b) => HValue::Str(String::from_utf8_lossy(&b).into_owned()),
    }
}

fn stamp(json: &str, name: HValue, version: Sql) -> HResult<HValue> {
    let mut profile = hjson::parse_str(json).map_err(Internal)?;
    profile.set("__name", name).map_err(Internal)?;
    profile
        .set("__version", sql_to_h(version))
        .map_err(Internal)?;
    Ok(profile)
}

/// `fetch_profile_by_name`: the stored profile, stamped with `__name` and
/// `__version`, in stored member order.
pub fn fetch_profile_by_name(db: &Connection, name: &Value) -> HResult<Option<HValue>> {
    let row = db
        .query_row(
            "select profile_json, version from profiles where name = ?",
            [crate::hval::bind_string_param(name)?],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Sql>(1)?)),
        )
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other),
        })?;
    match row {
        None => Ok(None),
        Some((json, version)) => Ok(Some(stamp(&json, HValue::from_serde(name), version)?)),
    }
}

pub(crate) fn all_profiles_map(db: &Connection) -> HResult<HValue> {
    let mut statement =
        db.prepare("select name, profile_json, version from profiles order by name asc")?;
    let rows: Vec<(Sql, String, Sql)> = statement
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<_, _>>()?;
    let mut out = HValue::Obj(Vec::new());
    for (name, json, version) in rows {
        let name = sql_to_h(name);
        let key = name.concat_text();
        out.set(&key, stamp(&json, name, version)?)
            .map_err(Internal)?;
    }
    Ok(out)
}

pub fn list_profiles(app: &Arc<App>) -> HResult<Reply> {
    let out = all_profiles_map(&app.db())?;
    Ok(Reply::json(200, out.stringify()))
}

/// The name after `prefix` in `path`, the target without its query (C79,
/// #21: v0.9.7 names the profile `p?x=1`).
fn name_from(path: &str, prefix: &str) -> String {
    path.get(prefix.len()..).unwrap_or("").to_owned()
}

pub fn get_profile(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let name = name_from(req.route_path(), "/api/profiles/");
    if name.is_empty() {
        return Ok(Reply::json(400, r#"{"error":"profile name required"}"#));
    }
    match fetch_profile_by_name(&app.db(), &Value::String(name.clone()))? {
        None => Ok(Reply::value(
            404,
            &json!({"error": format!("no such profile: {name}")}),
        )),
        Some(profile) => Ok(Reply::json(200, profile.stringify())),
    }
}

fn typeof_is(value: Option<&Value>, object: bool) -> bool {
    match value {
        Some(Value::Object(_)) => object,
        Some(Value::Array(_)) => !object,
        _ => false,
    }
}

/// Hemlock `is_int_value`.
fn is_int(value: &Value) -> bool {
    hval::as_int(Some(value)).is_some()
}

fn num(value: &Value) -> f64 {
    value.as_f64().unwrap_or(f64::NAN)
}

/// `pin_error`.
pub fn pin_error(pin: Option<&Value>) -> HResult<Option<&'static str>> {
    let Some(pin) = pin else { return Ok(None) };
    if !pin.is_object() {
        return Ok(Some(
            "pin must be an object { node_id, gpus, port? } or null",
        ));
    }
    match opt(pin, "node_id")? {
        Some(Value::String(id)) if !id.is_empty() => {}
        _ => return Ok(Some("pin.node_id (string) is required")),
    }
    let Some(Value::Array(gpus)) = opt(pin, "gpus")? else {
        return Ok(Some("pin.gpus must be an array of GPU indices ([] = CPU)"));
    };
    for g in gpus {
        if !is_int(g) || num(g) < 0.0 || num(g) > 255.0 {
            return Ok(Some("pin.gpus must hold GPU indices (0-255)"));
        }
    }
    if let Some(port) = opt(pin, "port")?
        && (!is_int(port) || num(port) < 1024.0 || num(port) > 65535.0)
    {
        return Ok(Some("pin.port must be an integer 1024-65535"));
    }
    Ok(None)
}

/// `validate_profile(profile, is_put)`.
pub fn validate_profile(profile: &Value, is_put: bool) -> HResult<Option<String>> {
    if !profile.is_object() {
        return Ok(Some("profile must be a JSON object".into()));
    }
    let binary = opt(profile, "binary")?;
    if binary.is_none() && opt(profile, "intent")?.is_none() && opt(profile, "profile")?.is_some() {
        return Ok(Some(if is_put {
            "PUT takes the profile object itself, not { profile: {...} }; \
             send the inner object as the body"
                .into()
        } else {
            "profile is nested twice ({ profile: { profile: ... } })".into()
        }));
    }
    if let Some(binary) = binary
        && !binary.as_str().is_some_and(|b| KNOWN_BINARIES.contains(&b))
    {
        return Ok(Some(format!(
            "unknown binary '{}'; expected one of {}",
            concat(binary),
            KNOWN_BINARIES.join(", ")
        )));
    }
    if opt(profile, "intent")?.is_some() && !typeof_is(opt(profile, "intent")?, true) {
        return Ok(Some("intent must be an object".into()));
    }
    let flags = opt(profile, "extra_flags")?;
    if flags.is_some() && !typeof_is(flags, false) {
        return Ok(Some("extra_flags must be an array of strings".into()));
    }
    if let Some(error) = pin_error(opt(profile, "pin")?)? {
        return Ok(Some(error.into()));
    }
    if let Some(vram) = opt(profile, "vram_mb")?
        && (!is_int(vram) || num(vram) < 0.0)
    {
        return Ok(Some(
            "vram_mb must be a non-negative integer (MB the service needs, summed over its GPUs)"
                .into(),
        ));
    }
    if opt(profile, "share_group")?.is_some() {
        if binary.is_some_and(|b| b.as_str() != Some("llama-server")) {
            return Ok(Some("share_group is only for llama-server profiles".into()));
        }
        if let Some(error) = crate::lora_share::sharing_profile_error(profile)? {
            return Ok(Some(format!("share_group: {error}")));
        }
    }
    if binary.and_then(Value::as_str) == Some("local") {
        let name = opt(profile, "local_service")?.and_then(Value::as_str);
        if !name.is_some_and(valid_local_name) {
            return Ok(Some(
                "local profiles need local_service: the name of a service an agent \
                 declares ([a-z0-9][a-z0-9._-]{0,62})"
                    .into(),
            ));
        }
        if let Some(Value::Array(flags)) = flags
            && !flags.is_empty()
        {
            return Ok(Some(
                "local profiles take no extra_flags — the command line lives in the \
                 agent's declaration file, not in the profile"
                    .into(),
            ));
        }
        if let Some(port) = opt(profile, "default_port")?
            && (!is_int(port) || num(port) < 1024.0 || num(port) > 65535.0)
        {
            return Ok(Some("default_port must be an integer 1024-65535".into()));
        }
    }
    Ok(None)
}

fn exists(db: &Connection, sql: &str, key: Sql) -> HResult<bool> {
    Ok(db.prepare(sql)?.exists([key])?)
}

pub fn create_profile(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let Ok((tree, payload)) = parse_body(&req.body) else {
        return Ok(Reply::json(400, r#"{"error":"bad json"}"#));
    };
    let name = opt(&payload, "name")?;
    let profile = opt(&payload, "profile")?;
    let (Some(name), Some(profile)) = (name, profile) else {
        return Ok(Reply::json(400, r#"{"error":"name + profile required"}"#));
    };
    if let Some(invalid) = validate_profile(profile, false)? {
        return Ok(Reply::value(400, &json!({"error": invalid})));
    }
    let db = app.db();
    if exists(&db, "select name from profiles where name = ?", bind(name)?)? {
        return Ok(Reply::value(
            409,
            &json!({"error": format!("profile '{}' already exists; PUT to update", concat(name))}),
        ));
    }
    let stored = tree
        .field("profile")
        .map(HValue::stringify)
        .unwrap_or_default();
    let now = iso_now(&db)?;
    db.execute(
        "insert into profiles (name, profile_json, version, created_at, updated_at) \
         values (?, ?, 1, ?, ?)",
        (bind(name)?, stored, &now, &now),
    )?;
    let mut out = HValue::Obj(Vec::new());
    out.set("name", HValue::from_serde(name))
        .map_err(Internal)?;
    out.set("version", HValue::Int(1)).map_err(Internal)?;
    Ok(Reply::json(201, out.stringify()))
}

pub fn update_profile(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let name = name_from(req.route_path(), "/api/profiles/");
    if name.is_empty() {
        return Ok(Reply::json(400, r#"{"error":"profile name required"}"#));
    }
    let Ok((tree, profile)) = parse_body(&req.body) else {
        return Ok(Reply::json(400, r#"{"error":"bad json"}"#));
    };
    if profile.is_null() {
        return Ok(Reply::json(400, r#"{"error":"profile body required"}"#));
    }
    if let Some(invalid) = validate_profile(&profile, true)? {
        return Ok(Reply::value(400, &json!({"error": invalid})));
    }
    let db = app.db();
    let version: Option<Sql> = db
        .query_row(
            "select version from profiles where name = ?",
            [&name],
            |r| r.get(0),
        )
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other),
        })?;
    let Some(version) = version else {
        return Ok(Reply::value(
            404,
            &json!({"error": format!("no such profile: {name}")}),
        ));
    };
    let new_version = match version {
        Sql::Integer(v) => Sql::Integer(v + 1),
        Sql::Real(v) => Sql::Real(v + 1.0),
        _ => return Err(Internal("profile version is not a number".into())),
    };
    let now = iso_now(&db)?;
    db.execute(
        "update profiles set profile_json = ?, version = ?, updated_at = ? where name = ?",
        (tree.stringify(), &new_version, &now, &name),
    )?;
    let mut out = HValue::Obj(Vec::new());
    out.set("name", HValue::Str(name)).map_err(Internal)?;
    out.set("version", sql_to_h(new_version))
        .map_err(Internal)?;
    Ok(Reply::json(200, out.stringify()))
}

/// Node ids with an alive service of `name`, asking each fresh agent in
/// registry order (`cp_get_fast`). A malformed entry stops that agent's
/// loop, keeping what it had found.
async fn nodes_running(app: &Arc<App>, name: &str) -> HResult<Vec<String>> {
    let agents = list_all_agents(&app.db(), app.config.stale_node_seconds)?;
    let mut in_use = Vec::new();
    for (node_id, url) in agents {
        let Ok(response) = rpc::get_fast(app, &format!("{url}/services")).await else {
            continue;
        };
        if !rpc::is_2xx(&response) {
            continue;
        }
        let Ok((_, Value::Array(services))) = parse_body(&response.body) else {
            continue;
        };
        for s in &services {
            let (Ok(profile), Ok(alive)) = (opt(s, "profile"), opt(s, "alive")) else {
                break;
            };
            // C84 (#31): each node once, in the order first found.
            let node = concat(&node_id);
            if profile.and_then(Value::as_str) == Some(name)
                && alive == Some(&Value::Bool(true))
                && !in_use.contains(&node)
            {
                in_use.push(node);
            }
        }
    }
    Ok(in_use)
}

pub async fn delete_profile(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let name = name_from(req.route_path(), "/api/profiles/");
    if name.is_empty() {
        return Ok(Reply::json(400, r#"{"error":"profile name required"}"#));
    }
    let known = exists(
        &app.db(),
        "select name from profiles where name = ?",
        Sql::Text(name.clone()),
    )?;
    if !known {
        return Ok(Reply::value(
            404,
            &json!({"error": format!("no such profile: {name}")}),
        ));
    }
    let in_use = nodes_running(app, &name).await?;
    if !in_use.is_empty() {
        return Ok(Reply::value(
            409,
            &json!({"error": format!(
                "profile '{name}' has live services on: {}. Stop them first.",
                in_use.join(", ")
            )}),
        ));
    }
    app.db()
        .execute("delete from profiles where name = ?", [&name])?;
    Ok(Reply::json(204, ""))
}

pub fn list_aliases(app: &Arc<App>) -> HResult<Reply> {
    let db = app.db();
    let mut statement = db.prepare(
        "select alias_name, target_profile, created_at, updated_at \
         from profile_aliases order by alias_name",
    )?;
    let rows: Vec<HValue> = statement
        .query_map([], |r| {
            let mut fields = Vec::new();
            for (i, key) in ["alias_name", "target_profile", "created_at", "updated_at"]
                .into_iter()
                .enumerate()
            {
                fields.push((key.to_owned(), sql_to_h(r.get::<_, Sql>(i)?)));
            }
            Ok(HValue::Obj(fields))
        })?
        .collect::<Result<_, _>>()?;
    Ok(Reply::json(200, HValue::Arr(rows).stringify()))
}

pub fn upsert_alias(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let (_, payload) = parse_body(&req.body)?;
    let alias = opt(&payload, "alias_name")?;
    let target = opt(&payload, "target_profile")?;
    let empty = Value::String(String::new());
    let (Some(alias), Some(target)) = (
        alias.filter(|a| **a != empty),
        target.filter(|t| **t != empty),
    ) else {
        return Ok(Reply::value(
            400,
            &json!({"error": "alias_name + target_profile required"}),
        ));
    };
    let db = app.db();
    if !exists(&db, "select 1 from profiles where name = ?", bind(target)?)? {
        return Ok(Reply::value(
            422,
            &json!({"error": format!(
                "no profile named '{}' — alias must point at an existing profile",
                concat(target)
            )}),
        ));
    }
    if alias == target {
        return Ok(Reply::value(
            422,
            &json!({"error": "alias_name == target_profile is a no-op"}),
        ));
    }
    if exists(&db, "select 1 from profiles where name = ?", bind(alias)?)? {
        return Ok(Reply::value(
            422,
            &json!({"error": format!(
                "alias '{}' shadows an existing profile name",
                concat(alias)
            )}),
        ));
    }
    let now = iso_now(&db)?;
    db.execute(
        "insert into profile_aliases (alias_name, target_profile, created_at, updated_at) \
         values (?, ?, ?, ?) on conflict(alias_name) do update set \
         target_profile=excluded.target_profile, updated_at=excluded.updated_at",
        (bind(alias)?, bind(target)?, &now, &now),
    )?;
    let mut out = HValue::Obj(Vec::new());
    out.set("alias_name", HValue::from_serde(alias))
        .map_err(Internal)?;
    out.set("target_profile", HValue::from_serde(target))
        .map_err(Internal)?;
    Ok(Reply::json(200, out.stringify()))
}

pub fn delete_alias(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let alias = name_from(req.route_path(), "/api/profile-aliases/");
    if alias.is_empty() {
        return Ok(Reply::json(400, r#"{"error":"alias name required"}"#));
    }
    app.db()
        .execute("delete from profile_aliases where alias_name = ?", [&alias])?;
    Ok(Reply::json(204, ""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation_messages_follow_release_order() {
        let check = |v: Value, put| validate_profile(&v, put).unwrap();
        assert_eq!(
            check(json!([1]), false).unwrap(),
            "profile must be a JSON object"
        );
        assert!(
            check(json!({"profile": {}}), true)
                .unwrap()
                .starts_with("PUT takes")
        );
        assert!(
            check(json!({"profile": {}}), false)
                .unwrap()
                .starts_with("profile is nested")
        );
        assert_eq!(
            check(json!({"binary": 5}), false).unwrap(),
            "unknown binary '5'; expected one of llama-server, sd-server, whisper-server, piper, local"
        );
        assert_eq!(
            check(json!({"intent": []}), false).unwrap(),
            "intent must be an object"
        );
        assert_eq!(
            check(json!({"pin": {"node_id": "n", "gpus": [0, 256]}}), false).unwrap(),
            "pin.gpus must hold GPU indices (0-255)"
        );
        assert_eq!(
            check(
                json!({"pin": {"node_id": "n", "gpus": [], "port": 80}}),
                false
            )
            .unwrap(),
            "pin.port must be an integer 1024-65535"
        );
        assert!(
            check(json!({"vram_mb": 1.5}), false)
                .unwrap()
                .starts_with("vram_mb")
        );
        assert_eq!(
            check(json!({"binary": "sd-server", "share_group": "g"}), false).unwrap(),
            "share_group is only for llama-server profiles"
        );
        assert!(
            check(json!({"binary": "local"}), false)
                .unwrap()
                .starts_with("local profiles need")
        );
        assert_eq!(
            check(
                json!({"binary": "local", "local_service": "v", "default_port": 80}),
                false
            )
            .unwrap(),
            "default_port must be an integer 1024-65535"
        );
        assert_eq!(
            check(json!({"binary": "llama-server", "x": 1}), false),
            None
        );
    }
}
