use std::{fs, io, path::Path};

use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use witchgrid_rust_agent::inventory::shared_server::{
    ServerAggregationEffects, ServerAggregationError, ServerMetadata, ServerProfile,
    aggregate_shared_server,
};

const SQL: &str = include_str!("../fixtures/inventory_shared_server.sql");
const CASES: &str = include_str!("../fixtures/inventory_shared_server_cases.json");

struct Supplied<'a> {
    profiles: &'a Value,
    trace: Vec<Value>,
}

fn integer(value: &Value) -> Option<i32> {
    value.as_i64().map(|number| i32::try_from(number).unwrap())
}

impl ServerAggregationEffects for Supplied<'_> {
    type Profile = Value;
    type Error = &'static str;

    fn parse_or_null(
        &mut self,
        raw: Option<&str>,
    ) -> Result<Option<ServerProfile<Value>>, Self::Error> {
        self.trace.push(json!(["parse", raw]));
        let Some(raw) = raw else {
            return Ok(None);
        };
        if raw == "parse-refusal" {
            return Err("parse refusal");
        }
        let parsed = self.profiles.get(raw).expect("unexpected parse");
        let metadata = &parsed["__shared_server"];
        Ok((!parsed.is_null()).then(|| ServerProfile {
            metadata: (!metadata.is_null()).then(|| ServerMetadata {
                group: metadata["group"].as_str().map(str::to_owned),
                adapters: metadata["adapters"]
                    .as_array()
                    .map(|paths| {
                        paths
                            .iter()
                            .map(|path| path.as_str().unwrap().to_owned())
                            .collect()
                    })
                    .unwrap_or_default(),
                slots: integer(&metadata["slots"]),
                ctx_per_slot: integer(&metadata["ctx_per_slot"]),
                context: integer(&metadata["context"]),
                cache_ram_off: metadata["cache_ram_off"].as_bool(),
            }),
            parsed: parsed.clone(),
        }))
    }

    fn member_slots(&mut self, profile: Option<&Value>) -> Result<i32, Self::Error> {
        self.trace.push(json!(["slots", profile]));
        if let Some(profile) = profile {
            if profile["slot_error"] == true {
                return Err("slot refusal");
            }
            return Ok(integer(&profile["slots"]).unwrap());
        }
        Ok(1)
    }

    fn member_ctx_per_slot(&mut self, profile: Option<&Value>) -> Result<i32, Self::Error> {
        self.trace.push(json!(["ctx", profile]));
        if let Some(profile) = profile {
            if profile["ctx_error"] == true {
                return Err("context refusal");
            }
            return Ok(integer(&profile["ctx"]).unwrap());
        }
        Ok(512)
    }
}

fn run_case(path: &Path, sample: &Value, profiles: &Value) -> Value {
    let bytes = fs::read(path).unwrap();
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let mut effects = Supplied {
        profiles,
        trace: Vec::new(),
    };
    let row = &sample["row"];
    let result = aggregate_shared_server(
        &db,
        row["share_key"].as_str(),
        row["profile_json"].as_str(),
        &mut effects,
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
    let observation = json!({"view":view, "error":error, "trace": effects.trace});
    assert_eq!(observation, sample["expected"], "{}", sample["name"]);
    observation
}

#[test]
fn shared_server_samples() {
    let fixture: Value = serde_json::from_str(CASES).unwrap();
    let root = std::env::temp_dir().join(format!("witchgrid-shared-server-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    for sample in fixture["cases"].as_array().unwrap() {
        let path = root.join(format!("{}.db", sample["name"].as_str().unwrap()));
        let db = Connection::open(&path).unwrap();
        match sample["schema"].as_str().unwrap() {
            "normal" => db.execute_batch(SQL).unwrap(),
            "missing-table" => db
                .execute_batch("create table unused (id integer)")
                .unwrap(),
            "missing-profile-json" => {
                db.execute_batch(SQL).unwrap();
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
fn shared_server_matches_pinned_source() {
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
