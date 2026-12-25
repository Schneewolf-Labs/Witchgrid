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
use crate::config::VERSION;
use crate::db::iso_now;
use crate::hjson::{self, HValue};
use crate::http::{Reply, Req};
use crate::hval::{HResult, Internal};

/// Keys `PUT /api/settings` may write (each checked by [`check_setting`]).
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
        ("version".into(), HValue::Str(VERSION.into())),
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

/// Keys the CP stamps itself after each backup. A `PUT /api/settings` body
/// may carry them (the dashboard's export, `GET /api/config` `settings`,
/// lists every row, and its import PUTs that file back), but they are
/// skipped, never written, and not listed in `updated`.
pub const SETTING_KEYS_READ_ONLY: [&str; 2] = ["db_backup_last_at", "db_backup_last_path"];

/// `_auth_token`: the body fallback for the bearer ([`crate::auth`]), not a
/// setting. Skipped like the read-only keys.
const AUTH_TOKEN_KEY: &str = "_auth_token";

/// Largest value either integer setting takes: the CP (and a v0.9.7 CP
/// rolled back onto the same database) reads both with `i32(text)`.
pub const SETTING_INT_MAX: i64 = i32::MAX as i64;

/// An integer setting value: a JSON integer, or a string of ASCII digits
/// (what the dashboard sends, `String(parseInt(…))`). No sign, spaces,
/// fraction or exponent, so the stored text reads back as exactly this
/// number under `i32(text)`.
fn setting_int(value: &HValue) -> Option<i64> {
    match value {
        HValue::Int(i) => Some(*i),
        HValue::Str(s)
            if !s.is_empty() && s.len() <= 10 && s.bytes().all(|b| b.is_ascii_digit()) =>
        {
            s.parse().ok()
        }
        _ => None,
    }
}

/// The check each writable key gets, matching how the CP reads it (C72,
/// issue #50):
/// - `db_backup_interval_min`: an integer 0 to i32 max. The backup loop
///   reads it with `i32()` every pass; below 1 it is off, so 0 is the one
///   "off" value and negatives are refused. An unparsable value ended the
///   loop for the life of the process.
/// - `db_backup_keep`: an integer 1 to i32 max, read with `i32()` after
///   each backup (below 1 acted as 1; an unparsable value ended the loop).
/// - `db_backup_dir`: a string passing [`crate::backup::safe_dir_path`]
///   (1-256 characters of `[A-Za-z0-9/._-]`); the loop refuses any other
///   directory, so storing one only disables backups silently.
/// - `hf_trusted_authors`: a string (comma-separated handles, split and
///   trimmed by `POST /api/hf/discover`; empty trusts nobody).
pub fn check_setting(key: &str, value: &HValue) -> Result<(), String> {
    let int_in = |min: i64| setting_int(value).filter(|n| (min..=SETTING_INT_MAX).contains(n));
    let ok = match key {
        "db_backup_interval_min" => int_in(0).is_some(),
        "db_backup_keep" => int_in(1).is_some(),
        "db_backup_dir" => matches!(value, HValue::Str(dir) if crate::backup::safe_dir_path(dir)),
        "hf_trusted_authors" => matches!(value, HValue::Str(_)),
        _ => return Err(format!("not a writable setting: {key}")),
    };
    if ok {
        return Ok(());
    }
    Err(match key {
        "db_backup_interval_min" => {
            format!("{key} must be an integer 0-{SETTING_INT_MAX} (minutes; 0 disables backups)")
        }
        "db_backup_keep" => format!("{key} must be an integer 1-{SETTING_INT_MAX}"),
        "db_backup_dir" => format!("{key} must be 1-256 characters of A-Z a-z 0-9 / . - _"),
        _ => format!("{key} must be a string"),
    })
}

/// What a valid `PUT /api/settings` body asks for.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SettingsUpdate {
    /// The `(key, "" + value)` writes, in body order.
    pub writes: Vec<(String, String)>,
    /// Keys the CP does not know, in body order: skipped, as in v0.9.7,
    /// but reported (C72).
    pub ignored: Vec<String>,
}

/// A `PUT /api/settings` body as writes and ignored keys, or the reason it
/// is refused (a 400; nothing is written). Fixed release defects (C72,
/// issue #50): v0.9.7 stores any JSON value as its text, writes a duplicate
/// member twice with its first value, drops unknown keys without saying so
/// and throws (500) on a non-object body. Here the body must be an object,
/// every writable member is checked before anything is written
/// ([`check_setting`]) and a key given twice refuses the whole request.
/// Unknown keys are still skipped, as the dashboard's import relies on
/// ("applies recognized keys and skips the rest"), and listed in
/// [`SettingsUpdate::ignored`]; [`SETTING_KEYS_READ_ONLY`] and `_auth_token`
/// are known and skipped as before, unlisted. Accepted values are stored as
/// the release stores them.
pub fn settings_updates(payload: &HValue) -> Result<SettingsUpdate, String> {
    let HValue::Obj(fields) = payload else {
        return Err("body must be a JSON object".to_owned());
    };
    let mut seen: Vec<&str> = Vec::new();
    let mut update = SettingsUpdate::default();
    for (key, value) in fields {
        if seen.contains(&key.as_str()) {
            return Err(format!("duplicate setting: {key}"));
        }
        seen.push(key);
        if key == AUTH_TOKEN_KEY || SETTING_KEYS_READ_ONLY.contains(&key.as_str()) {
            continue;
        }
        if !SETTING_KEYS_ALLOWED.contains(&key.as_str()) {
            update.ignored.push(key.clone());
            continue;
        }
        check_setting(key, value)?;
        update.writes.push((key.clone(), value.concat_text()));
    }
    Ok(update)
}

fn bad_request(message: String) -> Reply {
    Reply::json(
        400,
        HValue::Obj(vec![("error".into(), HValue::Str(message))]).stringify(),
    )
}

/// `PUT /api/settings {key: value, …}` → `{updated: [keys]}`, plus
/// `ignored: [keys]` when the body had keys the CP does not know (omitted
/// otherwise, so a fully known body gets v0.9.7's exact reply), or a 400
/// `{error}` with nothing written.
pub fn update_settings(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let Ok(payload) = hjson::parse_str(&req.body) else {
        return Ok(bad_request("bad json".into()));
    };
    let update = match settings_updates(&payload) {
        Ok(update) => update,
        Err(message) => return Ok(bad_request(message)),
    };
    let mut db = app.db();
    let tx = db.transaction()?;
    let mut updated = Vec::new();
    for (key, value) in update.writes {
        setting_set(&tx, &key, &value)?;
        updated.push(HValue::Str(key));
    }
    tx.commit()?;
    let mut body = vec![("updated".into(), HValue::Arr(updated))];
    if !update.ignored.is_empty() {
        let ignored = update.ignored.into_iter().map(HValue::Str).collect();
        body.push(("ignored".into(), HValue::Arr(ignored)));
    }
    Ok(Reply::json(200, HValue::Obj(body).stringify()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The writes alone, for bodies without unknown keys.
    fn updates(body: &str) -> Result<Vec<(String, String)>, String> {
        settings_updates(&hjson::parse_str(body).unwrap()).map(|u| {
            assert_eq!(u.ignored, Vec::<String>::new(), "{body}");
            u.writes
        })
    }

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn valid_bodies_are_written_in_body_order_as_text_c72() {
        assert_eq!(
            updates(
                r#"{"hf_trusted_authors":" A ,b","db_backup_keep":5,"db_backup_dir":"./bk",
                    "db_backup_interval_min":"0"}"#
            ),
            Ok(pairs(&[
                ("hf_trusted_authors", " A ,b"),
                ("db_backup_keep", "5"),
                ("db_backup_dir", "./bk"),
                ("db_backup_interval_min", "0"),
            ]))
        );
        assert_eq!(updates("{}"), Ok(vec![]));
        // The bounds themselves.
        assert_eq!(
            updates(r#"{"db_backup_interval_min":2147483647,"db_backup_keep":"1"}"#),
            Ok(pairs(&[
                ("db_backup_interval_min", "2147483647"),
                ("db_backup_keep", "1"),
            ]))
        );
        let long = format!(r#"{{"db_backup_dir":"{}"}}"#, "a".repeat(256));
        assert_eq!(updates(&long).unwrap().len(), 1);
        assert_eq!(
            updates(r#"{"hf_trusted_authors":""}"#),
            Ok(pairs(&[("hf_trusted_authors", "")]))
        );
    }

    #[test]
    fn the_dashboard_bodies_are_accepted_c72() {
        // dashboard/settings.html save(): String(parseInt(…)) for the
        // integers, the directory as typed (or ./backups).
        assert_eq!(
            updates(
                r#"{"db_backup_interval_min":"0","db_backup_dir":"./backups","db_backup_keep":"24"}"#
            ),
            Ok(pairs(&[
                ("db_backup_interval_min", "0"),
                ("db_backup_dir", "./backups"),
                ("db_backup_keep", "24"),
            ]))
        );
        // saveTrusted(): the trimmed, comma-joined list.
        assert_eq!(
            updates(r#"{"hf_trusted_authors":"bartowski,mradermacher,unsloth"}"#),
            Ok(pairs(&[(
                "hf_trusted_authors",
                "bartowski,mradermacher,unsloth"
            )]))
        );
        // importConfig() of an exportConfig() file (`GET /api/config`
        // `settings`, every row): the stamps are skipped, not refused.
        assert_eq!(
            updates(
                r#"{"db_backup_dir":"./backups","db_backup_interval_min":"60","db_backup_keep":"24",
                    "db_backup_last_at":"2026-12-23 10:00:00",
                    "db_backup_last_path":"./backups/witchgrid.db.bak.1797814940641",
                    "hf_trusted_authors":"bartowski,unsloth"}"#
            ),
            Ok(pairs(&[
                ("db_backup_dir", "./backups"),
                ("db_backup_interval_min", "60"),
                ("db_backup_keep", "24"),
                ("hf_trusted_authors", "bartowski,unsloth"),
            ]))
        );
        // importConfig() of a file with a key no CP knows (the exact body of
        // dashboard_browser.py `a_settings_import`): applied, key ignored.
        assert_eq!(
            settings_updates(
                &hjson::parse_str(
                    r#"{"db_backup_keep":"9","db_backup_dir":"./bk-import","unknown_key":"x"}"#
                )
                .unwrap()
            ),
            Ok(SettingsUpdate {
                writes: pairs(&[("db_backup_keep", "9"), ("db_backup_dir", "./bk-import")]),
                ignored: vec!["unknown_key".into()],
            })
        );
        // The bearer's body fallback is not a setting.
        assert_eq!(
            updates(r#"{"_auth_token":"s","hf_trusted_authors":"a"}"#),
            Ok(pairs(&[("hf_trusted_authors", "a")]))
        );
    }

    #[test]
    fn bad_bodies_are_refused_whole_c72() {
        for body in ["[1]", "5", "null", "\"s\"", "true", "[]"] {
            assert_eq!(
                updates(body),
                Err("body must be a JSON object".into()),
                "{body}"
            );
        }
        // Unknown keys are skipped and listed, their values unchecked; a
        // bad known value still refuses the body.
        assert_eq!(
            settings_updates(
                &hjson::parse_str(r#"{"zz":1,"db_backup_keep":"5","bogus":{"a":[1]},"x":null}"#)
                    .unwrap()
            ),
            Ok(SettingsUpdate {
                writes: pairs(&[("db_backup_keep", "5")]),
                ignored: vec!["zz".into(), "bogus".into(), "x".into()],
            })
        );
        assert_eq!(
            settings_updates(&hjson::parse_str(r#"{"bogus":1,"db_backup_keep":"0"}"#).unwrap()),
            Err("db_backup_keep must be an integer 1-2147483647".into())
        );
        assert_eq!(
            updates(r#"{"bogus":1,"bogus":2}"#),
            Err("duplicate setting: bogus".into())
        );
        assert_eq!(
            updates(r#"{"db_backup_keep":"1","db_backup_keep":"2"}"#),
            Err("duplicate setting: db_backup_keep".into())
        );
        assert_eq!(
            updates(r#"{"db_backup_last_at":"x","db_backup_last_at":"y"}"#),
            Err("duplicate setting: db_backup_last_at".into())
        );
        let interval =
            "db_backup_interval_min must be an integer 0-2147483647 (minutes; 0 disables backups)";
        let keep = "db_backup_keep must be an integer 1-2147483647";
        let dir = "db_backup_dir must be 1-256 characters of A-Z a-z 0-9 / . - _";
        let authors = "hf_trusted_authors must be a string";
        for (value, why) in [
            ("null", interval),
            ("-1", interval),
            ("\"-1\"", interval),
            ("\"1.9\"", interval),
            ("1.5", interval),
            ("\" 2\"", interval),
            ("\"\"", interval),
            ("\"soon\"", interval),
            ("true", interval),
            ("[1]", interval),
            ("2147483648", interval),
            ("\"2147483648\"", interval),
            ("\"99999999999\"", interval),
            ("-1e400", interval),
        ] {
            let body = format!(r#"{{"db_backup_interval_min":{value}}}"#);
            assert_eq!(updates(&body), Err(why.into()), "{body}");
        }
        for value in ["0", "\"0\"", "-3", "\"x\"", "true", "{}"] {
            let body = format!(r#"{{"db_backup_keep":{value}}}"#);
            assert_eq!(updates(&body), Err(keep.into()), "{body}");
        }
        let too_long = format!("\"{}\"", "b".repeat(257));
        for value in [
            "\"\"",
            "\"bad dir!\"",
            "\"./bk\u{e9}\"",
            "\"\\u00e9\\n\"",
            "\"x'; drop table nodes; --\"",
            too_long.as_str(),
            "1.5",
            "{\"a\":[1,2.5]}",
            "null",
        ] {
            let body = format!(r#"{{"db_backup_dir":{value}}}"#);
            assert_eq!(updates(&body), Err(dir.into()), "{body}");
        }
        for value in ["null", "5", "[\"a\"]", "{}", "false"] {
            let body = format!(r#"{{"hf_trusted_authors":{value}}}"#);
            assert_eq!(updates(&body), Err(authors.into()), "{body}");
        }
        // A bad member anywhere refuses the good ones before it.
        assert_eq!(
            updates(r#"{"hf_trusted_authors":"a","db_backup_keep":true}"#),
            Err(keep.into())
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
