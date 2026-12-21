//! SQLite state shared with the v0.9.7 CP.
//!
//! The DDL below is copied verbatim from `cp/cp.hml::init_db` for the tables
//! the ported routes read or write, so either implementation can open a file
//! the other created, including `bench_runs`, which is reaped at startup as
//! in the release (`reap_stale_bench_runs`). It uses `create table if not
//! exists` throughout.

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
    reap_stale_bench_runs(db)
}

/// `reap_stale_bench_runs`: a run still `running` ten minutes after it
/// started was orphaned by a CP restart; mark it errored. Queued and
/// spawning rows are left alone, as in the release.
pub fn reap_stale_bench_runs(db: &Connection) -> rusqlite::Result<()> {
    let stale: i64 = db.query_row(
        "select count(*) as n from bench_runs \
         where status = 'running' \
         and started_at < datetime('now', '-10 minutes')",
        [],
        |row| row.get(0),
    )?;
    if stale > 0 {
        db.execute(
            "update bench_runs \
             set status = 'error', \
                 error = 'crashed mid-run during CP restart', \
                 completed_at = datetime('now') \
             where status = 'running' \
             and started_at < datetime('now', '-10 minutes')",
            [],
        )?;
        println!("[cp] reaped {stale} stale bench_runs row(s)");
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
