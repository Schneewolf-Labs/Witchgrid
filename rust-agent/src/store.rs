use crate::profile::{fingerprint, read_stored_operational};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::path::Path;
use witchgrid_rust_agent::inventory::vram_storage::read_vram;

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
    pub version: Option<i64>,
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
            Some("llama-server" | "sd-server")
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
        db.busy_timeout(std::time::Duration::from_secs(2))?;
        // Existing release tables keep their schema and meaning. A fresh DB
        // uses the same columns and defaults as the v0.9.7 Hemlock migrations.
        db.execute_batch("begin immediate;
            create table if not exists services (
                id text primary key, profile text not null, model_path text not null,
                pid integer not null, port integer not null, log_path text not null,
                args_json text not null, started_at text not null, profile_version integer,
                state text not null default 'running', profile_json text, gpus_json text,
                tensor_split_json text, restart_count integer not null default 0,
                stopped_at text, share_key text, share_role text, vram_json text, vram_measured_at text
            );
            create table if not exists agent_settings (key text primary key, value text not null);
            create table if not exists rust_local_identity (
                service_id text primary key, boot_id text not null, pid integer not null,
                start_ticks integer not null
            );
            commit;")?;
        // v0.9.7 `init_transfers_schema`, byte for byte.
        db.execute(crate::transfers::SCHEMA, [])?;
        db.execute(crate::transfers::INDEX, [])?;
        // v0.9.7 `init_{llama,sd,whisper,piper}_cpp_schema`.
        witchgrid_rust_agent::engine_install::ensure_schemas(&db)?;
        db.prepare(ROWS)?;
        Ok(Self(db))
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
        version: r.get(8)?,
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
