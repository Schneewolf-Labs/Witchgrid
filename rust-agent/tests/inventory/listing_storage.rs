use std::{
    fs, io,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use witchgrid_rust_agent::inventory::{
    listing_storage::{ListingEffects, ListingError, ListingRow, list_services},
    vram_storage::{VramReadError, write_vram},
    vram_total::VramTotalError,
};

const SCHEMA: &str = include_str!("../fixtures/inventory_listing_storage.sql");
const NAMES: [&str; 3] = ["success", "overflow", "empty"];
const FIRST: &str = r#"{"3":3,"1":0}"#;
const LATER: &str = r#"{"2":7,"0":5}"#;
const OVERFLOW: &str = r#"{"2":2147483647,"0":1,"1":-1}"#;
const AT: &str = "2025-01-22 00:00:00";

#[derive(Default)]
struct Supplied {
    trace: Vec<Value>,
}

impl ListingEffects for Supplied {
    fn get_pid(&mut self) -> i32 {
        self.trace.push(json!(["get_pid"]));
        999
    }

    fn stopped_row_lingering(&mut self, row: &ListingRow) -> bool {
        self.trace.push(json!(["linger", row]));
        assert!(matches!(row.id.as_str(), "skip" | "linger"));
        row.id == "linger"
    }

    fn process_alive(&mut self, pid: i32) -> bool {
        self.trace.push(json!(["alive", pid]));
        assert!(matches!(pid, 10 | 40 | 50 | 60));
        pid != 40
    }

    fn row_profile_fp(&mut self, raw: Option<&str>) -> String {
        self.trace.push(json!(["fp", raw]));
        raw.map(|raw| format!("fp:{raw}")).unwrap_or_default()
    }

    fn shared_view_null(&mut self, _: &Connection, row: &ListingRow) {
        self.trace.push(json!(["shared", row]));
    }
}

fn clock(db: &Connection) -> i64 {
    db.query_row("select cast(strftime('%s','now') as integer)", [], |row| {
        row.get(0)
    })
    .unwrap()
}

fn run_case(path: &Path, name: &str) -> Value {
    assert!(path.is_absolute());
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap();
    assert!(db.is_autocommit());
    if name != "empty" {
        write_vram(&db, FIRST, AT, "first").unwrap();
        write_vram(
            &db,
            if name == "overflow" { OVERFLOW } else { LATER },
            AT,
            "later",
        )
        .unwrap();
    }
    db.close().unwrap();
    let bytes = fs::read(path).unwrap();
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let version: String = db
        .query_row("select sqlite_version()", [], |row| row.get(0))
        .unwrap();
    let before = clock(&db);
    let mut effects = Supplied::default();
    let listing = list_services(&db, &mut effects);
    let after = clock(&db);
    db.close().unwrap();
    assert_eq!(bytes, fs::read(path).unwrap());
    let result = match name {
        "overflow" => {
            assert!(matches!(listing, Err(ListingError::Vram {
                id, error: VramReadError::Total(VramTotalError::Overflow { key_index: 1 })
            }) if id == "later"));
            json!({"listing": null, "error": "overflow"})
        }
        "success" | "empty" => json!({"listing": listing.unwrap(), "error": null}),
        _ => unreachable!(),
    };
    let observation = json!({"version": version, "before": before, "after": after,
        "trace": effects.trace, "listing": result["listing"], "error": result["error"]});
    eprintln!("{name}: {observation}");
    observation
}

fn elapsed_base(date: &Value) -> i64 {
    let date = date.as_str().unwrap();
    let day: i64 = date.strip_prefix("2025-01-").unwrap().parse().unwrap();
    1_735_689_600 + (day - 1) * 86_400
}

fn normalize_elapsed(row: &mut Value, field: &str, base: i64, before: i64, after: i64) {
    let inferred = row[field].as_i64().unwrap() + base;
    assert!((before..=after).contains(&inferred), "{row}");
    row[field] = json!("verified-clock");
}

fn normalize(mut observation: Value) -> Value {
    let before = observation["before"].take().as_i64().unwrap();
    let after = observation["after"].take().as_i64().unwrap();
    assert!((0..=10).contains(&(after - before)), "{observation}");
    for event in observation["trace"].as_array_mut().unwrap() {
        if matches!(event[0].as_str(), Some("linger" | "shared")) {
            let row = &mut event[1];
            let start = elapsed_base(&row["started_at"]);
            let since = if row["stopped_at"].is_null() {
                start
            } else {
                elapsed_base(&row["stopped_at"])
            };
            // The two elapsed values come from the same query instant.
            assert_eq!(
                row["uptime_s"].as_i64().unwrap() + start,
                row["since_s"].as_i64().unwrap() + since
            );
            normalize_elapsed(row, "uptime_s", start, before, after);
            normalize_elapsed(row, "since_s", since, before, after);
        }
    }
    if let Some(rows) = observation["listing"].as_array_mut() {
        for row in rows {
            let start = elapsed_base(&row["started_at"]);
            normalize_elapsed(row, "uptime_s", start, before, after);
        }
    }
    observation
}

fn check(name: &str, observation: &Value) {
    let trace: Vec<_> = observation["trace"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| match event[0].as_str().unwrap() {
            "shared" | "linger" => json!([event[0], event[1]["id"]]),
            _ => event.clone(),
        })
        .collect();
    let mut expected = vec![json!(["get_pid"])];
    if name != "empty" {
        expected.extend([
            json!(["alive", 10]),
            json!(["fp", r#"{"binary":"local"}"#]),
            json!(["shared", "first"]),
            json!(["linger", "skip"]),
            json!(["linger", "linger"]),
            json!(["fp", r#"{"binary":null}"#]),
            json!(["shared", "linger"]),
            json!(["alive", 40]),
            json!(["fp", null]),
            json!(["shared", "failed"]),
            json!(["alive", 50]),
            json!(["fp", r#"{"binary":"local"}"#]),
        ]);
        if name == "success" {
            expected.extend([
                json!(["shared", "later"]),
                json!(["alive", 60]),
                json!(["fp", null]),
                json!(["shared", "trailing"]),
            ]);
        }
    }
    assert_eq!(trace, expected);
    match name {
        "empty" => assert_eq!(observation["listing"], json!([])),
        "overflow" => {
            assert!(observation["listing"].is_null());
            assert_eq!(observation["error"], "overflow");
        }
        "success" => {
            let rows = observation["listing"].as_array().unwrap();
            let ids: Vec<_> = rows.iter().map(|row| row["id"].as_str().unwrap()).collect();
            assert_eq!(ids, ["first", "linger", "failed", "later", "trailing"]);
            assert_eq!(rows[0]["vram_mb"], json!({"3":3,"1":0}));
            assert_eq!(rows[0]["vram_total_mb"], 3);
            assert_eq!(rows[0]["vram_measured_at"], AT);
            assert_eq!(rows[0]["gpus"], json!([3, 1]));
            assert_eq!(rows[0]["device"], "gpu");
            assert_eq!(rows[1]["state"], "stopping");
            assert_eq!(rows[1]["stopped_at"], "2025-01-11");
            assert_eq!(rows[1]["alive"], false);
            assert_eq!(rows[2]["state"], "failed");
            assert_eq!(rows[2]["alive"], false);
            assert_eq!(rows[2]["vram_measured_at"], Value::Null);
            assert_eq!(rows[3]["vram_mb"], json!({"2":7,"0":5}));
            assert_eq!(rows[3]["vram_total_mb"], 12);
            assert_eq!(rows[3]["vram_measured_at"], AT);
            for i in [1, 2, 4] {
                assert_eq!(rows[i]["vram_mb"], json!({}));
                assert_eq!(rows[i]["vram_total_mb"], 0);
                assert_eq!(rows[i]["device"], "cpu");
            }
            assert_eq!(rows[1]["vram_measured_at"], "2025-01-21 00:00:00");
            assert_eq!(rows[4]["vram_measured_at"], "2025-01-20 00:00:00");
            for (i, row) in rows.iter().enumerate() {
                assert_eq!(row.get("stopped_at").is_some(), i == 1);
                assert!(row.get("shared").is_none());
            }
        }
        _ => unreachable!(),
    }
}

#[test]
fn listing_storage_samples() {
    let dir = std::env::temp_dir().join(format!(
        "witchgrid-listing-storage-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    for name in NAMES {
        let path = dir.join(format!("{name}.db"));
        let db = Connection::open(&path).unwrap();
        db.execute_batch(SCHEMA).unwrap();
        if name == "empty" {
            db.execute(
                "delete from services where state in ('running','failed','stopped')",
                [],
            )
            .unwrap();
        }
        db.close().unwrap();
        check(name, &normalize(run_case(&path, name)));
    }
    fs::remove_dir_all(dir).unwrap();
}

/// Since the RUSTSEC-2026-0459 upgrade (14df087) the Rust agent runs the SQLite
/// bundled by libsqlite3-sys, while the pinned Hemlock source dlopens the
/// system library, so the two `sqlite_version()` values differ by design. Each
/// is checked against its own engine (the drivers check the source one against
/// Python's `sqlite3.sqlite_version`) and removed before the exact comparison.
fn without_versions(mut actual: Value, mut source: Value) -> (Value, Value) {
    let rust = actual.as_object_mut().unwrap().remove("version");
    assert_eq!(rust, Some(json!(rusqlite::version())));
    let pinned = source.as_object_mut().unwrap().remove("version");
    assert!(pinned.as_ref().is_some_and(Value::is_string), "{pinned:?}");
    (actual, source)
}

#[test]
#[ignore = "replay supplies separate private SQLite files and pinned Hemlock listing observations"]
fn listing_storage_matches_pinned_source() {
    let cases: Value = serde_json::from_reader(io::stdin().lock()).unwrap();
    assert_eq!(cases.as_object().unwrap().len(), NAMES.len());
    for name in NAMES {
        let case = &cases[name];
        let actual = normalize(run_case(Path::new(case["path"].as_str().unwrap()), name));
        let source = normalize(case["observation"].clone());
        check(name, &actual);
        check(name, &source);
        let (actual, source) = without_versions(actual, source);
        assert_eq!(actual, source, "{name}");
    }
}

#[path = "listing_shared.rs"]
mod listing_shared;

#[path = "listing_compose.rs"]
mod listing_compose;

#[path = "listing_member.rs"]
mod listing_member;

#[path = "listing_lingering.rs"]
mod listing_lingering;
