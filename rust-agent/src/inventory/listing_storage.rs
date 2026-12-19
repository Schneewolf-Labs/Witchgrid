//! Private-fixture list_services selection and projection from v0.9.7.

use serde::Serialize;
use serde_json::{Value, json};

use super::{
    row_binary::{NonStringBinary, row_binary},
    vram_storage::{VramReadError, read_vram},
};

/// Qualified inputs: unique non-null NUL-free TEXT IDs, ordinary NUL-free
/// TEXT/NULL columns, i32 PID/port/version, nullable INTEGER elapsed seconds,
/// distinct started_at strings. GPU pins are SQL NULL, empty text, JSON null
/// or arrays of nonnegative i32 indices. Profile JSON is SQL NULL or a
/// simple object with absent/null/string binary. VRAM uses read_vram's
/// typed map boundary. Other dynamic values and tied starts are unqualified.
#[derive(Debug, Serialize)]
pub struct ListingRow {
    pub id: String,
    pub profile: String,
    pub model_path: String,
    pub pid: i32,
    pub port: i32,
    pub log_path: String,
    pub started_at: String,
    pub profile_version: Option<i32>,
    pub gpus_json: Option<String>,
    pub state: String,
    pub profile_json: Option<String>,
    pub share_key: Option<String>,
    pub share_role: Option<String>,
    pub vram_json: Option<String>,
    pub vram_measured_at: Option<String>,
    pub stopped_at: Option<String>,
    pub since_s: Option<i64>,
    pub uptime_s: Option<i64>,
}

pub fn select_listing_rows(db: &rusqlite::Connection) -> rusqlite::Result<Vec<ListingRow>> {
    let mut statement = db.prepare(
        "select id, profile, model_path, pid, port, log_path, started_at, profile_version, gpus_json, state, profile_json, share_key, share_role, \
         vram_json, vram_measured_at, stopped_at, \
         (strftime('%s','now') - strftime('%s', coalesce(stopped_at, started_at))) as since_s, \
         (strftime('%s','now') - strftime('%s', started_at)) as uptime_s \
         from services where state in ('running', 'failed', 'stopped') order by started_at desc",
    )?;
    statement
        .query_map([], |row| {
            Ok(ListingRow {
                id: row.get(0)?,
                profile: row.get(1)?,
                model_path: row.get(2)?,
                pid: row.get(3)?,
                port: row.get(4)?,
                log_path: row.get(5)?,
                started_at: row.get(6)?,
                profile_version: row.get(7)?,
                gpus_json: row.get(8)?,
                state: row.get(9)?,
                profile_json: row.get(10)?,
                share_key: row.get(11)?,
                share_role: row.get(12)?,
                vram_json: row.get(13)?,
                vram_measured_at: row.get(14)?,
                stopped_at: row.get(15)?,
                since_s: row.get(16)?,
                uptime_s: row.get(17)?,
            })
        })?
        .collect()
}

/// Supplied successful effects, invoked in source order. The shared-view
/// callback represents only a supplied null result (unit); non-null shared
/// views and their member liveness override are outside this boundary.
pub trait ListingEffects {
    fn get_pid(&mut self) -> i32;
    fn stopped_row_lingering(&mut self, row: &ListingRow) -> bool;
    fn process_alive(&mut self, pid: i32) -> bool;
    fn row_profile_fp(&mut self, profile_json: Option<&str>) -> String;
    fn shared_view_null(&mut self, db: &rusqlite::Connection, row: &ListingRow);
}

#[derive(Debug)]
pub enum ListingError {
    Sql(rusqlite::Error),
    Gpus { id: String },
    Binary { id: String, error: NonStringBinary },
    Vram { id: String, error: VramReadError },
}

fn gpu_pins(raw: Option<&str>) -> Option<Vec<i32>> {
    let Some(raw) = raw.filter(|raw| !raw.is_empty()) else {
        return Some(Vec::new());
    };
    let pins = serde_json::from_str::<Option<Vec<i32>>>(raw)
        .ok()?
        .unwrap_or_default();
    pins.iter().all(|index| *index >= 0).then_some(pins)
}

/// Execute selection then list projection with supplied non-DB effects.
/// A failed row terminates the call with an error and no returned partial list.
pub fn list_services(
    db: &rusqlite::Connection,
    effects: &mut impl ListingEffects,
) -> Result<Vec<Value>, ListingError> {
    let rows = select_listing_rows(db).map_err(ListingError::Sql)?;
    effects.get_pid();
    let mut out = Vec::new();
    for row in rows {
        let stopping = row.state == "stopped";
        if stopping && !effects.stopped_row_lingering(&row) {
            continue;
        }
        let gpus = gpu_pins(row.gpus_json.as_deref())
            .ok_or_else(|| ListingError::Gpus { id: row.id.clone() })?;
        let binary =
            row_binary(row.profile_json.as_deref()).map_err(|error| ListingError::Binary {
                id: row.id.clone(),
                error,
            })?;
        let alive = !stopping && effects.process_alive(row.pid);
        let fp = effects.row_profile_fp(row.profile_json.as_deref());
        let vram = read_vram(row.vram_json.as_deref(), row.vram_measured_at.as_deref()).map_err(
            |error| ListingError::Vram {
                id: row.id.clone(),
                error,
            },
        )?;
        let mut entry = json!({
            "id": row.id, "profile": row.profile, "model_path": row.model_path,
            "pid": row.pid, "port": row.port, "log_path": row.log_path,
            "started_at": row.started_at, "profile_version": row.profile_version,
            "device": if gpus.is_empty() { "cpu" } else { "gpu" }, "gpus": gpus,
            "state": if stopping { "stopping" } else { &row.state },
            "binary": binary, "alive": alive, "uptime_s": row.uptime_s,
            "profile_fp": fp, "vram_mb": vram.vram_mb,
            "vram_total_mb": vram.vram_total_mb, "vram_measured_at": vram.vram_measured_at,
        });
        if stopping {
            entry["stopped_at"] = json!(row.stopped_at);
        }
        out.push(entry);
        effects.shared_view_null(db, &row);
    }
    Ok(out)
}
