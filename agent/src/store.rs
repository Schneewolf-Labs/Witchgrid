use crate::profile::{fingerprint, read_stored_operational};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::path::Path;
use witchgrid_agent::inventory::vram_storage::read_vram;

const COLUMNS: &str = "select id, profile, model_path, pid, port, log_path, args_json, started_at,
    profile_version, profile_json, gpus_json, state, restart_count, stopped_at, share_role,
    cast(strftime('%s', started_at) as integer),
    cast(strftime('%s','now') - strftime('%s', started_at) as integer), tensor_split_json, share_key,
    rowid, vram_json, vram_measured_at from services";
const ROWS: &str = "select id, profile, model_path, pid, port, log_path, args_json, started_at,
    profile_version, profile_json, gpus_json, state, restart_count, stopped_at, share_role,
    cast(strftime('%s', started_at) as integer),
    cast(strftime('%s','now') - strftime('%s', started_at) as integer), tensor_split_json, share_key,
    rowid, vram_json, vram_measured_at from services where state in ('running', 'failed', 'stopped') order by started_at desc, rowid desc";

/// v0.9.7 `ADOPTION_HISTORY_DAYS`: terminal rows older than this are pruned.
pub const ADOPTION_HISTORY_DAYS: u32 = 7;

/// v0.9.7 `prune_service_history` candidates: terminal rows superseded by a
/// running row of the same profile name, or older than the history window.
const PRUNE_CANDIDATES: &str = "select id, pid, state, profile_json, share_role,
    (strftime('%s','now') - strftime('%s', coalesce(stopped_at, started_at)))
    from services where state in ('dead', 'stopped', 'failed')
    and (profile in (select profile from services where state = 'running')
    or started_at < datetime('now', ?)) order by rowid";

/// One `prune_service_history` candidate.
#[derive(Debug)]
pub struct PruneCandidate {
    pub id: String,
    pub pid: i32,
    pub state: String,
    pub profile: Option<String>,
    pub shared: Option<String>,
    /// Seconds since `coalesce(stopped_at, started_at)`.
    pub since: Option<i64>,
}

/// v0.9.7 binds `profile.__version` as-is: an integer or bool as INTEGER,
/// a float as REAL, a string as TEXT, null (or absent) as NULL; the column's
/// INTEGER affinity then turns `"7"`, `3.0` and `1e3` into integers.
/// Objects and arrays are refused before launch (see the create path).
pub fn version_param(version: &Value) -> rusqlite::types::Value {
    use rusqlite::types::Value as Sql;
    match version {
        Value::Bool(flag) => Sql::Integer(i64::from(*flag)),
        Value::Number(number) => match number.as_i64() {
            Some(integer) => Sql::Integer(integer),
            None => number.as_f64().map_or(Sql::Null, Sql::Real),
        },
        Value::String(text) => Sql::Text(text.clone()),
        Value::Null | Value::Array(_) | Value::Object(_) => Sql::Null,
    }
}

/// A float the way v0.9.7 writes it in JSON: an integral value within i64
/// prints without a point (`3.0` → `3`, `1e3` → `1000`).
fn hemlock_float(value: f64) -> Value {
    // i64::MIN..=i64::MAX as f64 rounds the upper bound up, so it is exclusive.
    if value.fract() == 0.0
        && (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&value)
    {
        #[allow(clippy::cast_possible_truncation)]
        return json!(value as i64);
    }
    json!(value)
}

/// The create response's `profile_version`: v0.9.7 echoes the profile value
/// (bools and strings unchanged, floats in its number spelling).
pub fn version_echo(version: &Value) -> Value {
    match version {
        Value::Number(number) if number.as_i64().is_none() => {
            number.as_f64().map_or(Value::Null, hemlock_float)
        }
        Value::Array(_) | Value::Object(_) => Value::Null,
        other => other.clone(),
    }
}

/// `"" + profile_version` in v0.9.7 log lines: `null`, the integer, the
/// text, or a REAL in Hemlock's `%.15g` string spelling.
pub fn version_text(version: &Value) -> String {
    match version {
        Value::Null => "null".to_owned(),
        Value::String(text) => text.clone(),
        Value::Number(number) => match (number.as_i64(), number.as_f64()) {
            (Some(integer), _) => integer.to_string(),
            (None, Some(real)) => crate::hjson::concat_float(real),
            (None, None) => number.to_string(),
        },
        other => other.to_string(),
    }
}

/// The listing's `profile_version`: whatever the column holds.
fn version_from_column(column: rusqlite::types::ValueRef<'_>) -> Value {
    use rusqlite::types::ValueRef;
    match column {
        ValueRef::Integer(integer) => json!(integer),
        ValueRef::Real(real) => hemlock_float(real),
        ValueRef::Text(text) => json!(String::from_utf8_lossy(text)),
        ValueRef::Null | ValueRef::Blob(_) => Value::Null,
    }
}

#[derive(Debug)]
pub struct Row {
    pub id: String,
    pub name: String,
    pub model: String,
    pub pid: i32,
    pub port: u16,
    pub log: String,
    pub argv: String,
    pub started_at: String,
    /// `profile_version` as read back (column storage class kept).
    pub version: Value,
    pub profile: Option<String>,
    pub gpus: Option<String>,
    pub state: String,
    pub restarts: u32,
    pub stopped_at: Option<String>,
    pub shared: Option<String>,
    pub started_epoch: Option<i64>,
    pub uptime: Option<i64>,
    pub tensor_split: Option<String>,
    pub share_key: Option<String>,
    /// SQLite insertion order; v0.9.7's reconcile scans rows in this order.
    pub rowid: i64,
    /// Last `measure_services` result for this row (`vram_json`,
    /// `vram_measured_at`); a value of another storage class reads as NULL.
    pub vram: Option<String>,
    pub vram_measured_at: Option<String>,
}

/// What a supported row runs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RowKind {
    Local,
    /// A `llama-server` or `sd-server` row, including a shared-LoRA server.
    Engine,
    /// A shared-LoRA member: a proxy inside the agent (pid = the agent's).
    Member,
}

impl Row {
    /// The stored profile of a row Rust supervises: `local`, a llama/sd
    /// engine row, a shared-LoRA server (a llama-server row whose profile
    /// the agent synthesized) or a shared-LoRA member.
    pub fn supported_profile(&self) -> Option<(RowKind, Value)> {
        let profile = read_stored_operational(self.profile.as_deref()?).ok()?;
        match self.shared.as_deref() {
            None => {}
            Some("member") => return Some((RowKind::Member, profile)),
            Some("server") => {
                let server = profile["binary"] == "llama-server"
                    && crate::lora_share::is_shared_server_profile(&profile);
                return server.then_some((RowKind::Engine, profile));
            }
            Some(_) => return None,
        }
        if self.matches_local_profile(&profile) {
            return Some((RowKind::Local, profile));
        }
        let engine = matches!(
            profile["binary"].as_str(),
            Some("llama-server" | "sd-server" | "sabrewing")
        );
        (engine && self.shared.is_none() && !crate::engine::is_sharing(&profile))
            .then_some((RowKind::Engine, profile))
    }

    fn matches_local_profile(&self, profile: &Value) -> bool {
        let Some(service) = profile["local_service"].as_str() else {
            return false;
        };
        self.shared.is_none()
            && profile["binary"] == "local"
            && self.model == format!("local:{service}")
    }

    pub fn placement_gpus(&self) -> serde_json::Result<Vec<u32>> {
        self.gpus
            .as_deref()
            .map_or_else(|| Ok(Vec::new()), serde_json::from_str)
    }

    pub fn public(&self, state: &str, alive: bool, binary: &Value) -> Value {
        let gpus = self.placement_gpus().unwrap_or_default();
        let mut value = self.created();
        value["device"] = json!(if gpus.is_empty() { "cpu" } else { "gpu" });
        value["gpus"] = json!(gpus);
        value["state"] = json!(state);
        value["binary"] = binary.clone();
        value["alive"] = json!(alive);
        value["uptime_s"] = json!(self.uptime);
        let profile_fp = self
            .profile
            .as_deref()
            .and_then(|profile| fingerprint(profile).ok())
            .unwrap_or_default();
        value["profile_fp"] = json!(profile_fp);
        // v0.9.7 `list_services`: the persisted measurement, `{}`/0 when
        // never measured or unreadable (`parse_or_null(vram_json) ?? {}`).
        let persisted = read_vram(self.vram.as_deref(), self.vram_measured_at.as_deref())
            .map(|vram| (json!(vram.vram_mb), vram.vram_total_mb))
            .unwrap_or_else(|_| (json!({}), 0));
        value["vram_mb"] = persisted.0;
        value["vram_total_mb"] = json!(persisted.1);
        value["vram_measured_at"] = json!(self.vram_measured_at);
        if state == "stopping" {
            value["stopped_at"] = json!(self.stopped_at);
        }
        value
    }

    pub fn created(&self) -> Value {
        json!({
            "id": self.id, "profile": self.name, "model_path": self.model,
            "pid": self.pid, "port": self.port, "log_path": self.log,
            "started_at": self.started_at, "profile_version": self.version,
        })
    }
}

pub struct Store(pub Connection);

impl Store {
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        let db = Connection::open(path)?;
        // v0.9.7 `main`: the same concurrency and durability pragmas.
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "synchronous", "NORMAL")?;
        migrate(&db)?;
        db.prepare(ROWS)?;
        Ok(Self(db))
    }

    /// v0.9.7 `agent_setting_set(db, "node_id", node_id)` at boot; the
    /// release's watchdog compares a profile's pin with it.
    pub fn record_node_id(&self, node: &str) -> rusqlite::Result<()> {
        self.set_setting("node_id", node)
    }

    pub fn rows(&self) -> rusqlite::Result<Vec<Row>> {
        let mut statement = self.0.prepare(ROWS)?;
        statement.query_map([], read_row)?.collect()
    }

    /// One row in any state, including `dead`.
    pub fn row(&self, id: &str) -> rusqlite::Result<Option<Row>> {
        self.0
            .query_row(&format!("{COLUMNS} where id = ?"), [id], read_row)
            .optional()
    }

    pub fn prune_candidates(&self) -> rusqlite::Result<Vec<PruneCandidate>> {
        let window = format!("-{ADOPTION_HISTORY_DAYS} days");
        let mut statement = self.0.prepare(PRUNE_CANDIDATES)?;
        statement
            .query_map([window], |r| {
                Ok(PruneCandidate {
                    id: r.get(0)?,
                    pid: r.get(1)?,
                    state: r.get(2)?,
                    profile: r.get(3)?,
                    shared: r.get(4)?,
                    since: r.get(5)?,
                })
            })?
            .collect()
    }

    /// Delete a history row and any Rust identity recorded for it.
    pub fn prune(&self, id: &str) -> rusqlite::Result<()> {
        self.0.execute("delete from services where id = ?", [id])?;
        self.forget_identity(id)
    }

    /// The PIDs of every running row (v0.9.7 orphan discovery's "known").
    pub fn running_pids(&self) -> rusqlite::Result<Vec<i32>> {
        let mut statement = self
            .0
            .prepare("select pid from services where state = 'running'")?;
        statement.query_map([], |r| r.get(0))?.collect()
    }

    /// The PIDs with a recorded Rust identity.
    pub fn identity_pids(&self) -> rusqlite::Result<Vec<i32>> {
        let mut statement = self.0.prepare("select pid from rust_local_identity")?;
        statement.query_map([], |r| r.get(0))?.collect()
    }

    /// v0.9.7 orphan discovery's history match: the newest dead or stopped
    /// non-member row on `port` whose model is `model` or null.
    pub fn orphan_candidate(&self, port: u16, model: &str) -> rusqlite::Result<Option<String>> {
        self.0
            .query_row(
                "select id from services where state in ('dead', 'stopped') and port = ?
                and (model_path = ? or model_path is null)
                and (share_role is null or share_role <> 'member')
                order by started_at desc limit 1",
                params![port, model],
                |r| r.get(0),
            )
            .optional()
    }
}

/// v0.9.7 `init_services_schema`: the original table, then each release's
/// additive column, in release order. The text is the release's, so
/// `sqlite_master` matches what the release leaves behind.
pub const SERVICES_SCHEMA: &str = "create table if not exists services (id text primary key,\
    profile text not null,model_path text not null,pid integer not null,port integer not null,\
    log_path text not null,args_json text not null,started_at text not null)";
pub const SERVICES_COLUMNS: [&str; 11] = [
    "profile_version integer",
    "state text not null default 'running'",
    "profile_json text",
    "gpus_json text",
    "tensor_split_json text",
    "restart_count integer not null default 0",
    "stopped_at text",
    "share_key text",
    "share_role text",
    "vram_json text",
    "vram_measured_at text",
];
/// v0.9.7 `init_agent_settings_schema`.
pub const SETTINGS_SCHEMA: &str =
    "create table if not exists agent_settings (key text primary key,value text not null)";
const SETTINGS_DEFAULT: &str =
    "insert or ignore into agent_settings (key, value) values ('auto_restart', 'true')";
/// Rust-only and additive: the release ignores it, and dropping it only
/// costs Rust its stronger process identity for rows it launched.
const IDENTITY_SCHEMA: &str = "create table if not exists rust_local_identity (
    service_id text primary key, boot_id text not null, pid integer not null,
    start_ticks integer not null)";

/// Every table, column and index v0.9.7 creates, in its order, on any DB a
/// release (or this agent) left behind. Additive and idempotent: unknown
/// columns, tables and rows are never touched.
pub fn migrate(db: &Connection) -> rusqlite::Result<()> {
    db.execute(SERVICES_SCHEMA, [])?;
    for column in SERVICES_COLUMNS {
        match db.execute(&format!("alter table services add column {column}"), []) {
            Ok(_) => {}
            // The release swallows every ALTER error; only the re-run
            // ("duplicate column name") is expected, so fail on the rest.
            Err(rusqlite::Error::SqliteFailure(_, Some(message)))
                if message.starts_with("duplicate column name") => {}
            Err(error) => return Err(error),
        }
    }
    db.execute(SETTINGS_SCHEMA, [])?;
    db.execute(SETTINGS_DEFAULT, [])?;
    // v0.9.7 `init_transfers_schema`, byte for byte.
    db.execute(crate::transfers::SCHEMA, [])?;
    db.execute(crate::transfers::INDEX, [])?;
    // v0.9.7 `init_{llama,sd,whisper,piper}_cpp_schema`.
    witchgrid_agent::engine_install::ensure_schemas(db)?;
    db.execute(IDENTITY_SCHEMA, [])?;
    Ok(())
}

fn read_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    Ok(Row {
        id: r.get(0)?,
        name: r.get(1)?,
        model: r.get(2)?,
        pid: r.get(3)?,
        port: r.get(4)?,
        log: r.get(5)?,
        argv: r.get(6)?,
        started_at: r.get(7)?,
        version: version_from_column(r.get_ref(8)?),
        profile: r.get(9)?,
        gpus: r.get(10)?,
        state: r.get(11)?,
        restarts: r.get(12)?,
        stopped_at: r.get(13)?,
        shared: r.get(14)?,
        started_epoch: r.get(15)?,
        uptime: r.get(16)?,
        tensor_split: r.get(17)?,
        share_key: r.get(18)?,
        rowid: r.get(19)?,
        vram: r.get(20).unwrap_or(None),
        vram_measured_at: r.get(21).unwrap_or(None),
    })
}

impl Store {
    pub fn service_log_path(&self, id: &str) -> rusqlite::Result<Option<String>> {
        self.0
            .query_row(
                "select coalesce(log_path, '') from services where id = ?",
                [id],
                |row| row.get(0),
            )
            .optional()
    }

    pub fn auto_restart(&self) -> rusqlite::Result<bool> {
        let value: Option<String> = self
            .0
            .query_row(
                "select value from agent_settings where key = 'auto_restart'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        Ok(value.is_none_or(|value| value == "true"))
    }

    pub fn set_auto_restart(&self, enabled: bool) -> rusqlite::Result<()> {
        self.0.execute(
            "insert into agent_settings (key, value) values ('auto_restart', ?)
           on conflict(key) do update set value = excluded.value",
            [enabled.to_string()],
        )?;
        Ok(())
    }

    pub fn setting(&self, key: &str) -> rusqlite::Result<Option<String>> {
        self.0
            .query_row(
                "select value from agent_settings where key = ?",
                [key],
                |r| r.get(0),
            )
            .optional()
    }

    /// v0.9.7 `agent_setting_set`.
    pub fn set_setting(&self, key: &str, value: &str) -> rusqlite::Result<()> {
        self.0.execute(
            "insert into agent_settings (key, value) values (?, ?)
           on conflict(key) do update set value = excluded.value",
            [key, value],
        )?;
        Ok(())
    }

    pub fn identity(&self, id: &str) -> rusqlite::Result<Option<(String, i32, u64)>> {
        self.0
            .query_row(
                "select boot_id, pid, start_ticks from rust_local_identity where service_id = ?",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
    }

    /// Seconds since `stopped_at` (v0.9.7 `finish_stops`' `since_s`).
    pub fn stopped_since(&self, id: &str) -> rusqlite::Result<Option<i64>> {
        self.0
            .query_row(
                "select cast(strftime('%s','now') - strftime('%s', stopped_at) as integer)
                from services where id = ?",
                [id],
                |r| r.get(0),
            )
            .optional()
            .map(Option::flatten)
    }

    pub fn forget_identity(&self, id: &str) -> rusqlite::Result<()> {
        self.0
            .execute("delete from rust_local_identity where service_id = ?", [id])?;
        Ok(())
    }

    pub fn save_identity(
        db: &Connection,
        id: &str,
        boot: &str,
        pid: i32,
        ticks: u64,
    ) -> rusqlite::Result<()> {
        db.execute(
            "insert into rust_local_identity (service_id, boot_id, pid, start_ticks)
            values (?, ?, ?, ?)",
            params![id, boot, pid, ticks],
        )?;
        Ok(())
    }

    pub fn mark(&self, id: &str, state: &str) -> rusqlite::Result<()> {
        self.0.execute(
            "update services set state = ? where id = ? and state = 'running'",
            (state, id),
        )?;
        Ok(())
    }

    pub fn stop_intent(&self, id: &str) -> rusqlite::Result<()> {
        self.0.execute(
            "update services set state = 'stopped', stopped_at = datetime('now')
            where id = ? and state = 'running'",
            [id],
        )?;
        Ok(())
    }

    pub fn record_failed_attempt(&self, id: &str, next: u32) -> rusqlite::Result<()> {
        self.0.execute(
            "update services set restart_count = ?, started_at = datetime('now')
            where id = ? and state = 'running'",
            (next, id),
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::types::Value as Sql;

    /// `__version` as v0.9.7 binds, echoes and lists it (VersionScalarRelease).
    #[test]
    fn version_scalars_store_echo_and_list_like_the_release() {
        let db = Connection::open_in_memory().unwrap();
        db.execute("create table t (v integer)", []).unwrap();
        let cases = [
            (r#""7""#, json!("7"), json!(7)),
            (r#""abc""#, json!("abc"), json!("abc")),
            ("3", json!(3), json!(3)),
            ("2.5", json!(2.5), json!(2.5)),
            ("3.0", json!(3), json!(3)),
            ("1e3", json!(1000), json!(1000)),
            ("true", json!(true), json!(1)),
            ("false", json!(false), json!(0)),
            ("null", Value::Null, Value::Null),
        ];
        for (text, echoed, listed) in cases {
            let version: Value = serde_json::from_str(text).unwrap();
            assert_eq!(version_echo(&version), echoed, "{text}");
            db.execute("delete from t", []).unwrap();
            db.execute("insert into t values (?)", [version_param(&version)])
                .unwrap();
            let read = db
                .query_row("select v from t", [], |r| {
                    Ok(version_from_column(r.get_ref(0)?))
                })
                .unwrap();
            assert_eq!(read, listed, "{text}");
            assert_eq!(read.to_string(), listed.to_string(), "{text}");
        }
    }

    /// Statements each release ran at boot, extracted with `git show` from
    /// its Hemlock source (the fixture names the file and function).
    fn history() -> Vec<(String, Vec<String>)> {
        let fixture: Value =
            serde_json::from_str(include_str!("../tests/fixtures/agent_schema_history.json"))
                .unwrap();
        fixture["releases"]
            .as_array()
            .unwrap()
            .iter()
            .map(|release| {
                let statements = release["statements"].as_array().unwrap();
                (
                    release["release"].as_str().unwrap().to_owned(),
                    statements
                        .iter()
                        .map(|s| s["sql"].as_str().unwrap().to_owned())
                        .collect(),
                )
            })
            .collect()
    }

    struct Dir(std::path::PathBuf);

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn scratch(name: &str) -> Dir {
        let dir = std::env::temp_dir().join(format!(
            "witchgrid-store-{}-{name}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        Dir(dir)
    }

    /// A DB exactly as the release's boot leaves it (statements run once).
    fn release_db(path: &Path, statements: &[String]) -> Connection {
        let db = Connection::open(path).unwrap();
        for sql in statements {
            if sql.starts_with("PRAGMA") {
                db.query_row(sql, [], |_| Ok(())).optional().unwrap();
            } else {
                db.execute(sql, []).unwrap();
            }
        }
        db
    }

    fn master(db: &Connection) -> Vec<Vec<Sql>> {
        dump(
            db,
            "select type, name, tbl_name, rootpage, sql from sqlite_master
            where name not like '%rust_local_identity%' order by rowid",
        )
    }

    fn dump(db: &Connection, sql: &str) -> Vec<Vec<Sql>> {
        let mut statement = db.prepare(sql).unwrap();
        let width = statement.column_count();
        statement
            .query_map([], |row| (0..width).map(|i| row.get::<_, Sql>(i)).collect())
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn columns(db: &Connection, table: &str) -> Vec<String> {
        let mut statement = db
            .prepare(&format!("select name from pragma_table_info('{table}')"))
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn tables(db: &Connection) -> Vec<String> {
        let mut statement = db
            .prepare("select name from sqlite_master where type = 'table' order by name")
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn fresh_schema_is_the_v0_9_7_schema_plus_the_identity_table() {
        let (release, statements) = history().into_iter().find(|(r, _)| r == "v0.9.7").unwrap();
        assert_eq!(release, "v0.9.7");
        // The constants are the release's text, in its order.
        let mut ours = vec![SERVICES_SCHEMA.to_owned()];
        ours.extend(
            SERVICES_COLUMNS
                .iter()
                .map(|c| format!("alter table services add column {c}")),
        );
        ours.extend([SETTINGS_SCHEMA.into(), SETTINGS_DEFAULT.into()]);
        let sql: Vec<_> = statements
            .iter()
            .filter(|s| !s.starts_with("PRAGMA"))
            .cloned()
            .collect();
        assert_eq!(&sql[..ours.len()], ours);

        let dir = scratch("fresh");
        let expected = release_db(&dir.0.join("release.db"), &statements);
        let store = Store::open(&dir.0.join("rust.db")).unwrap();
        assert_eq!(master(&store.0), master(&expected));
        assert_eq!(
            dump(&store.0, "select * from agent_settings"),
            dump(&expected, "select * from agent_settings")
        );
        let pragma = |db: &Connection, name: &str| -> Sql {
            db.query_row(&format!("pragma {name}"), [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(pragma(&store.0, "journal_mode"), Sql::Text("wal".into()));
        // NORMAL
        assert_eq!(pragma(&store.0, "synchronous"), Sql::Integer(1));
        assert_eq!(pragma(&store.0, "busy_timeout"), Sql::Integer(5000));
        assert!(tables(&store.0).contains(&"rust_local_identity".to_owned()));
    }

    #[test]
    fn every_release_schema_migrates_keeping_unknown_columns_and_rows() {
        let v097 = {
            let (_, statements) = history().into_iter().find(|(r, _)| r == "v0.9.7").unwrap();
            let dir = scratch("reference");
            let db = release_db(&dir.0.join("db"), &statements);
            (columns(&db, "services"), tables(&db))
        };
        for (release, statements) in history() {
            let dir = scratch(&release);
            let path = dir.0.join("witchgrid-agent.db");
            let db = release_db(&path, &statements);
            // Unrelated state any owner may have left: an operator column,
            // a whisper row, a setting, a transfer and an install job.
            db.execute("alter table services add column operator_note text", [])
                .unwrap();
            db.execute(
                "insert into services (id, profile, model_path, pid, port, log_path, args_json,
                started_at, operator_note) values ('w1', 'audio', '/m/whisper.bin', 4242, 18900,
                '/tmp/w.log', '[\"whisper-server\"]', '2026-12-01 00:00:00', 'keep me')",
                [],
            )
            .unwrap();
            let present = tables(&db);
            let has = |table: &str| present.iter().any(|t| t == table);
            if has("agent_settings") {
                db.execute_batch(
                    "insert or replace into agent_settings values ('auto_restart', 'false');
                    insert into agent_settings values ('operator:note', 'kept');",
                )
                .unwrap();
            }
            if has("model_transfers") {
                db.execute(
                    "insert into model_transfers (id, alias, source_kind, target_path, status,
                    started_at) values ('t1', 'm', 'peer', '/m/m.gguf', 'complete', 'x')",
                    [],
                )
                .unwrap();
            }
            for install in present.iter().filter(|t| t.ends_with("_installs")) {
                db.execute(
                    &format!(
                        "insert into {install} (id, tag, flavor, source_url, target_dir, status,
                        started_at) values ('i1', 'b1', 'cpu', 'u', '/d', 'complete', 'x')"
                    ),
                    [],
                )
                .unwrap();
            }
            let before: Vec<_> = present
                .iter()
                .map(|t| {
                    (
                        t.clone(),
                        dump(&db, &format!("select * from {t} order by rowid")),
                    )
                })
                .collect();
            drop(db);

            for _ in 0..2 {
                // Idempotent: the second open re-runs every ALTER.
                drop(Store::open(&path).unwrap_or_else(|e| panic!("{release}: {e}")));
            }
            let db = Connection::open(&path).unwrap();
            let after = tables(&db);
            for table in &v097.1 {
                assert!(after.contains(table), "{release}: {table}");
            }
            let services = columns(&db, "services");
            for column in &v097.0 {
                assert!(services.contains(column), "{release}: {column}");
            }
            assert!(services.contains(&"operator_note".to_owned()));
            // Every row that existed keeps every value it had.
            for (table, rows) in before {
                let now = dump(&db, &format!("select * from {table} order by rowid"));
                assert_eq!(now.len(), rows.len(), "{release}: {table}");
                for (old, new) in rows.iter().zip(&now) {
                    let names = columns(&db, &table);
                    let width = old.len();
                    // Columns keep their positions; new ones are appended.
                    assert_eq!(&new[..width], &old[..], "{release}: {table} {names:?}");
                }
            }
            let (state, restarts, note): (String, i64, String) = db
                .query_row(
                    "select state, restart_count, operator_note from services where id = 'w1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(
                (state.as_str(), restarts, note.as_str()),
                ("running", 0, "keep me")
            );
            let auto: String = db
                .query_row(
                    "select value from agent_settings where key = 'auto_restart'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            // An operator's choice survives; a DB without one gets the default.
            let expected = if present.iter().any(|t| t == "agent_settings") {
                "false"
            } else {
                "true"
            };
            assert_eq!(auto, expected, "{release}");
        }
    }

    #[test]
    fn non_duplicate_alter_failures_are_errors() {
        let dir = scratch("view");
        let path = dir.0.join("db");
        // A view named services cannot be altered: the release would carry
        // on with a broken table; Rust refuses to boot on it.
        Connection::open(&path)
            .unwrap()
            .execute("create view services as select 1 as id", [])
            .unwrap();
        assert!(Store::open(&path).is_err());
    }
}
