//! Fixture-only main measurement SQL selection, before any measurement effects.

use serde::Serialize;

/// Stored TEXT/INTEGER fields and nullable elapsed seconds from the v0.9.7
/// query. SQLite INTEGER values are i64, including times outside i32 range.
/// SQLite permits NULL in a non-INTEGER PRIMARY KEY in an ordinary rowid table.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct MainQueryRow {
    pub id: Option<String>,
    pub profile: String,
    pub pid: i64,
    pub port: i64,
    pub state: String,
    pub gpus_json: Option<String>,
    pub profile_json: Option<String>,
    pub share_role: Option<String>,
    pub share_key: Option<String>,
    pub stopped_at: Option<String>,
    pub since_s: Option<i64>,
    pub uptime_s: Option<i64>,
}

/// Execute the pinned measurement SELECT with SQLite's own clock and order.
/// Preserve SQL NULLs and raw stored text. Equal started_at values have no
/// specified relative order. Unexpected dynamic storage classes are refused
/// by the typed column reads; downstream conversions and effects are separate.
pub fn select_main_rows(db: &rusqlite::Connection) -> rusqlite::Result<Vec<MainQueryRow>> {
    let mut statement = db.prepare(
        "select id, profile, pid, port, state, gpus_json, profile_json, share_role, share_key, stopped_at, \
         (strftime('%s','now') - strftime('%s', coalesce(stopped_at, started_at))) as since_s, \
         (strftime('%s','now') - strftime('%s', started_at)) as uptime_s \
         from services where state in ('running', 'stopped') \
         and (share_role is null or share_role <> 'member') order by started_at desc",
    )?;
    statement
        .query_map([], |row| {
            Ok(MainQueryRow {
                id: row.get(0)?,
                profile: row.get(1)?,
                pid: row.get(2)?,
                port: row.get(3)?,
                state: row.get(4)?,
                gpus_json: row.get(5)?,
                profile_json: row.get(6)?,
                share_role: row.get(7)?,
                share_key: row.get(8)?,
                stopped_at: row.get(9)?,
                since_s: row.get(10)?,
                uptime_s: row.get(11)?,
            })
        })?
        .collect()
}
