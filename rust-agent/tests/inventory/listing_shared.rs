use super::{SCHEMA, clock, normalize, without_versions};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, io, path::Path};
use witchgrid_rust_agent::inventory::{
    listing_storage::{ListingEffects, ListingError, ListingRow, SharedView, list_services},
    vram_storage::VramReadError,
    vram_total::VramTotalError,
};

const ROWS: &str = include_str!("../fixtures/inventory_listing_shared.sql");
const VIEWS: &str = include_str!("../fixtures/inventory_listing_shared_values.json");
const CASES: [&str; 3] = ["agent-up", "agent-down", "overflow"];

struct Supplied {
    agent_alive: bool,
    trace: Vec<Value>,
    views: BTreeMap<String, Option<SharedView>>,
}

impl ListingEffects for Supplied {
    fn get_pid(&mut self) -> i32 {
        self.trace.push(json!(["get_pid"]));
        999
    }

    fn stopped_row_lingering(&mut self, row: &ListingRow) -> bool {
        self.trace.push(json!(["linger", row]));
        match row.id.as_str() {
            "skip" => false,
            "linger-up" | "linger-down" | "linger-server" => true,
            _ => panic!("unexpected stopped row: {}", row.id),
        }
    }

    fn process_alive(&mut self, pid: i32) -> bool {
        self.trace.push(json!(["alive", pid]));
        match pid {
            10 => true,
            40 => false,
            999 => self.agent_alive,
            _ => panic!("unexpected pid: {pid}"),
        }
    }

    fn row_profile_fp(&mut self, raw: Option<&str>) -> String {
        self.trace.push(json!(["fp", raw]));
        raw.map(|raw| format!("fp:{raw}")).unwrap_or_default()
    }

    fn shared_view(&mut self, _: &Connection, row: &ListingRow) -> Option<SharedView> {
        self.trace.push(json!(["shared", row]));
        self.views
            .remove(&row.id)
            .expect("unexpected shared callback")
    }
}

fn run_case(path: &Path, name: &str) -> Value {
    assert!(path.is_absolute());
    let bytes = fs::read(path).unwrap();
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let version: String = db
        .query_row("select sqlite_version()", [], |row| row.get(0))
        .unwrap();
    let before = clock(&db);
    let mut effects = Supplied {
        agent_alive: name != "agent-down",
        trace: Vec::new(),
        views: serde_json::from_str(VIEWS).unwrap(),
    };
    let listing = list_services(&db, &mut effects);
    let after = clock(&db);
    db.close().unwrap();
    assert_eq!(bytes, fs::read(path).unwrap());
    let result = if name == "overflow" {
        assert!(matches!(listing, Err(ListingError::Vram {
            id, error: VramReadError::Total(VramTotalError::Overflow { key_index: 1 })
        }) if id == "later"));
        assert_eq!(
            effects.views.keys().map(String::as_str).collect::<Vec<_>>(),
            ["later", "trailing"]
        );
        json!({"listing": null, "error": "overflow"})
    } else {
        assert!(effects.views.is_empty());
        json!({"listing": listing.unwrap(), "error": null})
    };
    let observation = json!({"version": version, "before": before, "after": after,
        "trace": effects.trace, "listing": result["listing"], "error": result["error"]});
    eprintln!("{name}: {observation}");
    observation
}

fn check(name: &str, observation: &Value) {
    let views: Value = serde_json::from_str(VIEWS).unwrap();
    let mut expected_trace = vec![json!(["get_pid"])];
    let expected_rows = [
        ("server-up", 10, true),
        ("linger-up", 999, true),
        ("linger-down", 999, false),
        ("linger-server", 999, false),
        ("member-up", 999, true),
        ("member-down", 999, false),
        ("foreign-up", 10, false),
        ("foreign-down", 10, false),
        ("server-down", 40, false),
        ("null-member", 10, true),
        ("null-down", 40, false),
        ("later", 999, true),
        ("trailing", 10, true),
    ];
    for (id, pid, _) in expected_rows {
        if id == "linger-up" {
            expected_trace.push(json!(["linger", "skip"]));
        }
        if id.starts_with("linger-") {
            expected_trace.push(json!(["linger", id]));
        } else {
            expected_trace.push(json!(["alive", pid]));
        }
        expected_trace.push(json!([
            "fp",
            if id == "member-up" {
                Some(r#"{"binary":"local"}"#)
            } else {
                None
            }
        ]));
        if name == "overflow" && id == "later" {
            break;
        }
        expected_trace.push(json!(["shared", id]));
    }
    let trace: Vec<_> = observation["trace"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| match event[0].as_str().unwrap() {
            "shared" | "linger" => json!([event[0], event[1]["id"]]),
            _ => event.clone(),
        })
        .collect();
    assert_eq!(trace, expected_trace);
    if name == "overflow" {
        assert_eq!(observation["error"], "overflow");
        assert!(observation["listing"].is_null());
        return;
    }
    assert!(observation["error"].is_null());
    let rows = observation["listing"].as_array().unwrap();
    assert_eq!(rows.len(), expected_rows.len());
    for (row, (id, pid, alive)) in rows.iter().zip(expected_rows) {
        assert_eq!(row["id"], id);
        assert_eq!(row["pid"], pid);
        assert_eq!(row["alive"], alive, "{id}");
        if views[id].is_null() {
            assert!(row.get("shared").is_none(), "{id}");
        } else {
            assert_eq!(row["shared"], views[id], "{id}");
        }
        if id.starts_with("linger-") {
            assert_eq!(row["state"], "stopping");
            assert_eq!(row["stopped_at"], "2025-01-19");
        } else {
            assert!(row.get("stopped_at").is_none());
        }
    }
}

#[test]
fn listing_shared_samples() {
    let dir = std::env::temp_dir().join(format!("witchgrid-listing-shared-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    for name in CASES {
        let path = dir.join(format!("{name}.db"));
        let db = Connection::open(&path).unwrap();
        db.execute_batch(SCHEMA).unwrap();
        db.execute_batch(ROWS).unwrap();
        if name == "overflow" {
            db.execute(
                "update services set vram_json = ? where id = 'later'",
                [r#"{"2":2147483647,"0":1,"1":-1}"#],
            )
            .unwrap();
        }
        db.close().unwrap();
        check(name, &normalize(run_case(&path, name)));
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
#[ignore = "replay supplies separate private SQLite files and pinned Hemlock listing observations"]
fn listing_shared_matches_pinned_source() {
    let cases: Value = serde_json::from_reader(io::stdin().lock()).unwrap();
    assert_eq!(cases.as_object().unwrap().len(), CASES.len());
    for name in CASES {
        let case = &cases[name];
        let actual = normalize(run_case(Path::new(case["path"].as_str().unwrap()), name));
        let source = normalize(case["observation"].clone());
        check(name, &actual);
        check(name, &source);
        let (actual, source) = without_versions(actual, source);
        assert_eq!(actual, source, "{name}");
    }
}
