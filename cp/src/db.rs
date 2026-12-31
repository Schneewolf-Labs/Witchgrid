//! SQLite state shared with the v0.9.7 CP.
//!
//! The DDL below is copied verbatim from `cp/cp.hml::init_db` for the tables
//! the ported routes read or write, so either implementation can open a file
//! the other created, including `bench_runs` and `layout_runs`, whose rows
//! left in flight by an earlier process are finished at startup (C72 and
//! C68, fixed release defects: `reap_stale_bench_runs`,
//! `finish_interrupted_layout_runs`). It uses `create table if not exists`
//! throughout.

use std::path::Path;
use std::time::Duration;

use rusqlite::Connection;
use serde_json::Value;

/// Default profiles exactly as the v0.9.7 release binary stores them
/// (`seed_default_profiles`), captured from a fresh oracle database.
const DEFAULT_PROFILES: &str = include_str!("default_profiles.json");

const SCHEMA: &[&str] = &[
    "create table if not exists nodes (\
     node_id text primary key,\
     hostname text not null,\
     role text not null,\
     hardware_json text not null,\
     agent_url text,\
     registered_at text not null,\
     last_seen_at text not null,\
     state text not null default 'active',\
     runtime_json text\
     )",
    "create table if not exists profile_vram (\
     key text primary key,\
     fp text not null,\
     node_id text,\
     gpus_json text,\
     vram_json text not null,\
     total_mb integer not null,\
     startup_s real,\
     est_mb real,\
     measured_at text not null\
     )",
    "create table if not exists node_services_cache (\
     node_id text primary key,\
     body text not null,\
     fetched_at text not null\
     )",
    "create table if not exists layout_runs (\
     id text primary key,\
     status text not null,\
     request_json text not null,\
     plan_json text,\
     log_json text,\
     result_json text,\
     started_at text not null,\
     finished_at text\
     )",
    "create table if not exists node_models (\
     node_id text not null,\
     alias text not null,\
     path text not null,\
     size_mb integer not null,\
     architecture text,\
     n_layers integer,\
     n_heads integer,\
     n_kv_heads integer,\
     embedding_length integer,\
     claimed_context integer,\
     general_name text,\
     source_url text,\
     primary key (node_id, alias)\
     )",
    "create index if not exists ix_node_models_alias on node_models(alias)",
    "create table if not exists node_samples (\
     node_id text not null,\
     metric text not null,\
     series text,\
     value integer not null,\
     sampled_at text not null\
     )",
    "create index if not exists ix_samples_lookup on node_samples(node_id, metric, series, sampled_at)",
    "create table if not exists node_unmanaged_procs (\
     node_id text not null,\
     pid integer not null,\
     process_name text not null,\
     vram_mb integer not null,\
     gpu_index integer,\
     owner_uid integer,\
     owner_name text,\
     ports text,\
     cmdline text,\
     observed_at text not null,\
     primary key (node_id, pid)\
     )",
    "create table if not exists bench_runs (\
     id text primary key,\
     node_id text not null,\
     profile_name text not null,\
     build_hash text,\
     prompt text not null,\
     n_predict integer not null,\
     repetitions integer not null,\
     ttft_ms_median real,\
     tok_per_sec_median real,\
     total_ms_median real,\
     tokens_predicted_median integer,\
     output_excerpt text,\
     status text not null,\
     error text,\
     started_at text not null,\
     completed_at text\
     )",
    "create table if not exists profiles (\
     name text primary key,\
     profile_json text not null,\
     version integer not null default 1,\
     created_at text not null,\
     updated_at text not null\
     )",
    "create table if not exists profile_aliases (\
     alias_name text primary key,\
     target_profile text not null,\
     created_at text not null,\
     updated_at text not null\
     )",
    "create table if not exists cp_settings (\
     key text primary key,\
     value text not null,\
     updated_at text not null\
     )",
    "create table if not exists hf_card_cache (\
     repo text primary key,\
     card_json text not null,\
     fetched_at text not null\
     )",
    "create table if not exists node_reservations (\
     id text primary key,\
     node_id text not null,\
     gpus_json text,\
     owner text not null,\
     reason text,\
     job_id text,\
     created_at text not null,\
     expires_at text not null\
     )",
    "create index if not exists ix_node_reservations_node on node_reservations(node_id, expires_at)",
];

/// Additive migrations; each fails harmlessly when the column exists.
const MIGRATIONS: &[&str] = &[
    "alter table nodes add column state text not null default 'active'",
    "alter table nodes add column runtime_json text",
    "alter table nodes add column auto_restart integer",
    "alter table nodes add column agent_version text",
    "alter table nodes add column local_services_json text",
    "alter table nodes add column service_vram_json text",
    "alter table nodes add column gpu_usage_json text",
    "alter table profile_vram add column est_mb real",
    "alter table node_unmanaged_procs add column ports text",
    "alter table node_unmanaged_procs add column cmdline text",
];

/// Open (creating if needed) the CP database with the release pragmas, then
/// create this slice's tables and seed default profiles.
pub fn open(path: &Path) -> rusqlite::Result<Connection> {
    let db = Connection::open(path)?;
    // Same order and values as v0.9.7 main(): busy_timeout, WAL, NORMAL.
    db.busy_timeout(Duration::from_millis(5000))?;
    let mode: String = db.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        eprintln!("[cp] warning: journal_mode is {mode}, expected wal");
    }
    db.execute_batch("PRAGMA synchronous=NORMAL")?;
    init(&db)?;
    Ok(db)
}

pub fn init(db: &Connection) -> rusqlite::Result<()> {
    // Mirror the release order: the base nodes table, then its migrations,
    // then the remaining tables (whose own migrations follow creation).
    db.execute_batch(SCHEMA[0])?;
    for statement in &SCHEMA[1..] {
        db.execute_batch(statement)?;
    }
    for migration in MIGRATIONS {
        let _ = db.execute_batch(migration);
    }
    seed_default_profiles(db)?;
    seed_default_settings(db)?;
    reap_stale_bench_runs(db)?;
    finish_interrupted_layout_runs(db)
}

/// Finish every layout run still `running` (C68). Runs live in the process
/// that started them, so at startup none can be: v0.9.7 leaves such a row
/// `running` and its busy guard refuses every apply for two hours. They
/// become `failed`, a status v0.9.7 writes and reads itself, with result
/// [`crate::layout_api::INTERRUPTED_RESULT`]; the log and plan are kept.
/// Whatever the run had already changed is not rolled back.
pub fn finish_interrupted_layout_runs(db: &Connection) -> rusqlite::Result<()> {
    let finished = db.execute(
        "update layout_runs set status = 'failed', result_json = ?, \
         finished_at = datetime('now') where status = 'running'",
        [crate::layout_api::INTERRUPTED_RESULT],
    )?;
    if finished > 0 {
        println!("[cp] finished {finished} layout run(s) interrupted by a CP restart");
    }
    Ok(())
}

/// Error text of a bench run swept at startup (C72).
pub const BENCH_INTERRUPTED: &str = "interrupted by a CP restart";

/// Finish every bench run still `queued`, `spawning` or `running` (C72,
/// issue #68). Bench tasks live in the process that started them, so at
/// startup none can still be in flight. Each becomes `error` (v0.9.7's own
/// terminal status) with [`BENCH_INTERRUPTED`] and `completed_at` set; its
/// other columns are kept. v0.9.7's `reap_stale_bench_runs` only takes
/// `running` rows older than ten minutes (as "crashed mid-run during CP
/// restart"), so a younger `running` row, or a `queued` or `spawning` one of
/// any age, stays in flight forever. No schema change.
pub fn reap_stale_bench_runs(db: &Connection) -> rusqlite::Result<()> {
    let reaped = db.execute(
        "update bench_runs set status = 'error', error = ?, completed_at = datetime('now') \
         where status in ('queued', 'spawning', 'running')",
        [BENCH_INTERRUPTED],
    )?;
    if reaped > 0 {
        println!("[cp] finished {reaped} bench run(s) interrupted by a CP restart");
    }
    Ok(())
}

/// `seed_default_settings`: release keys, values and order, insert-or-ignore
/// so operator edits survive restarts.
pub const DEFAULT_SETTINGS: [(&str, &str); 6] = [
    ("db_backup_interval_min", "0"),
    ("db_backup_dir", "./backups"),
    ("db_backup_keep", "24"),
    ("db_backup_last_at", ""),
    ("db_backup_last_path", ""),
    (
        "hf_trusted_authors",
        "bartowski,mradermacher,TheBloke,unsloth,QuantFactory,lmstudio-community",
    ),
];

fn seed_default_settings(db: &Connection) -> rusqlite::Result<()> {
    let now = iso_now(db)?;
    for (key, value) in DEFAULT_SETTINGS {
        db.execute(
            "insert or ignore into cp_settings (key, value, updated_at) values (?, ?, ?)",
            (key, value, &now),
        )?;
    }
    Ok(())
}

fn seed_default_profiles(db: &Connection) -> rusqlite::Result<()> {
    let defaults: Vec<Value> =
        serde_json::from_str(DEFAULT_PROFILES).expect("embedded default profiles are valid JSON");
    let now = iso_now(db)?;
    for entry in &defaults {
        let name = entry["name"].as_str().expect("default profile name");
        let profile = entry["profile_json"]
            .as_str()
            .expect("default profile JSON");
        db.execute(
            "insert or ignore into profiles (name, profile_json, version, created_at, updated_at) \
             values (?, ?, 1, ?, ?)",
            (name, profile, &now, &now),
        )?;
    }
    println!(
        "[cp] ensured {} default profiles (insert-or-ignore)",
        defaults.len()
    );
    Ok(())
}

/// `iso_now()`: SQLite's `datetime('now')` (UTC, `YYYY-MM-DD HH:MM:SS`).
pub fn iso_now(db: &Connection) -> rusqlite::Result<String> {
    db.query_row("select datetime('now') as ts", [], |row| row.get(0))
}

/// Shutdown hook matching the release `on_shutdown` handler.
pub fn checkpoint(db: &Connection) {
    let _ = db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// (id, status, result_json, log_json, plan_json, finished).
    type RunRow = (
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        bool,
    );

    #[test]
    fn layout_runs_left_running_are_failed_at_startup_c68() {
        let db = Connection::open_in_memory().unwrap();
        init(&db).unwrap();
        db.execute_batch(
            "insert into layout_runs (id, status, request_json, plan_json, log_json, started_at) \
             values ('live', 'running', '{}', '{\"ok\":true}', '[{\"op\":\"start\"}]', \
                     datetime('now', '-5 minutes'));
             insert into layout_runs (id, status, request_json, started_at) \
             values ('legacy', 'running', '{}', datetime('now', '-3 hours'));
             insert into layout_runs (id, status, request_json, result_json, started_at, finished_at) \
             values ('old', 'done', '{}', '{\"ok\":true}', '2026-01-01 00:00:00', \
                     '2026-01-01 00:01:00');",
        )
        .unwrap();
        init(&db).unwrap();
        let rows: Vec<RunRow> = db
            .prepare(
                "select id, status, result_json, log_json, plan_json, finished_at is not null \
                 from layout_runs order by id",
            )
            .unwrap()
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let interrupted = Some(crate::layout_api::INTERRUPTED_RESULT.to_owned());
        assert_eq!(
            rows,
            vec![
                (
                    "legacy".into(),
                    "failed".into(),
                    interrupted.clone(),
                    None,
                    None,
                    true
                ),
                (
                    "live".into(),
                    "failed".into(),
                    interrupted,
                    Some(r#"[{"op":"start"}]"#.into()),
                    Some(r#"{"ok":true}"#.into()),
                    true
                ),
                (
                    "old".into(),
                    "done".into(),
                    Some(r#"{"ok":true}"#.into()),
                    None,
                    None,
                    true
                ),
            ]
        );
        let finished: String = db
            .query_row(
                "select finished_at from layout_runs where id = 'old'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(finished, "2026-01-01 00:01:00");
        assert_eq!(
            serde_json::from_str::<Value>(crate::layout_api::INTERRUPTED_RESULT).unwrap(),
            serde_json::json!({"ok": false, "error": "interrupted by a CP restart"})
        );
    }

    #[test]
    fn bench_runs_left_in_flight_are_errors_at_startup_c72() {
        let db = Connection::open_in_memory().unwrap();
        init(&db).unwrap();
        db.execute_batch(
            "insert into bench_runs (id, node_id, profile_name, prompt, n_predict, repetitions, \
                                     status, started_at) values
               ('old', 'n', 'p', 'x', 1, 1, 'running', datetime('now', '-11 minutes')),
               ('new', 'n', 'p', 'x', 1, 1, 'running', datetime('now', '-1 minutes')),
               ('q', 'n', 'p', 'x', 1, 1, 'queued', datetime('now', '-60 minutes')),
               ('s', 'n', 'p', 'x', 1, 1, 'spawning', datetime('now')),
               ('s2', 'n', 'p', 'x', 1, 1, 'spawning', datetime('now', '-3 days'));
             insert into bench_runs (id, node_id, profile_name, prompt, n_predict, repetitions, \
                                     tok_per_sec_median, status, error, started_at, completed_at) values
               ('done', 'n', 'p', 'x', 4, 2, 20.5, 'complete', null, '2026-01-01 00:00:00',
                '2026-01-01 00:01:00'),
               ('bad', 'n', 'p', 'x', 4, 2, null, 'error', 'spawn HTTP 500: boom',
                '2026-01-01 00:00:00', '2026-01-01 00:00:05'),
               ('odd', 'n', 'p', 'x', 4, 2, null, 'error', 'no completion', '2026-01-01 00:00:00', null);",
        )
        .unwrap();
        init(&db).unwrap();
        type Row = (String, String, Option<String>, Option<String>, i64);
        let read =
            |db: &Connection| -> Vec<Row> {
                db.prepare(
                "select id, status, error, completed_at, n_predict from bench_runs order by rowid",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
            };
        let rows = read(&db);
        for (id, status, error, completed, _) in &rows[..5] {
            assert_eq!(status, "error", "{id}");
            assert_eq!(error.as_deref(), Some(BENCH_INTERRUPTED), "{id}");
            assert!(completed.is_some(), "{id}");
        }
        // Finished rows are left exactly as they were.
        let s = |v: &str| Some(v.to_owned());
        assert_eq!(
            rows[5..].to_vec(),
            vec![
                (
                    "done".into(),
                    "complete".into(),
                    None,
                    s("2026-01-01 00:01:00"),
                    4
                ),
                (
                    "bad".into(),
                    "error".into(),
                    s("spawn HTTP 500: boom"),
                    s("2026-01-01 00:00:05"),
                    4
                ),
                ("odd".into(), "error".into(), s("no completion"), None, 4),
            ]
        );
        // A second startup has nothing left to finish.
        init(&db).unwrap();
        assert_eq!(read(&db), rows);
    }

    #[test]
    fn schema_is_idempotent_and_seeds_once() {
        let db = Connection::open_in_memory().unwrap();
        init(&db).unwrap();
        db.execute(
            "update profiles set profile_json = '{\"edited\":true}', version = 3 where name = 'chat-mahou'",
            [],
        )
        .unwrap();
        init(&db).unwrap();
        let (json, version): (String, i64) = db
            .query_row(
                "select profile_json, version from profiles where name = 'chat-mahou'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((json.as_str(), version), ("{\"edited\":true}", 3));
        let count: i64 = db
            .query_row("select count(*) from profiles", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 17);
        let columns: Vec<String> = db
            .prepare("select name from pragma_table_info('nodes')")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            columns,
            [
                "node_id",
                "hostname",
                "role",
                "hardware_json",
                "agent_url",
                "registered_at",
                "last_seen_at",
                "state",
                "runtime_json",
                "auto_restart",
                "agent_version",
                "local_services_json",
                "service_vram_json",
                "gpu_usage_json"
            ]
        );
    }
}
