use std::{fs, io, path::Path};

use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;
use serde_json::{Value, json};
use witchgrid_rust_agent::inventory::{
    member_capacity::MemberIntent,
    shared_server::{
        ServerAggregationError, ServerMetadata, ServerProfile, aggregate_shared_server_with_intents,
    },
};

const SQL: &str = include_str!("../fixtures/inventory_shared_server.sql");
const EXTRA_SQL: &str = include_str!("../fixtures/inventory_capacity_compose.sql");
const CASES: &str = include_str!("../fixtures/inventory_capacity_compose_cases.json");

// Deserialize only reached fixture objects and require typed fields.
// Missing/null profile and intent retain the qualified nullable semantics.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Intent {
    parallel_slots: Option<i32>,
    context: Option<i32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Metadata {
    group: Option<String>,
    adapters: Option<Vec<String>>,
    slots: Option<i32>,
    ctx_per_slot: Option<i32>,
    context: Option<i32>,
    cache_ram_off: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    intent: Option<Intent>,
    #[serde(rename = "__shared_server")]
    metadata: Option<Metadata>,
}

fn run_case(path: &Path, sample: &Value, profiles: &Value) -> Value {
    let bytes = fs::read(path).unwrap();
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let mut trace = Vec::new();
    let row = &sample["row"];
    let result = aggregate_shared_server_with_intents(
        &db,
        row["share_key"].as_str(),
        row["profile_json"].as_str(),
        |raw| {
            trace.push(json!(["parse", raw]));
            let Some(raw) = raw else {
                return Ok(None);
            };
            if raw == "parse-refusal" {
                return Err("parse refusal");
            }
            let profile: Option<Profile> =
                serde_json::from_value(profiles.get(raw).expect("unexpected parse").clone())
                    .unwrap();
            Ok(profile.map(|profile| ServerProfile {
                metadata: profile.metadata.map(|metadata| ServerMetadata {
                    group: metadata.group,
                    adapters: metadata.adapters.unwrap_or_default(),
                    slots: metadata.slots,
                    ctx_per_slot: metadata.ctx_per_slot,
                    context: metadata.context,
                    cache_ram_off: metadata.cache_ram_off,
                }),
                parsed: profile.intent.map(|intent| MemberIntent {
                    parallel_slots: intent.parallel_slots,
                    context: intent.context,
                }),
            }))
        },
    );
    db.close().unwrap();
    assert_eq!(fs::read(path).unwrap(), bytes);
    let (view, error) = match result {
        Ok(view) => (json!(view), None),
        Err(ServerAggregationError::Parse(error)) => {
            assert_eq!(error, "parse refusal");
            (Value::Null, Some(error))
        }
        Err(ServerAggregationError::MembersQuery(error)) => {
            assert!(
                error.to_string().contains("no such table: services"),
                "{error}"
            );
            (Value::Null, Some("members query refusal"))
        }
        Err(ServerAggregationError::ProfilesQuery(error)) => {
            assert!(
                error.to_string().contains("no such column: profile_json"),
                "{error}"
            );
            (Value::Null, Some("profiles query refusal"))
        }
    };
    let observation = json!({"view": view, "error": error, "trace": trace});
    assert_eq!(observation, sample["expected"], "{}", sample["name"]);
    observation
}

#[test]
fn capacity_compose_samples() {
    let fixture: Value = serde_json::from_str(CASES).unwrap();
    let root =
        std::env::temp_dir().join(format!("witchgrid-capacity-compose-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    for sample in fixture["cases"].as_array().unwrap() {
        let path = root.join(format!("{}.db", sample["name"].as_str().unwrap()));
        let db = Connection::open(&path).unwrap();
        match sample["schema"].as_str().unwrap() {
            "normal" => {
                db.execute_batch(SQL).unwrap();
                db.execute_batch(EXTRA_SQL).unwrap();
            }
            "missing-table" => db
                .execute_batch("create table unused (id integer)")
                .unwrap(),
            "missing-profile-json" => {
                db.execute_batch(SQL).unwrap();
                db.execute_batch(EXTRA_SQL).unwrap();
                db.execute_batch("alter table services drop column profile_json")
                    .unwrap();
            }
            schema => panic!("unexpected schema: {schema}"),
        }
        db.close().unwrap();
        run_case(&path, sample, &fixture["profiles"]);
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "replay supplies separate private SQLite files and pinned source observations"]
fn capacity_compose_matches_pinned_source() {
    let fixture: Value = serde_json::from_str(CASES).unwrap();
    let cases = fixture["cases"].as_array().unwrap();
    let supplied: Value = serde_json::from_reader(io::stdin().lock()).unwrap();
    assert_eq!(supplied.as_object().unwrap().len(), cases.len());
    for sample in cases {
        let name = sample["name"].as_str().unwrap();
        let case = &supplied[name];
        let actual = run_case(
            Path::new(case["path"].as_str().unwrap()),
            sample,
            &fixture["profiles"],
        );
        assert_eq!(case["observation"], actual, "{name}");
    }
}
