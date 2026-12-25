use super::*;
use witchgrid_rust_agent::inventory::listing_storage::{
    ListingCompositionError, ListingDiscoveryError, ListingError, ListingFingerprintError,
    list_services_with_fingerprint,
};

const FINGERPRINT_CASES: &str =
    include_str!("../fixtures/inventory_listing_fingerprint_cases.json");
const IDS: [&str; 9] = [
    "local-ok",
    "server",
    "linger",
    "failed",
    "null",
    "member-b",
    "member-a",
    "member-bad",
    "member-other",
];

#[derive(Debug, PartialEq, Eq)]
struct Refusal {
    code: u32,
    raw: Option<String>,
}

fn refusal_row(name: &str) -> Option<&str> {
    match name {
        "first-refusal" => Some("local-ok"),
        "server-refusal" => Some("server"),
        "member-refusal" => Some("member-a"),
        "null-refusal" => Some("null"),
        _ => None,
    }
}

fn run_fingerprint(path: &Path, name: &str) -> Value {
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
    let mut seen = Vec::new();
    let mut refusal = None;
    let result =
        list_services_with_fingerprint(&db, &mut effects, Supplied::parse, |effects, row| {
            let raw = row.profile_json.as_deref();
            seen.push(row.id.clone());
            effects.trace.push(json!(["fp", raw]));
            if refusal_row(name) == Some(row.id.as_str()) {
                refusal = Some(Refusal {
                    code: 723,
                    raw: row.profile_json.clone(),
                });
                return Err(Refusal {
                    code: 723,
                    raw: row.profile_json.clone(),
                });
            }
            Ok(raw
                .map(|raw| format!("callback:{raw}"))
                .unwrap_or_else(|| "callback:null".into()))
        });
    let after = clock(&db);
    let (listing, error) = if let Some(id) = refusal_row(name) {
        assert!(
            matches!(result, Err(ListingFingerprintError::Fingerprint { id: actual, ref error }) if actual == id && Some(error) == refusal.as_ref())
        );
        assert_eq!(
            seen,
            IDS[..=IDS.iter().position(|candidate| *candidate == id).unwrap()]
        );
        assert_eq!(effects.trace.last().unwrap()[0], "fp");
        (Value::Null, Some("fingerprint refusal"))
    } else if name == "gpu-precedence" || name == "binary-precedence" {
        match result {
            Err(ListingFingerprintError::Lingering(ListingLingeringError::Discovery(
                ListingDiscoveryError::Composition(ListingCompositionError::Listing(
                    ListingError::Gpus { id },
                )),
            ))) if name == "gpu-precedence" => assert_eq!(id, "server"),
            Err(ListingFingerprintError::Lingering(ListingLingeringError::Discovery(
                ListingDiscoveryError::Composition(ListingCompositionError::Listing(
                    ListingError::Binary {
                        id,
                        error: NonStringBinary,
                    },
                )),
            ))) if name == "binary-precedence" => assert_eq!(id, "server"),
            other => panic!("unexpected precedence result: {other:?}"),
        }
        assert_eq!(seen, ["local-ok"]);
        assert_eq!(
            effects.trace,
            [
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
            ]
        );
        (Value::Null, Some(name))
    } else {
        let rows = result.unwrap();
        assert_eq!(seen, if name == "empty" { &IDS[..0] } else { &IDS[..] });
        assert_eq!(rows.len(), seen.len());
        for row in &rows {
            assert!(row["profile_fp"].as_str().unwrap().starts_with("callback:"));
        }
        (json!(rows), None)
    };
    db.close().unwrap();
    assert_eq!(bytes, fs::read(path).unwrap());
    json!({"version": version, "before": before, "after": after, "trace": effects.trace, "listing": listing, "error": error})
}

fn fingerprint_cases() -> Value {
    serde_json::from_str(FINGERPRINT_CASES).unwrap()
}

#[test]
fn listing_fingerprint_samples() {
    let root = std::env::temp_dir().join(format!(
        "witchgrid-listing-fingerprint-{}",
        std::process::id()
    ));
    fs::create_dir(&root).unwrap();
    for (name, sql) in fingerprint_cases().as_object().unwrap() {
        let path = root.join(format!("{name}.db"));
        let db = Connection::open(&path).unwrap();
        db.execute_batch(SCHEMA).unwrap();
        db.execute_batch(SQL).unwrap();
        db.execute_batch(LINGERING_SQL).unwrap();
        db.execute_batch(sql.as_str().unwrap()).unwrap();
        db.close().unwrap();
        normalize(run_fingerprint(&path, name));
        if name == "success" {
            for (control, sql) in [
                (
                    "gpu-precedence",
                    "update services set gpus_json = 'invalid', profile_json = '{\"binary\":false}' where id = 'server'",
                ),
                (
                    "binary-precedence",
                    "update services set gpus_json = '[7]' where id = 'server'",
                ),
            ] {
                let db = Connection::open(&path).unwrap();
                db.execute_batch(sql).unwrap();
                db.close().unwrap();
                normalize(run_fingerprint(&path, control));
            }
        }
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "replay supplies separate private SQLite files and pinned source observations"]
fn listing_fingerprint_matches_pinned_source() {
    let observations: Value = serde_json::from_reader(io::stdin().lock()).unwrap();
    assert_eq!(
        observations.as_object().unwrap().len(),
        fingerprint_cases().as_object().unwrap().len()
    );
    for name in fingerprint_cases().as_object().unwrap().keys() {
        let case = &observations[name];
        let (actual, source) = without_versions(
            normalize(run_fingerprint(
                Path::new(case["path"].as_str().unwrap()),
                name,
            )),
            normalize(case["observation"].clone()),
        );
        assert_eq!(actual, source, "{name}");
    }
}
