use std::{io, path::Path};

use rusqlite::{Connection, OpenFlags, params};
use serde::Deserialize;
use serde_json::{Value, json};
use witchgrid_rust_agent::inventory::main_sql::select_main_rows;

const FIXTURE: &str = include_str!("../fixtures/inventory_main_sql_cases.json");
const CLOCK: &str = "select cast(strftime('%s','now') as integer)";

#[derive(Deserialize)]
struct Fixture {
    schema: String,
    rows: Vec<Value>,
    groups: Vec<Vec<usize>>,
}

#[derive(Deserialize)]
struct Observation {
    before: i64,
    after: i64,
    version: String,
    rows: Vec<Value>,
}

#[derive(Deserialize)]
struct SourceCase {
    path: String,
    observation: Observation,
}

#[derive(Deserialize)]
struct Source {
    main: SourceCase,
    dynamic: SourceCase,
    empty: SourceCase,
}

fn fixture() -> Fixture {
    serde_json::from_str(FIXTURE).unwrap()
}

fn insert(db: &Connection, row: &Value) {
    db.execute(
        "insert into services values (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            row["id"].as_str(),
            row["profile"].as_str().unwrap(),
            row["pid"].as_i64().unwrap(),
            row["port"].as_i64().unwrap(),
            row["state"].as_str().unwrap(),
            row["gpus_json"].as_str(),
            row["profile_json"].as_str(),
            row["share_role"].as_str(),
            row["share_key"].as_str(),
            row["stopped_at"].as_str(),
            row["started_at"].as_str().unwrap(),
        ],
    )
    .unwrap();
}

fn observe(db: &Connection) -> Observation {
    let version = db
        .query_row("select sqlite_version()", [], |r| r.get(0))
        .unwrap();
    let before = db.query_row(CLOCK, [], |r| r.get(0)).unwrap();
    let rows = select_main_rows(db).unwrap();
    let after = db.query_row(CLOCK, [], |r| r.get(0)).unwrap();
    Observation {
        before,
        after,
        version,
        rows: rows
            .into_iter()
            .map(|row| serde_json::to_value(row).unwrap())
            .collect(),
    }
}

fn stable_fields(mut row: Value, stored: bool) -> Value {
    let fields = row.as_object_mut().unwrap();
    if stored {
        for key in ["started_at", "started_epoch", "stopped_epoch"] {
            fields.remove(key).unwrap();
        }
    } else {
        for key in ["since_s", "uptime_s"] {
            fields.remove(key).unwrap();
        }
    }
    row
}

// An independently known base epoch and the observed age identify a possible
// query clock. A stored 'now' is evaluated within that same SQLite step.
// Malformed dates give NULL. Each static age must fit its own query's bracket.
fn validate_age(
    timestamp: &Value,
    epoch: &Value,
    age: &Value,
    observation: &Observation,
) -> Option<i64> {
    if timestamp == "now" {
        assert_eq!(age, &json!(0));
        None
    } else if let Some(epoch) = epoch.as_i64() {
        let inferred = epoch.checked_add(age.as_i64().unwrap()).unwrap();
        assert!(
            (observation.before..=observation.after).contains(&inferred),
            "{timestamp}: epoch={epoch} age={age} inferred={inferred} outside {}..={}",
            observation.before,
            observation.after
        );
        Some(inferred)
    } else {
        assert!(epoch.is_null());
        assert!(age.is_null(), "{timestamp}: {age}");
        None
    }
}

fn check_observation(fixture: &Fixture, observation: &Observation) -> Vec<Value> {
    assert!((0..=10).contains(&(observation.after - observation.before)));
    eprintln!(
        "SQLite {} clock bracket {}..={} ({} rows)",
        observation.version,
        observation.before,
        observation.after,
        observation.rows.len()
    );
    assert_eq!(
        observation.rows.len(),
        fixture.groups.iter().map(Vec::len).sum::<usize>()
    );
    let mut offset = 0;
    let mut canonical = Vec::new();
    for group in &fixture.groups {
        // The explicitly expected groups verify descending started_at before
        // sorting within ties. Duplicate selected rows retain their count.
        let mut expected: Vec<_> = group.iter().map(|&index| &fixture.rows[index]).collect();
        expected.sort_by_key(|row| stable_fields((*row).clone(), true).to_string());
        let mut actual: Vec<_> = observation.rows[offset..offset + group.len()]
            .iter()
            .collect();
        actual.sort_by_key(|row| stable_fields((*row).clone(), false).to_string());
        offset += group.len();
        for (stored, selected) in expected.into_iter().zip(actual) {
            let stable = stable_fields(selected.clone(), false);
            assert_eq!(stable, stable_fields(stored.clone(), true));
            let (since_base, since_epoch) = if stored["stopped_at"].is_null() {
                (&stored["started_at"], &stored["started_epoch"])
            } else {
                (&stored["stopped_at"], &stored["stopped_epoch"])
            };
            let since = validate_age(since_base, since_epoch, &selected["since_s"], observation);
            let uptime = validate_age(
                &stored["started_at"],
                &stored["started_epoch"],
                &selected["uptime_s"],
                observation,
            );
            if let (Some(since), Some(uptime)) = (since, uptime) {
                assert_eq!(since, uptime, "same SQLite row/step must use the same now");
            }
            // Replace valid ages by their known bases only after qualifying
            // the actual values. This makes cross-query comparisons insensitive
            // to second boundaries without weakening NULL/type assertions.
            let mut normalized = stable;
            normalized["since_s"] = if since_base == "now" {
                json!("now")
            } else {
                since_epoch.clone()
            };
            normalized["uptime_s"] = if stored["started_at"] == "now" {
                json!("now")
            } else {
                stored["started_epoch"].clone()
            };
            canonical.push(normalized);
        }
    }
    canonical
}

#[test]
fn measurement_main_sql_samples() {
    let fixture = fixture();
    let db = Connection::open_in_memory().unwrap();
    assert!(select_main_rows(&db).is_err());
    db.execute_batch(&fixture.schema).unwrap();
    assert!(select_main_rows(&db).unwrap().is_empty());
    for row in &fixture.rows {
        insert(&db, row);
    }
    db.execute_batch("pragma query_only=ON").unwrap();
    check_observation(&fixture, &observe(&db));
}

fn read_only(case: &SourceCase) -> Connection {
    let path = Path::new(&case.path);
    assert!(path.is_absolute());
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap()
}

#[test]
#[ignore = "replay supplies private read-only databases and actual Hemlock observations"]
fn measurement_main_sql_matches_pinned_source() {
    let source: Source = serde_json::from_reader(io::stdin().lock()).unwrap();
    let fixture = fixture();
    let db = read_only(&source.main);
    assert_eq!(
        check_observation(&fixture, &observe(&db)),
        check_observation(&fixture, &source.main.observation)
    );
    let empty = read_only(&source.empty);
    assert!(source.empty.observation.rows.is_empty());
    assert!(select_main_rows(&empty).unwrap().is_empty());
    let dynamic = read_only(&source.dynamic);
    assert_eq!(source.dynamic.observation.rows.len(), 1);
    assert_eq!(source.dynamic.observation.rows[0]["pid"], json!(1.25));
    assert!(matches!(
        select_main_rows(&dynamic),
        Err(rusqlite::Error::InvalidColumnType(
            2,
            _,
            rusqlite::types::Type::Real
        ))
    ));
    eprintln!("Dynamic REAL pid: Hemlock returned 1.25, typed Rust selection refused REAL");
}
