//! The SQLite auto-backup loop, following v0.9.7 `cp/cp.hml`
//! (`db_backup_loop`, `safe_dir_path`), detached at startup.
//!
//! Every pass reads `db_backup_interval_min`. Below 1 the loop sleeps one
//! minute and reads it again; otherwise it sleeps that many minutes, then:
//! reads `db_backup_dir` (refused unless it is 1–256 characters of
//! `[A-Za-z0-9/._-]`), creates it, writes `<dir>/witchgrid.db.bak.<unix ms>`
//! with `VACUUM INTO` (on a separate connection, [`snapshot_into`]),
//! stamps `db_backup_last_at`/`db_backup_last_path`, then keeps the
//! `db_backup_keep` (at least 1) lexicographically greatest entries
//! starting with `witchgrid.db.bak.` and removes the rest. A
//! relative directory is relative to the CP's working directory.
//!
//! Reproduced release defects: a value of `db_backup_interval_min` or
//! `db_backup_keep` that `i32()` cannot parse ends the loop for the life of
//! the process (the release task dies on the exception); and pruning sorts
//! every `witchgrid.db.bak.*` name, so a foreign entry whose suffix sorts
//! after the millisecond stamps (for example `witchgrid.db.bak.old`) is kept
//! as "newest" while fresh backups are deleted.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::App;
use crate::hjson::HValue;
use crate::settings::{setting_get, setting_set};

pub const PREFIX: &str = "witchgrid.db.bak.";

/// `safe_dir_path`: the only paths `VACUUM INTO` is given.
pub fn safe_dir_path(dir: &str) -> bool {
    let n = dir.chars().count();
    (1..=256).contains(&n)
        && dir
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '-' | '_'))
}

/// `dir + "/witchgrid.db.bak." + unix_ms()`.
pub fn backup_path(dir: &str, unix_ms: u128) -> String {
    format!("{dir}/{PREFIX}{unix_ms}")
}

/// The entries pruning removes: the backup-prefixed names in byte order,
/// all but the last `keep` (at least 1).
pub fn prune_victims(entries: &[String], keep: i64) -> Vec<String> {
    let keep = usize::try_from(keep.max(1)).unwrap_or(usize::MAX);
    let mut baks: Vec<&String> = entries.iter().filter(|e| e.starts_with(PREFIX)).collect();
    baks.sort();
    let drop = baks.len().saturating_sub(keep);
    baks.into_iter().take(drop).cloned().collect()
}

/// Explicit `i32(text)` on a setting value.
pub fn parse_setting(text: &str) -> Result<i64, String> {
    crate::bench::to_i32(&HValue::Str(text.to_owned()))
}

fn unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

fn setting(app: &App, key: &str, default: &str) -> Result<String, String> {
    setting_get(&app.db(), key, default).map_err(|e| e.0)
}

/// `VACUUM INTO target` from `source` on a connection of its own.
///
/// The release runs it on the CP's one connection; the Rust CP used to run
/// it holding the shared connection's mutex, so on the single-threaded
/// runtime the first handler that needed the database stalled every
/// request until the copy finished (rust-agent/DEVIATIONS.md C53). A
/// separate read-only connection reads a consistent WAL snapshot while the
/// shared connection keeps serving.
pub fn snapshot_into(source: &Path, target: &str) -> Result<(), String> {
    use rusqlite::OpenFlags;
    let db = rusqlite::Connection::open_with_flags(
        source,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| e.to_string())?;
    // As `db::open`: wait out a checkpoint instead of failing at once.
    db.busy_timeout(Duration::from_millis(5000))
        .map_err(|e| e.to_string())?;
    // The release interpolates the path into the statement (it cannot be a
    // parameter there); `safe_dir_path` keeps quotes out of it. Binding it
    // is equivalent and needs no quoting at all.
    db.execute("vacuum into ?", [target])
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// What one backup pass did.
#[derive(Debug, PartialEq, Eq)]
pub enum Pass {
    /// `db_backup_dir` failed `safe_dir_path`.
    Refused,
    /// The directory could not be created.
    NoDir,
    /// `VACUUM INTO` (or the bookkeeping after it) failed.
    Failed,
    /// Written, then `pruned` entries removed (attempted).
    Wrote { path: String, pruned: usize },
}

/// One backup after the interval elapsed. `Err` ends the loop, as the
/// release's uncaught exception does.
pub async fn backup_once(app: &Arc<App>) -> Result<Pass, String> {
    let dir = setting(app, "db_backup_dir", "./backups")?;
    if !safe_dir_path(&dir) {
        eprintln!("[backup] refused: db_backup_dir contains unsafe chars: {dir}");
        return Ok(Pass::Refused);
    }
    if let Err(error) = std::fs::create_dir_all(&dir) {
        eprintln!("[backup] mkdir {dir} failed: {error}");
        return Ok(Pass::NoDir);
    }
    let dest = backup_path(&dir, unix_ms());
    let vacuum_app = Arc::clone(app);
    let target = dest.clone();
    let source = app.db_path().map(Path::to_path_buf);
    let written = tokio::task::spawn_blocking(move || {
        let source = source.ok_or_else(|| "the database is in memory".to_owned())?;
        snapshot_into(&source, &target)?;
        println!("[backup] wrote {target}");
        // Only the bookkeeping takes the shared connection, briefly.
        let db = vacuum_app.db();
        let now = crate::db::iso_now(&db).map_err(|e| e.to_string())?;
        setting_set(&db, "db_backup_last_at", &now).map_err(|e| e.0)?;
        setting_set(&db, "db_backup_last_path", &target).map_err(|e| e.0)
    })
    .await
    .map_err(|e| e.to_string())?;
    if let Err(error) = written {
        eprintln!("[backup] vacuum failed: {error}");
        return Ok(Pass::Failed);
    }

    let keep = parse_setting(&setting(app, "db_backup_keep", "24")?)?;
    let entries = match std::fs::read_dir(&dir) {
        Ok(read) => read
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>(),
        Err(error) => {
            eprintln!("[backup] prune scan failed: {error}");
            return Ok(Pass::Wrote {
                path: dest,
                pruned: 0,
            });
        }
    };
    let victims = prune_victims(&entries, keep);
    for name in &victims {
        if let Err(error) = std::fs::remove_file(Path::new(&dir).join(name)) {
            eprintln!("[backup] prune failed: {error}");
        }
    }
    if !victims.is_empty() {
        println!("[backup] pruned {} old backup(s)", victims.len());
    }
    Ok(Pass::Wrote {
        path: dest,
        pruned: victims.len(),
    })
}

/// `db_backup_loop`. Runs until an unparsable interval or keep value ends
/// it, like the release task.
pub async fn run(app: Arc<App>) {
    let minute = app.tuning.backup_minute;
    if let Err(error) = run_loop(&app, minute).await {
        eprintln!("[backup] loop stopped: {error}");
    }
}

async fn run_loop(app: &Arc<App>, minute: Duration) -> Result<(), String> {
    loop {
        let interval = parse_setting(&setting(app, "db_backup_interval_min", "0")?)?;
        if interval < 1 {
            tokio::time::sleep(minute).await;
            continue;
        }
        let minutes = u32::try_from(interval).unwrap_or(u32::MAX);
        tokio::time::sleep(minute.saturating_mul(minutes)).await;
        backup_once(app).await?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsafe_directories_are_refused() {
        for ok in [
            "./backups",
            "/var/lib/wg/bk",
            "a",
            "A-b_c.d/e",
            &"x".repeat(256),
        ] {
            assert!(safe_dir_path(ok), "{ok}");
        }
        for bad in [
            "",
            "a b",
            "x'; drop table nodes; --",
            "~/bk",
            "bk\n",
            "é",
            "$HOME",
            &"x".repeat(257),
        ] {
            assert!(!safe_dir_path(bad), "{bad}");
        }
    }

    #[test]
    fn names_and_pruning_keep_the_greatest_names() {
        assert_eq!(
            backup_path("./bk", 1_797_814_940_641),
            "./bk/witchgrid.db.bak.1797814940641"
        );
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let entries = names(&[
            "witchgrid.db.bak.1700000000003",
            "other",
            "witchgrid.db.bak.1700000000001",
            "witchgrid.db.bak.1700000000002",
            "witchgrid.db",
        ]);
        assert_eq!(
            prune_victims(&entries, 2),
            names(&["witchgrid.db.bak.1700000000001"])
        );
        assert_eq!(prune_victims(&entries, 24), Vec::<String>::new());
        // keep < 1 acts as 1.
        assert_eq!(prune_victims(&entries, 0).len(), 2);
        assert_eq!(prune_victims(&entries, -5).len(), 2);
        // Release defect: a foreign suffix sorting after the stamps wins.
        let foreign = names(&[
            "witchgrid.db.bak.0000000000001",
            "witchgrid.db.bak.zzz",
            "witchgrid.db.bak.1797814940641",
        ]);
        assert_eq!(
            prune_victims(&foreign, 1),
            names(&[
                "witchgrid.db.bak.0000000000001",
                "witchgrid.db.bak.1797814940641"
            ])
        );
    }

    #[test]
    fn settings_parse_like_explicit_i32() {
        assert_eq!(parse_setting("0"), Ok(0));
        assert_eq!(parse_setting("15"), Ok(15));
        assert_eq!(parse_setting(" 2"), Ok(2));
        assert_eq!(parse_setting("1.9"), Ok(1));
        assert_eq!(parse_setting("-3"), Ok(-3));
        assert!(parse_setting("").is_err());
        assert!(parse_setting("abc").is_err());
        assert!(parse_setting("2 ").is_err());
        assert!(parse_setting("9999999999").is_err());
    }
}
