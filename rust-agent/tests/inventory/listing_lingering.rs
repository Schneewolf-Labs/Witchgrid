use super::{SCHEMA, clock, normalize, without_versions};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::{fs, io, path::Path};
use witchgrid_rust_agent::inventory::{
    binary_lingering::BinaryLingeringInputs,
    listing_storage::{
        ListingEffects, ListingLingeringError, ListingRow, SharedView,
        list_services_with_binary_lingering,
    },
    member_capacity::MemberIntent,
    row_binary::NonStringBinary,
    shared_member::{MemberDiscoveryEffects, MemberProfile},
    shared_server::{ServerMetadata, ServerProfile},
};

const SQL: &str = include_str!("../fixtures/inventory_listing_compose.sql");
const LINGERING_SQL: &str = include_str!("../fixtures/inventory_listing_lingering.sql");
const PROFILES: &str = include_str!("../fixtures/inventory_capacity_compose_cases.json");
const CASES: &str = include_str!("../fixtures/inventory_listing_lingering_cases.json");

struct Supplied {
    trace: Vec<Value>,
    profiles: Value,
}

impl Supplied {
    fn parse(
        &mut self,
        raw: Option<&str>,
    ) -> Result<Option<ServerProfile<Option<MemberIntent>>>, &'static str> {
        self.trace.push(json!(["parse", raw]));
        let raw: Value = serde_json::from_str(raw.expect("fixture profiles are non-null")).unwrap();
        let tag = raw["fixture"].as_str().expect("fixture marker");
        if tag == "parse-refusal" {
            return Err("parse refusal");
        }
        let profile = self.profiles.get(tag).expect("unexpected profile");
        if profile.is_null() {
            return Ok(None);
        }
        let m = &profile["__shared_server"];
        let field = |value: &Value| serde_json::from_value::<Option<i32>>(value.clone()).unwrap();
        let metadata = (!m.is_null()).then(|| ServerMetadata {
            group: serde_json::from_value(m["group"].clone()).unwrap(),
            adapters: serde_json::from_value::<Option<Vec<String>>>(m["adapters"].clone())
                .unwrap()
                .unwrap_or_default(),
            slots: field(&m["slots"]),
            ctx_per_slot: field(&m["ctx_per_slot"]),
            context: field(&m["context"]),
            cache_ram_off: serde_json::from_value(m["cache_ram_off"].clone()).unwrap(),
        });
        let i = &profile["intent"];
        Ok(Some(ServerProfile {
            metadata,
            parsed: (!i.is_null()).then(|| MemberIntent {
                parallel_slots: field(&i["parallel_slots"]),
                context: field(&i["context"]),
            }),
        }))
    }
}

impl ListingEffects for Supplied {
    fn get_pid(&mut self) -> i32 {
        self.trace.push(json!(["get_pid"]));
        999
    }
    fn stopped_row_lingering(&mut self, _: &ListingRow) -> bool {
        panic!("legacy lingering callback reached")
    }
    fn process_alive(&mut self, pid: i32) -> bool {
        self.trace.push(json!(["alive", pid]));
        pid != 40 && pid != 34
    }
    fn row_profile_fp(&mut self, raw: Option<&str>) -> String {
        self.trace.push(json!(["fp", raw]));
        raw.map(|raw| format!("fp:{raw}")).unwrap_or_default()
    }
    fn shared_view(&mut self, _: &Connection, _: &ListingRow) -> Option<SharedView> {
        panic!("combined listing must not invoke the supplied view callback")
    }
}

fn parsed_value(profile: Option<&MemberProfile<Value>>) -> Value {
    profile.map_or(Value::Null, |profile| profile.parsed.clone())
}

impl MemberDiscoveryEffects for Supplied {
    type Profile = Value;
    // Deliberately distinct from the server parse error type.
    type Error = String;

    fn parse_or_null(&mut self, raw: Option<&str>) -> Option<MemberProfile<Value>> {
        self.trace.push(json!(["parse", raw]));
        let marker: Value = serde_json::from_str(raw.unwrap()).unwrap();
        let tag = marker["fixture"].as_str().unwrap();
        let profile = &self.profiles[tag];
        if profile.is_null() {
            return None;
        }
        Some(MemberProfile {
            share_group: profile["share_group"].as_str().map(str::to_owned),
            parsed: profile.clone(),
        })
    }

    fn profile_adapters(
        &mut self,
        profile: Option<&MemberProfile<Value>>,
    ) -> Result<impl Iterator<Item = Result<String, Self::Error>>, Self::Error> {
        let profile = parsed_value(profile);
        self.trace.push(json!(["adapters", profile]));
        let paths = match profile["share_group"].as_str() {
            Some("partial") => vec![Ok("/before"), Err("path refusal"), Ok("/after")],
            Some("refused") => return Err("adapter refusal".into()),
            _ => vec![Ok("/b"), Ok("/a"), Ok("/b")],
        };
        Ok(paths.into_iter().map(|path| {
            assert_ne!(path, Ok("/after"), "path after refusal was evaluated");
            path.map(str::to_owned).map_err(str::to_owned)
        }))
    }

    fn process_alive(&mut self, pid: i32) -> Result<bool, Self::Error> {
        Ok(ListingEffects::process_alive(self, pid))
    }

    fn profile_alias(
        &mut self,
        profile: Option<&MemberProfile<Value>>,
    ) -> Result<Option<String>, Self::Error> {
        let profile = parsed_value(profile);
        self.trace.push(json!(["alias", profile]));
        Ok(profile["alias"].as_str().map(str::to_owned))
    }
}

impl BinaryLingeringInputs for Supplied {
    fn get_pid(&mut self) -> i32 {
        ListingEffects::get_pid(self)
    }
    fn observe_row_binary(&mut self, raw: Option<&str>) {
        self.trace.push(json!(["row_binary", raw]));
    }
    fn group_alive(&mut self, pid: i32) -> bool {
        self.trace.push(json!(["group", pid]));
        pid == 32
    }
    fn process_alive(&mut self, pid: i32) -> bool {
        ListingEffects::process_alive(self, pid)
    }
    fn service_healthy(&mut self, pid: i32, binary: &str) -> bool {
        self.trace.push(json!(["health", pid, binary]));
        pid != 35
    }
}

fn cases() -> Value {
    serde_json::from_str(CASES).unwrap()
}

fn run_case(path: &Path, name: &str) -> Value {
    let bytes = fs::read(path).unwrap();
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let version: String = db
        .query_row("select sqlite_version()", [], |row| row.get(0))
        .unwrap();
    let before = clock(&db);
    let mut profiles = serde_json::from_str::<Value>(PROFILES).unwrap()["profiles"].clone();
    profiles["success-b"]["share_group"] = json!("partial");
    profiles["success-b"]["alias"] = json!("proxy-b");
    profiles["ctx-fail"]["share_group"] = json!("refused");
    profiles["success-a"]["share_group"] = json!("group's");
    profiles["success-a"]["alias"] = json!("proxy-a");
    let mut effects = Supplied {
        trace: vec![],
        profiles,
    };
    let listing = list_services_with_binary_lingering(&db, &mut effects, Supplied::parse);
    let after = clock(&db);
    db.close().unwrap();
    assert_eq!(bytes, fs::read(path).unwrap());
    let (listing, error) = match name {
        "lookup-refusal" | "first-refusal" | "shared-refusal" | "gpu-precedence" => {
            let (id, raw) = if name == "first-refusal" {
                ("local-ok", r#"{"binary":false}"#)
            } else {
                ("linger", r#"{"binary":42}"#)
            };
            assert!(
                matches!(listing, Err(ListingLingeringError::Binary { id: actual, error: NonStringBinary }) if actual == id)
            );
            assert_eq!(effects.trace.last().unwrap(), &json!(["row_binary", raw]));
            if name == "first-refusal" {
                assert_eq!(
                    effects.trace,
                    vec![
                        json!(["get_pid"]),
                        json!(["get_pid"]),
                        json!(["row_binary", raw])
                    ]
                );
            } else {
                assert!(
                    effects
                        .trace
                        .iter()
                        .any(|e| e == &json!(["fp", r#"{"fixture":"full"}"#]))
                );
                assert!(!effects.trace.iter().any(|e| e[0] == "adapters"));
            }
            (Value::Null, Some("non-string binary"))
        }
        "age-refusal" => {
            assert!(
                matches!(listing, Err(ListingLingeringError::Age { id, error })
                if id == "local-ok" && error == i32::try_from(i64::MAX).unwrap_err())
            );
            assert_eq!(effects.trace, vec![json!(["get_pid"])]);
            (Value::Null, Some("age refusal"))
        }
        "success" | "empty" => {
            let rows = listing.unwrap();
            let ids: Vec<_> = rows.iter().map(|r| r["id"].as_str().unwrap()).collect();
            if name == "empty" {
                assert!(ids.is_empty());
                assert_eq!(effects.trace, vec![json!(["get_pid"])]);
            } else {
                assert_eq!(
                    ids,
                    [
                        "local-ok",
                        "server",
                        "linger",
                        "failed",
                        "null",
                        "member-b",
                        "member-a",
                        "member-bad",
                        "member-other"
                    ]
                );
                assert_eq!(rows[0]["state"], "stopping");
                assert_eq!(rows[0]["alive"], false);
                assert_eq!(rows[0]["vram_total_mb"], 3);
                assert_eq!(rows[2]["state"], "stopping");
                assert_eq!(rows[2]["alive"], false);
                assert_eq!(rows[1]["shared"]["slots_in_use"], 7);
                assert_eq!(rows[2]["shared"]["role"], "server");
                assert_eq!(rows[6]["shared"]["server_id"], "server");
                assert_eq!(rows[6]["alive"], true);
                let expected = [
                    json!(["get_pid"]),
                    json!(["get_pid"]),
                    json!(["row_binary", r#"{"binary":"local"}"#]),
                    json!(["group", 32]),
                    json!(["fp", r#"{"binary":"local"}"#]),
                    json!(["get_pid"]),
                    json!(["row_binary", r#"{"binary":"local"}"#]),
                    json!(["group", 33]),
                    json!(["get_pid"]),
                    json!(["row_binary", r#"{"binary":"remote-dead"}"#]),
                    json!(["alive", 34]),
                    json!(["get_pid"]),
                    json!(["row_binary", r#"{"binary":"unhealthy"}"#]),
                    json!(["alive", 35]),
                    json!(["health", 35, "unhealthy"]),
                    json!(["get_pid"]),
                    json!(["alive", 10]),
                ];
                assert_eq!(&effects.trace[..expected.len()], &expected);
                assert!(effects.trace.windows(4).any(|t| t
                    == [
                        json!(["get_pid"]),
                        json!(["row_binary", r#"{"fixture":"partial"}"#]),
                        json!(["alive", 31]),
                        json!(["health", 31, "llama-server"])
                    ]));
            }
            (json!(rows), None)
        }
        _ => unreachable!(),
    };
    json!({"version":version,"before":before,"after":after,"trace":effects.trace,"listing":listing,"error":error})
}

#[test]
fn listing_lingering_samples() {
    let root = std::env::temp_dir().join(format!(
        "witchgrid-listing-lingering-{}",
        std::process::id()
    ));
    fs::create_dir(&root).unwrap();
    for (name, sql) in cases().as_object().unwrap() {
        let path = root.join(format!("{name}.db"));
        let db = Connection::open(&path).unwrap();
        db.execute_batch(SCHEMA).unwrap();
        db.execute_batch(SQL).unwrap();
        db.execute_batch(LINGERING_SQL).unwrap();
        db.execute_batch(sql.as_str().unwrap()).unwrap();
        db.close().unwrap();
        normalize(run_case(&path, name));
        if name == "lookup-refusal" {
            let db = Connection::open(&path).unwrap();
            db.execute(
                "update services set gpus_json = 'invalid' where id = 'linger'",
                [],
            )
            .unwrap();
            db.close().unwrap();
            normalize(run_case(&path, "gpu-precedence"));
        }
        if name == "success" {
            let db = Connection::open(&path).unwrap();
            db.execute(
                "update services set stopped_at = '1900-01-01' where id = 'local-ok'",
                [],
            )
            .unwrap();
            db.close().unwrap();
            normalize(run_case(&path, "age-refusal"));
        }
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "replay supplies separate private SQLite files and pinned source observations"]
fn listing_lingering_matches_pinned_source() {
    let observations: Value = serde_json::from_reader(io::stdin().lock()).unwrap();
    assert_eq!(
        observations.as_object().unwrap().len(),
        cases().as_object().unwrap().len()
    );
    for name in cases().as_object().unwrap().keys() {
        let case = &observations[name];
        let actual = normalize(run_case(Path::new(case["path"].as_str().unwrap()), name));
        let (actual, source) = without_versions(actual, normalize(case["observation"].clone()));
        assert_eq!(actual, source, "{name}");
    }
}

#[path = "listing_fingerprint.rs"]
mod listing_fingerprint;
