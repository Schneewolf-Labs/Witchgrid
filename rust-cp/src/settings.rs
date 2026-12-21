//! Runtime settings and the config snapshot, following v0.9.7
//! `cp/cp.hml` (`setting_get`, `setting_set`, `handle_list_settings`,
//! `handle_get_config`, `SETTING_KEYS_ALLOWED`, `handle_update_settings`).
//!
//! Values are stored as text. In v0.9.7 only two consumers read a setting
//! at runtime: the DB backup loop (`db_backup_*`, [`crate::backup`]) and
//! `POST /api/hf/discover` (`hf_trusted_authors`, read per request through
//! [`setting_get`]). Every other knob (stale window, measure uptime, auth,
//! bind) is environment-only and read at startup by [`crate::config`].

use std::sync::Arc;

use rusqlite::Connection;

use crate::App;
use crate::config::WITCHGRID_VERSION;
use crate::db::iso_now;
use crate::hjson::{self, HValue};
use crate::http::{Reply, Req};
use crate::hval::{HResult, Internal};

/// Keys `PUT /api/settings` may write; everything else is skipped.
pub const SETTING_KEYS_ALLOWED: [&str; 4] = [
    "db_backup_interval_min",
    "db_backup_dir",
    "db_backup_keep",
    "hf_trusted_authors",
];

/// `setting_get(key, default)`.
pub fn setting_get(db: &Connection, key: &str, default: &str) -> HResult<String> {
    let value: Option<rusqlite::types::Value> = db
        .query_row("select value from cp_settings where key = ?", [key], |r| {
            r.get(0)
        })
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other),
        })?;
    Ok(match value {
        None => default.to_owned(),
        Some(cell) => sql_text(cell),
    })
}

fn sql_text(cell: rusqlite::types::Value) -> String {
    crate::hval::concat(&crate::hval::from_sql(cell))
}

/// `setting_set(key, value)`: upsert with a fresh `updated_at`.
pub fn setting_set(db: &Connection, key: &str, value: &str) -> HResult<()> {
    db.execute(
        "insert into cp_settings (key, value, updated_at) values (?, ?, ?) \
         on conflict(key) do update set value=excluded.value, updated_at=excluded.updated_at",
        (key, value, iso_now(db)?),
    )?;
    Ok(())
}

fn rows(db: &Connection, sql: &str) -> HResult<Vec<Vec<HValue>>> {
    let mut statement = db.prepare(sql)?;
    let width = statement.column_count();
    let rows = statement
        .query_map([], |row| {
            (0..width)
                .map(|i| row.get::<_, rusqlite::types::Value>(i).map(sql_value))
                .collect::<Result<Vec<_>, _>>()
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// A SQLite cell as the Hemlock row object holds it.
pub fn sql_value(cell: rusqlite::types::Value) -> HValue {
    use rusqlite::types::Value as Sql;
    match cell {
        Sql::Null => HValue::Null,
        Sql::Integer(i) => HValue::Int(i),
        Sql::Real(r) => HValue::Float(r),
        Sql::Text(t) => HValue::Str(t),
        Sql::Blob(b) => HValue::Str(String::from_utf8_lossy(&b).into_owned()),
    }
}

/// `GET /api/settings`: `{key: {value, updated_at}}` in key order.
pub fn list_settings(app: &Arc<App>) -> HResult<Reply> {
    let mut out = HValue::Obj(Vec::new());
    for row in rows(
        &app.db(),
        "select key, value, updated_at from cp_settings order by key",
    )? {
        let [key, value, updated_at] =
            <[HValue; 3]>::try_from(row).map_err(|_| Internal("cp_settings row shape".into()))?;
        let entry = HValue::Obj(vec![
            ("value".into(), value),
            ("updated_at".into(), updated_at),
        ]);
        out.set(&key.concat_text(), entry).map_err(Internal)?;
    }
    Ok(Reply::json(200, out.stringify()).header("content-type", "application/json"))
}

/// `GET /api/config`: the editable settings plus the env-derived knobs.
/// The secret itself is never exposed, only whether auth is on.
pub fn get_config(app: &Arc<App>) -> HResult<Reply> {
    let db = app.db();
    let mut settings = HValue::Obj(Vec::new());
    for row in rows(&db, "select key, value from cp_settings order by key")? {
        let [key, value] =
            <[HValue; 2]>::try_from(row).map_err(|_| Internal("cp_settings row shape".into()))?;
        settings.set(&key.concat_text(), value).map_err(Internal)?;
    }
    let auth = &app.config.auth;
    let cfg = HValue::Obj(vec![
        ("version".into(), HValue::Str(WITCHGRID_VERSION.into())),
        ("host".into(), HValue::Str(app.config.host.clone())),
        ("port".into(), HValue::Int(i64::from(app.config.port))),
        (
            "auth_enabled".into(),
            HValue::Bool(!auth.shared_secret.is_empty()),
        ),
        ("auth_protect_read".into(), HValue::Bool(auth.protect_read)),
        (
            "auth_protect_inference".into(),
            HValue::Bool(auth.protect_inference),
        ),
        (
            "stale_node_seconds".into(),
            HValue::Int(app.config.stale_node_seconds),
        ),
        (
            "hf_trusted_authors".into(),
            HValue::Str(setting_get(&db, "hf_trusted_authors", "")?),
        ),
        ("settings".into(), settings),
    ]);
    Ok(Reply::json(200, cfg.stringify()).header("content-type", "application/json"))
}

/// The allowed `(key, "" + value)` writes of a `PUT /api/settings` body, in
/// body order. Duplicate members are each written with the first value, as
/// the release's `payload.keys()` / `payload[k]` do. A non-object body
/// throws (500).
pub fn settings_updates(payload: &HValue) -> Result<Vec<(String, String)>, String> {
    let HValue::Obj(fields) = payload else {
        return Err(format!(
            "keys() requires an object (got {})",
            crate::hrt::type_name(payload)
        ));
    };
    Ok(fields
        .iter()
        .filter(|(key, _)| SETTING_KEYS_ALLOWED.contains(&key.as_str()))
        .map(|(key, _)| {
            let first = payload.get(key).unwrap_or(&HValue::Null);
            (key.clone(), first.concat_text())
        })
        .collect())
}

/// `PUT /api/settings {key: value, …}` → `{updated: [keys]}`.
pub fn update_settings(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let payload = hjson::parse_str(&req.body).map_err(Internal)?;
    let updates = settings_updates(&payload).map_err(Internal)?;
    let db = app.db();
    let mut updated = Vec::new();
    for (key, value) in updates {
        setting_set(&db, &key, &value)?;
        updated.push(HValue::Str(key));
    }
    let body = HValue::Obj(vec![("updated".into(), HValue::Arr(updated))]);
    Ok(Reply::json(200, body.stringify()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updates_follow_allowlist_order_and_concat_rules() {
        let payload = hjson::parse_str(
            r#"{"hf_trusted_authors":" A ,b","bogus":1,"db_backup_keep":5,
                "db_backup_dir":{"a":[1,2.5]},"db_backup_interval_min":null,
                "db_backup_keep":"x","db_backup_last_at":"t"}"#,
        )
        .unwrap();
        assert_eq!(
            settings_updates(&payload).unwrap(),
            vec![
                ("hf_trusted_authors".into(), " A ,b".into()),
                ("db_backup_keep".into(), "5".into()),
                ("db_backup_dir".into(), r#"{"a":[1,2.5]}"#.into()),
                ("db_backup_interval_min".into(), "null".into()),
                ("db_backup_keep".into(), "5".into()),
            ]
        );
        for body in ["[1]", "5", "null", "\"s\"", "true"] {
            assert!(settings_updates(&hjson::parse_str(body).unwrap()).is_err());
        }
        let bools = hjson::parse_str(r#"{"db_backup_keep":true,"db_backup_dir":1.5}"#).unwrap();
        assert_eq!(
            settings_updates(&bools).unwrap(),
            vec![
                ("db_backup_keep".into(), "true".into()),
                ("db_backup_dir".into(), "1.5".into()),
            ]
        );
    }

    #[test]
    fn setting_get_set_and_seed() {
        let db = Connection::open_in_memory().unwrap();
        crate::db::init(&db).unwrap();
        assert_eq!(
            setting_get(&db, "hf_trusted_authors", "").unwrap(),
            "bartowski,mradermacher,TheBloke,unsloth,QuantFactory,lmstudio-community"
        );
        assert_eq!(setting_get(&db, "missing", "dflt").unwrap(), "dflt");
        setting_set(&db, "db_backup_keep", "7").unwrap();
        crate::db::init(&db).unwrap();
        assert_eq!(setting_get(&db, "db_backup_keep", "").unwrap(), "7");
        let keys: Vec<String> = db
            .prepare("select key from cp_settings order by rowid")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            keys,
            crate::db::DEFAULT_SETTINGS
                .iter()
                .map(|(k, _)| k.to_string())
                .collect::<Vec<_>>()
        );
    }
}
