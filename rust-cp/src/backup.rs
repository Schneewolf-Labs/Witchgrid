//! The SQLite auto-backup loop, following v0.9.7 `cp/cp.hml`
//! (`db_backup_loop`, `safe_dir_path`), detached at startup.
//!
//! Every pass reads `db_backup_interval_min`. Below 1 the loop sleeps one
//! minute and reads it again (backups off, as in v0.9.7); otherwise it waits,
//! then: reads `db_backup_dir` (refused unless it is 1–256 characters of
//! `[A-Za-z0-9/._-]`), creates it, writes `<dir>/witchgrid.db.bak.<unix ms>`
//! with `VACUUM INTO` (on a separate connection, [`snapshot_into`]),
//! stamps `db_backup_last_at`/`db_backup_last_path`, then keeps the
//! `db_backup_keep` (at least 1, as in v0.9.7) newest backups and removes
//! the older ones. A relative directory is relative to the CP's working
//! directory.
//!
//! Release defects fixed here (C87, #69; rust-agent/DEVIATIONS.md):
//! - A value of `db_backup_interval_min` or `db_backup_keep` that `i32()`
//!   cannot parse ended the release loop for the life of the process,
//!   silently. Here it logs a `[backup]` warning naming the setting and the
//!   value and uses the default v0.9.7 uses when the setting is absent
//!   (interval `0`, off; keep `24`); the loop lives on and picks up a
//!   corrected value on its next read. Parsable values below 1 keep their
//!   v0.9.7 meaning (interval: off; keep: 1).
//! - Pruning sorted every `witchgrid.db.bak.*` name, so a foreign entry
//!   whose suffix sorts after the stamps (`witchgrid.db.bak.zzz`) was kept as
//!   "newest" while real backups were deleted. Here only names whose suffix
//!   is a stamp the CP writes ([`stamp_of`]: a decimal unix-ms value, no
//!   sign or leading zero) are counted, ordered by value and pruned; every
//!   other name is left alone.
//! - The release's first backup came one full interval after startup, so a
//!   CP restarted more often than its interval never backed up. Here the
//!   first pass comes [`crate::Tuning::backup_first_delay`] after the loop
//!   starts (the database is already open; the pass runs in the background
//!   and never holds up serving), unless the directory already holds a
//!   backup younger than one interval, in which case it comes when that one
//!   is an interval old. Later passes are an interval apart, as in v0.9.7.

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

/// The stamp of a backup name the CP wrote: `witchgrid.db.bak.` followed
/// by a unix-ms value exactly as [`backup_path`] formats it (ASCII digits,
/// no leading zero, fits in a `u64`). Any other name is foreign (C87).
pub fn stamp_of(name: &str) -> Option<u64> {
    let digits = name.strip_prefix(PREFIX)?;
    if digits.is_empty() || digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// The entries pruning removes: of the stamped backups ([`stamp_of`]),
/// all but the `keep` newest (at least 1, as in v0.9.7), oldest first.
/// Foreign names are neither counted nor removed (C87, #69).
pub fn prune_victims(entries: &[String], keep: i64) -> Vec<String> {
    let keep = usize::try_from(keep.max(1)).unwrap_or(usize::MAX);
    let mut baks: Vec<(u64, &String)> = entries
        .iter()
        .filter_map(|e| stamp_of(e).map(|stamp| (stamp, e)))
        .collect();
    baks.sort();
    let drop = baks.len().saturating_sub(keep);
    baks.into_iter()
        .take(drop)
        .map(|(_, name)| name.clone())
        .collect()
}

/// The newest stamp among `entries`, if any.
pub fn newest_stamp(entries: &[String]) -> Option<u64> {
    entries.iter().filter_map(|e| stamp_of(e)).max()
}

/// How long the first pass waits (C87, #69): `first_delay`, unless the
/// newest existing backup (`newest`, unix ms) is younger than `period` at
/// `now_ms`, in which case until it is `period` old. A stamp in the future
/// (a clock that went back) does not delay the first backup.
pub fn first_wait(
    newest: Option<u64>,
    now_ms: u128,
    period: Duration,
    first_delay: Duration,
) -> Duration {
    let Some(newest) = newest.map(u128::from).filter(|&n| n <= now_ms) else {
        return first_delay;
    };
    let age = Duration::from_millis(u64::try_from(now_ms - newest).unwrap_or(u64::MAX));
    period.saturating_sub(age).max(first_delay)
}

/// Explicit `i32(text)` on a setting value.
pub fn parse_setting(text: &str) -> Result<i64, String> {
    crate::bench::to_i32(&HValue::Str(text.to_owned()))
}

/// v0.9.7's `setting_get("db_backup_interval_min", "0")` default: off.
pub const DEFAULT_INTERVAL_MIN: i64 = 0;
/// v0.9.7's `setting_get("db_backup_keep", "24")` default.
pub const DEFAULT_KEEP: i64 = 24;

/// An integer setting as the loop uses it: the parsed value, or, when the
/// stored text is not one `i32()` accepts, `default` and the warning to log
/// (C87, #69: v0.9.7's loop dies on it instead).
pub fn int_setting(key: &str, text: &str, default: i64) -> (i64, Option<String>) {
    match parse_setting(text) {
        Ok(value) => (value, None),
        Err(_) => {
            let meaning = if key == "db_backup_interval_min" && default < 1 {
                " (backups off)"
            } else {
                ""
            };
            let warning = format!(
                "[backup] warning: {key} is not an integer: {text:?}; using the default {default}{meaning} until it is fixed"
            );
            (default, Some(warning))
        }
    }
}

fn unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

fn setting(app: &App, key: &str, default: &str) -> Result<String, String> {
    setting_get(&app.db(), key, default).map_err(|e| e.0)
}

/// [`int_setting`] on the stored value. A database error is logged and the
/// default used, so it does not end the loop either.
fn read_int(app: &App, key: &str, default: i64) -> (i64, Option<String>) {
    match setting(app, key, &default.to_string()) {
        Ok(text) => int_setting(key, &text, default),
        Err(error) => (
            default,
            Some(format!(
                "[backup] warning: cannot read {key}: {error}; using the default {default}"
            )),
        ),
    }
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

/// One backup pass. Every failure is logged and reported as a [`Pass`];
/// none ends the loop (C87, #69).
pub async fn backup_once(app: &Arc<App>) -> Pass {
    let dir = match setting(app, "db_backup_dir", "./backups") {
        Ok(dir) => dir,
        Err(error) => {
            eprintln!("[backup] cannot read db_backup_dir: {error}");
            return Pass::Failed;
        }
    };
    if !safe_dir_path(&dir) {
        eprintln!("[backup] refused: db_backup_dir contains unsafe chars: {dir}");
        return Pass::Refused;
    }
    if let Err(error) = std::fs::create_dir_all(&dir) {
        eprintln!("[backup] mkdir {dir} failed: {error}");
        return Pass::NoDir;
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
    .unwrap_or_else(|e| Err(e.to_string()));
    if let Err(error) = written {
        eprintln!("[backup] vacuum failed: {error}");
        return Pass::Failed;
    }

    let (keep, warning) = read_int(app, "db_backup_keep", DEFAULT_KEEP);
    if let Some(warning) = warning {
        eprintln!("{warning}");
    }
    let entries = match list_dir(&dir) {
        Ok(entries) => entries,
        Err(error) => {
            eprintln!("[backup] prune scan failed: {error}");
            return Pass::Wrote {
                path: dest,
                pruned: 0,
            };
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
    Pass::Wrote {
        path: dest,
        pruned: victims.len(),
    }
}

fn list_dir(dir: &str) -> std::io::Result<Vec<String>> {
    Ok(std::fs::read_dir(dir)?
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect())
}

/// When the first pass is due (see [`first_wait`]): from the stamps already
/// in the configured directory, if it is one the loop would use.
fn first_pass_wait(app: &App, period: Duration) -> Duration {
    let first_delay = app.tuning.backup_first_delay;
    let newest = setting(app, "db_backup_dir", "./backups")
        .ok()
        .filter(|dir| safe_dir_path(dir))
        .and_then(|dir| list_dir(&dir).ok())
        .and_then(|entries| newest_stamp(&entries));
    first_wait(newest, unix_ms(), period, first_delay)
}

/// `db_backup_loop`. Never ends (C87, #69): settings it cannot use are
/// logged and replaced by their defaults.
pub async fn run(app: Arc<App>) {
    let minute = app.tuning.backup_minute;
    // The last unusable interval warned about, so a bad value is reported
    // once (and again when it changes), not on every one-minute poll.
    let mut warned: Option<String> = None;
    let mut passes: u64 = 0;
    loop {
        let (interval, warning) = read_int(&app, "db_backup_interval_min", DEFAULT_INTERVAL_MIN);
        if warning != warned {
            if let Some(text) = &warning {
                eprintln!("{text}");
            }
            warned = warning;
        }
        if interval < 1 {
            tokio::time::sleep(minute).await;
            continue;
        }
        let minutes = u32::try_from(interval).unwrap_or(u32::MAX);
        let period = minute.saturating_mul(minutes);
        let wait = if passes == 0 {
            first_pass_wait(&app, period)
        } else {
            period
        };
        tokio::time::sleep(wait).await;
        backup_once(&app).await;
        passes += 1;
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
    fn names_and_pruning_keep_the_newest_stamps() {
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
        // keep < 1 acts as 1, as in v0.9.7.
        assert_eq!(prune_victims(&entries, 0).len(), 2);
        assert_eq!(prune_victims(&entries, -5).len(), 2);
        assert_eq!(newest_stamp(&entries), Some(1_700_000_000_003));
    }

    /// C87 (#69): only names the CP writes are counted and pruned; v0.9.7
    /// sorted every `witchgrid.db.bak.*` name, so `zzz` was kept as the
    /// newest while real backups were deleted.
    #[test]
    fn foreign_names_are_never_counted_or_pruned_c87() {
        for (name, stamp) in [
            ("witchgrid.db.bak.1797814940641", Some(1_797_814_940_641)),
            ("witchgrid.db.bak.1", Some(1)),
            ("witchgrid.db.bak.18446744073709551615", Some(u64::MAX)),
            ("witchgrid.db.bak.18446744073709551616", None),
            ("witchgrid.db.bak.0000000000001", None),
            ("witchgrid.db.bak.0", None),
            ("witchgrid.db.bak.", None),
            ("witchgrid.db.bak.zzz", None),
            ("witchgrid.db.bak.old", None),
            ("witchgrid.db.bak.1797814940641.tmp", None),
            ("witchgrid.db.bak.1797814940641-wal", None),
            ("witchgrid.db.bak.+1797814940641", None),
            ("witchgrid.db.bak. 1797814940641", None),
            ("witchgrid.db.bak.１２", None),
            ("x.witchgrid.db.bak.1797814940641", None),
            ("witchgrid.db", None),
        ] {
            assert_eq!(stamp_of(name), stamp, "{name}");
        }
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let entries = names(&[
            "witchgrid.db.bak.0000000000001",
            "witchgrid.db.bak.zzz",
            "witchgrid.db.bak.1797814940641",
            "witchgrid.db.bak.1797814940642",
            "witchgrid.db.bak.old",
        ]);
        // Two real backups, keep 2: nothing goes, foreign names included.
        assert_eq!(prune_victims(&entries, 2), Vec::<String>::new());
        // Keep 1: only the older real backup goes.
        assert_eq!(
            prune_victims(&entries, 1),
            names(&["witchgrid.db.bak.1797814940641"])
        );
        assert_eq!(newest_stamp(&entries), Some(1_797_814_940_642));
        assert_eq!(newest_stamp(&names(&["witchgrid.db.bak.zzz"])), None);
        // Stamps are ordered by value, not by text: a 14-digit stamp (from
        // 2286 on) is newer than every 13-digit one.
        let wide = names(&[
            "witchgrid.db.bak.10000000000000",
            "witchgrid.db.bak.9999999999999",
        ]);
        assert_eq!(
            prune_victims(&wide, 1),
            names(&["witchgrid.db.bak.9999999999999"])
        );
    }

    /// C87 (#69): the first pass is `first_delay` away unless a backup
    /// younger than one interval already exists.
    #[test]
    fn the_first_pass_waits_only_for_a_recent_backup_c87() {
        let minute = Duration::from_secs(60);
        let hour = minute * 60;
        let delay = Duration::from_secs(10);
        let now: u128 = 1_800_000_000_000;
        let ago = |d: Duration| Some(u64::try_from(now - d.as_millis()).unwrap());
        assert_eq!(first_wait(None, now, hour, delay), delay);
        assert_eq!(first_wait(ago(hour * 3), now, hour, delay), delay);
        assert_eq!(first_wait(ago(hour), now, hour, delay), delay);
        assert_eq!(first_wait(ago(minute * 20), now, hour, delay), minute * 40);
        // Never sooner than the startup delay.
        assert_eq!(
            first_wait(ago(hour - Duration::from_secs(1)), now, hour, delay),
            delay
        );
        assert_eq!(first_wait(ago(Duration::ZERO), now, hour, delay), hour);
        // A stamp from the future (the clock went back) is ignored.
        assert_eq!(
            first_wait(Some(u64::try_from(now).unwrap() + 5_000), now, hour, delay),
            delay
        );
    }

    /// C87 (#69): an unparsable value falls back to v0.9.7's default for an
    /// absent setting, with a warning naming the key and the value.
    #[test]
    fn unparsable_settings_fall_back_to_the_defaults_with_a_warning_c87() {
        assert_eq!(int_setting("db_backup_keep", "5", DEFAULT_KEEP), (5, None));
        assert_eq!(int_setting("db_backup_keep", "0", DEFAULT_KEEP), (0, None));
        assert_eq!(int_setting("db_backup_interval_min", "-3", 0), (-3, None));
        let (keep, warning) = int_setting("db_backup_keep", "x", DEFAULT_KEEP);
        assert_eq!(keep, 24);
        assert_eq!(
            warning.as_deref(),
            Some(
                "[backup] warning: db_backup_keep is not an integer: \"x\"; using the default 24 until it is fixed"
            )
        );
        let (interval, warning) =
            int_setting("db_backup_interval_min", "soon", DEFAULT_INTERVAL_MIN);
        assert_eq!(interval, 0);
        assert_eq!(
            warning.as_deref(),
            Some(
                "[backup] warning: db_backup_interval_min is not an integer: \"soon\"; using the default 0 (backups off) until it is fixed"
            )
        );
        // The value is quoted, so control characters can't forge log lines.
        let (_, warning) = int_setting("db_backup_keep", "1\n[backup] wrote x", DEFAULT_KEEP);
        assert!(!warning.unwrap().contains('\n'));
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
