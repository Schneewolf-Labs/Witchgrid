use std::{
    collections::HashMap,
    fs, io,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use witchgrid_rust_agent::inventory::{
    binary_compose::{
        BinaryCompositionError, BinaryLingeringCandidate, compose_ordered_inventory_with_write,
    },
    binary_lingering::BinaryLingeringInputs,
    compute_apps::ComputeApp,
    gpu_accum::{GpuAccumError, GpuAccumErrorKind, GpuUsageTotalError},
    gpu_compose::GpuCompositionError,
    main_sql::select_main_rows,
    measured_compose::SelectedMeasurementService,
    row_projection::MeasurementMetadata,
    vram_storage::{VramReadError, read_vram, write_vram},
    vram_total::VramTotalError,
};

const SCHEMA: &str = include_str!("../fixtures/inventory_vram_storage.sql");
const TRIGGER: &str = "create trigger block_second before update on services when old.id = 'second' begin select raise(abort, 'fixture write blocked'); end";
const NAMES: [&str; 4] = [
    "success",
    "total-overflow",
    "sql-failure",
    "accumulation-overflow",
];

struct Supplied;
impl BinaryLingeringInputs for Supplied {
    fn get_pid(&mut self) -> i32 {
        999
    }
    fn observe_row_binary(&mut self, _: Option<&str>) {}
    fn group_alive(&mut self, pid: i32) -> bool {
        assert_eq!(pid, 30);
        true
    }
    fn process_alive(&mut self, _: i32) -> bool {
        panic!("unexpected process_alive")
    }
    fn service_healthy(&mut self, _: i32, _: &str) -> bool {
        panic!("unexpected service_healthy")
    }
}

fn clock(db: &Connection) -> String {
    db.query_row("select datetime('now')", [], |row| row.get(0))
        .unwrap()
}

fn snapshot(db: &Connection) -> Vec<(String, Option<String>, Option<String>)> {
    db.prepare("select id, vram_json, vram_measured_at from services order by id")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn run_case(path: &Path, name: &str) -> Value {
    assert!(path.is_absolute());
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap();
    assert!(db.is_autocommit());
    let initial = snapshot(&db);
    let before = clock(&db);
    let timestamp = clock(&db);
    let rows = select_main_rows(&db).unwrap();
    assert_eq!(
        rows.iter()
            .map(|row| row.id.as_deref().unwrap())
            .collect::<Vec<_>>(),
        ["first", "second", "empty", "pid-one", "agent", "expired"]
    );
    let mut candidates: Vec<_> = rows
        .iter()
        .map(|row| BinaryLingeringCandidate {
            service: SelectedMeasurementService {
                row: MeasurementMetadata {
                    id: row.id.as_deref().unwrap(),
                    profile: &row.profile,
                    port: i32::try_from(row.port).unwrap(),
                    pid: i32::try_from(row.pid).unwrap(),
                    state: &row.state,
                    gpus_json: row.gpus_json.as_deref(),
                    uptime_s: row.uptime_s,
                    profile_fp: "fp-local",
                },
                share_role: row.share_role.as_deref(),
                members: &[],
            },
            since_s: row.since_s.map(|v| i32::try_from(v).unwrap()),
            profile_json: row.profile_json.as_deref(),
            inputs: Supplied,
        })
        .collect();
    let apps = [
        ComputeApp {
            pid: 10,
            gpu_index: 3,
            used_mb: 3,
        },
        ComputeApp {
            pid: 10,
            gpu_index: 1,
            used_mb: 0,
        },
        ComputeApp {
            pid: 20,
            gpu_index: 2,
            used_mb: if name.ends_with("overflow") {
                i32::MAX
            } else {
                7
            },
        },
        ComputeApp {
            pid: 20,
            gpu_index: if name == "accumulation-overflow" {
                2
            } else {
                0
            },
            used_mb: 5,
        },
    ];
    let mut attempts = Vec::new();
    let result = compose_ordered_inventory_with_write(
        &timestamp,
        &mut candidates,
        &apps,
        None,
        999,
        &HashMap::new(),
        |index, per, now, id| {
            attempts.push(json!([index, per, now, id]));
            write_vram(&db, per, now, id).map_err(|error| error.to_string())
        },
    );
    let after = clock(&db);
    assert!(before <= timestamp && timestamp <= after);
    let first = "{\"3\":3,\"1\":0}";
    let second = if name == "total-overflow" {
        "{\"2\":2147483647,\"0\":5}"
    } else {
        "{\"2\":7,\"0\":5}"
    };
    let mut expected_attempts = vec![json!([0, first, timestamp, "first"])];
    if name != "accumulation-overflow" {
        expected_attempts.push(json!([1, second, timestamp, "second"]));
    }
    if name == "success" {
        expected_attempts.push(json!([2, "{}", timestamp, "empty"]));
    }
    assert_eq!(attempts, expected_attempts);
    match name {
        "success" => {
            let result = result.unwrap();
            assert_eq!(result["measured_at"], timestamp);
            assert_eq!(
                result["services"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|r| r["id"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                ["first", "second", "empty"]
            );
            assert_eq!(result["services"][0]["vram_total_mb"], 3);
            assert_eq!(result["services"][1]["vram_total_mb"], 12);
            assert_eq!(result["services"][2]["vram_total_mb"], 0);
        }
        "total-overflow" => assert_eq!(
            result,
            Err(BinaryCompositionError::Measurement(
                GpuCompositionError::Services(GpuUsageTotalError::Total {
                    service_index: 1,
                    kind: VramTotalError::Overflow { key_index: 1 }
                })
            ))
        ),
        "sql-failure" => assert_eq!(
            result,
            Err(BinaryCompositionError::Write {
                query_index: 1,
                error: "fixture write blocked".into()
            })
        ),
        "accumulation-overflow" => assert_eq!(
            result,
            Err(BinaryCompositionError::Measurement(
                GpuCompositionError::Services(GpuUsageTotalError::Accumulation(GpuAccumError {
                    service_index: 1,
                    app_index: 3,
                    kind: GpuAccumErrorKind::Overflow { gpu_index: 2 }
                }))
            ))
        ),
        _ => unreachable!(),
    }
    assert!(db.is_autocommit());
    db.close().unwrap();
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let actual = snapshot(&db);
    let mut expected = initial;
    for (id, raw, at) in &mut expected {
        let replacement = match id.as_str() {
            "first" => Some(first),
            "second" if matches!(name, "success" | "total-overflow") => Some(second),
            "empty" if name == "success" => Some("{}"),
            _ => None,
        };
        if let Some(replacement) = replacement {
            *raw = Some(replacement.into());
            *at = Some(timestamp.clone());
        }
    }
    assert_eq!(actual, expected, "reopened raw fields: {name}");
    let rows: Vec<_> = actual
        .iter()
        .map(|(id, raw, at)| {
            let projected = match read_vram(raw.as_deref(), at.as_deref()) {
                Ok(value) => json!({"fields": value, "error": null}),
                Err(VramReadError::Total(VramTotalError::Overflow { key_index: 1 })) => {
                    assert_eq!((name, id.as_str()), ("total-overflow", "second"));
                    json!({"fields": null, "error": "overflow"})
                }
                other => panic!("unexpected readback: {other:?}"),
            };
            json!({"id": id, "raw": raw, "timestamp": at, "projection": projected})
        })
        .collect();
    let version: String = db
        .query_row("select sqlite_version()", [], |row| row.get(0))
        .unwrap();
    eprintln!(
        "{name}: SQLite {version}, {before}..={after}, reopened rows: {}",
        json!(rows)
    );
    json!({"timestamp": timestamp, "rows": rows})
}

#[test]
fn measurement_vram_storage_samples() {
    let dir = std::env::temp_dir().join(format!(
        "witchgrid-vram-storage-test-{}-{}",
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
        if name == "sql-failure" {
            db.execute_batch(TRIGGER).unwrap();
        }
        db.close().unwrap();
        run_case(&path, name);
    }
    fs::remove_dir_all(dir).unwrap();
    for raw in [
        "{\"0\":1,\"0\":2}",
        "{\"01\":1}",
        "{\"0\":1.5}",
        "{\"0\":2147483648}",
        "[]",
        "malformed",
    ] {
        assert!(read_vram(Some(raw), None).is_err(), "{raw}");
    }
    assert!(matches!(
        read_vram(Some("{\"2\":2147483647,\"0\":1,\"1\":-1}"), None),
        Err(VramReadError::Total(VramTotalError::Overflow {
            key_index: 1
        }))
    ));
    assert_eq!(
        read_vram(Some("{\"2\":2147483647,\"1\":-1,\"0\":1}"), None)
            .unwrap()
            .vram_total_mb,
        i32::MAX
    );
}

// Clock values are verified against each execution's actual SQLite clock.
// Compare all persisted fields after normalizing only successful write times.
fn normalize(mut observation: Value) -> Value {
    let time = observation["timestamp"].take();
    for row in observation["rows"].as_array_mut().unwrap() {
        if row["timestamp"] == time {
            row["timestamp"] = json!("measured-now");
            if !row["projection"]["fields"].is_null() {
                assert_eq!(row["projection"]["fields"]["vram_measured_at"], time);
                row["projection"]["fields"]["vram_measured_at"] = json!("measured-now");
            }
        }
    }
    observation
}

#[test]
#[ignore = "replay supplies separate private file fixtures and fresh Hemlock readbacks"]
fn measurement_vram_storage_matches_pinned_source() {
    let cases: Value = serde_json::from_reader(io::stdin().lock()).unwrap();
    assert_eq!(cases.as_object().unwrap().len(), NAMES.len());
    for name in NAMES {
        let case = &cases[name];
        let actual = run_case(Path::new(case["path"].as_str().unwrap()), name);
        assert_eq!(
            normalize(actual),
            normalize(case["observation"].clone()),
            "{name}"
        );
    }
}
