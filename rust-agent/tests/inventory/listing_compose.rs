use super::{SCHEMA, clock, normalize, without_versions};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::{fs, io, path::Path};
use witchgrid_rust_agent::inventory::{
    listing_storage::{
        ListingCompositionError, ListingEffects, ListingError, ListingRow, SharedView,
        list_services_with_intents,
    },
    member_capacity::MemberIntent,
    shared_member::{MemberDiscoveryEffects, MemberProfile, discover_shared_member},
    shared_server::{ServerAggregationError, ServerMetadata, ServerProfile},
    vram_storage::VramReadError,
    vram_total::VramTotalError,
};

const SQL: &str = include_str!("../fixtures/inventory_listing_compose.sql");
const PROFILES: &str = include_str!("../fixtures/inventory_capacity_compose_cases.json");
const CASES: [&str; 6] = [
    "success",
    "server-refusal",
    "member-refusal",
    "later-refusal",
    "vram-first",
    "empty",
];

fn profile_raw(tag: &str) -> String {
    json!({"fixture": tag}).to_string()
}

struct Supplied {
    trace: Vec<Value>,
    profiles: Value,
    callbacks: Vec<String>,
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
    fn stopped_row_lingering(&mut self, row: &ListingRow) -> bool {
        self.trace.push(json!(["linger", row]));
        row.id != "skip"
    }
    fn process_alive(&mut self, pid: i32) -> bool {
        self.trace.push(json!(["alive", pid]));
        pid != 40
    }
    fn row_profile_fp(&mut self, raw: Option<&str>) -> String {
        self.trace.push(json!(["fp", raw]));
        raw.map(|raw| format!("fp:{raw}")).unwrap_or_default()
    }
    fn shared_view(&mut self, db: &Connection, row: &ListingRow) -> Option<SharedView> {
        assert_ne!(row.share_role.as_deref(), Some("server"));
        self.callbacks.push(row.id.clone());
        // Exercise the existing supplied member callback with independently
        // supplied member effects. Production composition does not discover members.
        discover_shared_member(
            db,
            row.share_role.as_deref(),
            row.share_key.as_deref(),
            row.profile_json.as_deref(),
            self,
        )
        .unwrap()
    }
}
impl MemberDiscoveryEffects for Supplied {
    type Profile = ();
    type Error = &'static str;

    fn parse_or_null(&mut self, raw: Option<&str>) -> Option<MemberProfile<()>> {
        self.parse(raw).unwrap().map(|_| MemberProfile {
            share_group: None,
            parsed: (),
        })
    }
    fn profile_adapters(
        &mut self,
        _: Option<&MemberProfile<()>>,
    ) -> Result<impl Iterator<Item = Result<String, Self::Error>>, Self::Error> {
        self.trace.push(json!(["adapters"]));
        Ok([Ok("/supplied/a".to_owned()), Ok("/supplied/b".to_owned())].into_iter())
    }
    fn process_alive(&mut self, pid: i32) -> Result<bool, Self::Error> {
        Ok(ListingEffects::process_alive(self, pid))
    }
    fn profile_alias(
        &mut self,
        _: Option<&MemberProfile<()>>,
    ) -> Result<Option<String>, Self::Error> {
        self.trace.push(json!(["alias"]));
        Ok(Some("supplied-alias".into()))
    }
}

fn run_case(path: &Path, name: &str) -> Value {
    let bytes = fs::read(path).unwrap();
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let version: String = db
        .query_row("select sqlite_version()", [], |row| row.get(0))
        .unwrap();
    let before = clock(&db);
    let mut effects = Supplied {
        trace: vec![],
        profiles: serde_json::from_str::<Value>(PROFILES).unwrap()["profiles"].clone(),
        callbacks: vec![],
    };
    let listing = list_services_with_intents(&db, &mut effects, Supplied::parse);
    let after = clock(&db);
    db.close().unwrap();
    assert_eq!(bytes, fs::read(path).unwrap());
    let (listing, error) = match name {
        "server-refusal" | "member-refusal" | "later-refusal" => {
            let failed_id = if name == "later-refusal" {
                "failed"
            } else {
                "server"
            };
            assert!(matches!(listing, Err(ListingCompositionError::Server {
                id, error: ServerAggregationError::Parse("parse refusal")
            }) if id == failed_id));
            assert!(effects.callbacks.is_empty());
            (Value::Null, Some("parse refusal"))
        }
        "vram-first" => {
            assert!(
                matches!(listing, Err(ListingCompositionError::Listing(ListingError::Vram {
                id, error: VramReadError::Total(VramTotalError::Overflow { key_index: 1 })
            })) if id == "server")
            );
            assert!(effects.callbacks.is_empty());
            (Value::Null, Some("overflow"))
        }
        "success" | "empty" => {
            let rows = listing.unwrap();
            if name == "empty" {
                assert!(rows.is_empty());
                assert!(effects.callbacks.is_empty());
            } else {
                assert_eq!(
                    effects.callbacks,
                    [
                        "linger-member",
                        "null",
                        "member-b",
                        "member-a",
                        "member-bad",
                        "member-other"
                    ]
                );
                assert_eq!(rows.len(), 9);
                assert_eq!(rows[0]["shared"]["slots_in_use"], 7);
                assert_eq!(rows[0]["shared"]["ctx_per_slot_in_use"], 4096);
                assert_eq!(
                    rows[0]["shared"]["members"],
                    json!([
                        {"profile":"invalid","port":8003}, {"profile":"first","port":8001}, {"profile":"second","port":8002}
                    ])
                );
                assert_eq!(rows[1]["state"], "stopping");
                assert_eq!(rows[1]["alive"], false);
                assert_eq!(rows[1]["shared"]["members"], json!([]));
                assert_eq!(rows[2]["shared"]["slots_in_use"], 3);
                assert_eq!(rows[3]["alive"], true);
                assert_eq!(rows[3]["shared"]["alias"], "supplied-alias");
                assert!(rows[4].get("shared").is_none());
                assert_eq!(rows[5]["alive"], true);
                assert_eq!(rows[7]["alive"], false);
                assert_eq!(rows[8]["alive"], false);
            }
            (json!(rows), None)
        }
        _ => unreachable!(),
    };
    let trace = &effects.trace;
    match name {
        "server-refusal" => assert_eq!(
            trace,
            &vec![
                json!(["get_pid"]),
                json!(["alive", 10]),
                json!(["fp", profile_raw("parse-refusal")]),
                json!(["parse", profile_raw("parse-refusal")])
            ]
        ),
        "member-refusal" => assert_eq!(
            trace,
            &vec![
                json!(["get_pid"]),
                json!(["alive", 10]),
                json!(["fp", profile_raw("full")]),
                json!(["parse", profile_raw("full")]),
                json!(["parse", profile_raw("ctx-fail")]),
                json!(["parse", profile_raw("parse-refusal")])
            ]
        ),
        "later-refusal" => {
            assert_eq!(
                &trace[..7],
                &[
                    json!(["get_pid"]),
                    json!(["alive", 10]),
                    json!(["fp", profile_raw("full")]),
                    json!(["parse", profile_raw("full")]),
                    json!(["parse", profile_raw("ctx-fail")]),
                    json!(["parse", profile_raw("success-a")]),
                    json!(["parse", profile_raw("slot-fail")]),
                ]
            );
            assert_eq!(trace.len(), 14);
            assert_eq!(
                &trace[11..],
                &[
                    json!(["alive", 40]),
                    json!(["fp", profile_raw("parse-refusal")]),
                    json!(["parse", profile_raw("parse-refusal")]),
                ]
            );
        }
        "vram-first" => assert_eq!(
            trace,
            &vec![
                json!(["get_pid"]),
                json!(["alive", 10]),
                json!(["fp", profile_raw("parse-refusal")])
            ]
        ),
        "empty" => assert_eq!(trace, &vec![json!(["get_pid"])]),
        "success" => assert_eq!(
            &trace[..7],
            &[
                json!(["get_pid"]),
                json!(["alive", 10]),
                json!(["fp", profile_raw("full")]),
                json!(["parse", profile_raw("full")]),
                json!(["parse", profile_raw("ctx-fail")]),
                json!(["parse", profile_raw("success-a")]),
                json!(["parse", profile_raw("slot-fail")])
            ]
        ),
        _ => unreachable!(),
    }
    json!({"version":version,"before":before,"after":after,"trace":trace,"listing":listing,"error":error})
}

#[test]
fn listing_compose_samples() {
    let root =
        std::env::temp_dir().join(format!("witchgrid-listing-compose-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    for name in CASES {
        let path = root.join(format!("{name}.db"));
        let db = Connection::open(&path).unwrap();
        db.execute_batch(SCHEMA).unwrap();
        db.execute_batch(SQL).unwrap();
        match name {
            "server-refusal" | "member-refusal" | "later-refusal" | "vram-first" => {
                let id = match name {
                    "member-refusal" => "member-a",
                    "later-refusal" => "failed",
                    _ => "server",
                };
                db.execute(
                    "update services set profile_json = ? where id = ?",
                    [profile_raw("parse-refusal").as_str(), id],
                )
                .unwrap();
                if name == "vram-first" {
                    db.execute_batch(r#"update services set vram_json = '{"2":2147483647,"0":1,"1":-1}' where id = 'server'"#).unwrap();
                }
            }
            "empty" => db
                .execute_batch("delete from services where state != 'dead'")
                .unwrap(),
            _ => {}
        }
        db.close().unwrap();
        normalize(run_case(&path, name));
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "replay supplies separate private SQLite files and pinned source observations"]
fn listing_compose_matches_pinned_source() {
    let cases: Value = serde_json::from_reader(io::stdin().lock()).unwrap();
    assert_eq!(cases.as_object().unwrap().len(), CASES.len());
    for name in CASES {
        let case = &cases[name];
        let actual = normalize(run_case(Path::new(case["path"].as_str().unwrap()), name));
        let (actual, source) = without_versions(actual, normalize(case["observation"].clone()));
        assert_eq!(actual, source, "{name}");
    }
}
