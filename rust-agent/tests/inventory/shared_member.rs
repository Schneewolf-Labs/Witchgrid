use std::{fs, io, path::Path};

use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use witchgrid_rust_agent::inventory::shared_member::{
    MemberDiscoveryEffects, MemberDiscoveryError, MemberProfile, discover_shared_member,
};

const SQL: &str = include_str!("../fixtures/inventory_shared_member.sql");
const CASES: &str = include_str!("../fixtures/inventory_shared_member_cases.json");

struct Supplied<'a> {
    sample: &'a Value,
    trace: Vec<Value>,
}

fn parsed_value(profile: Option<&MemberProfile<Value>>) -> Value {
    profile.map_or(Value::Null, |profile| profile.parsed.clone())
}

impl MemberDiscoveryEffects for Supplied<'_> {
    type Profile = Value;
    type Error = &'static str;

    fn parse_or_null(&mut self, raw: Option<&str>) -> Option<MemberProfile<Value>> {
        self.trace.push(json!(["parse", raw]));
        let parsed = &self.sample["parsed"];
        (!parsed.is_null()).then(|| MemberProfile {
            share_group: parsed["share_group"].as_str().map(str::to_owned),
            parsed: parsed.clone(),
        })
    }

    fn profile_adapters(
        &mut self,
        profile: Option<&MemberProfile<Value>>,
    ) -> Result<impl Iterator<Item = Result<String, Self::Error>>, Self::Error> {
        self.trace.push(json!(["adapters", parsed_value(profile)]));
        if self.sample["adapter_error"] == true {
            return Err("adapter refusal");
        }
        Ok(self.sample["adapters"].as_array().unwrap().iter().map(|a| {
            assert_ne!(a["path"], "/after", "path after refusal was evaluated");
            a["path"].as_str().map(str::to_owned).ok_or("path refusal")
        }))
    }

    fn process_alive(&mut self, pid: i32) -> Result<bool, Self::Error> {
        self.trace.push(json!(["alive", pid]));
        if self.sample["alive_error"] == true {
            return Err("liveness refusal");
        }
        Ok(self.sample["alive"].as_bool().unwrap())
    }

    fn profile_alias(
        &mut self,
        profile: Option<&MemberProfile<Value>>,
    ) -> Result<Option<String>, Self::Error> {
        self.trace.push(json!(["alias", parsed_value(profile)]));
        if self.sample["alias_error"] == true {
            return Err("alias refusal");
        }
        Ok(self.sample["alias"].as_str().map(str::to_owned))
    }
}

fn run_case(path: &Path, sample: &Value) -> Value {
    let bytes = fs::read(path).unwrap();
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let mut effects = Supplied {
        sample,
        trace: Vec::new(),
    };
    let row = &sample["row"];
    if row["share_role"].is_null() {
        assert!(matches!(
            discover_shared_member(&db, Some("server"), None, None, &mut effects),
            Err(MemberDiscoveryError::ServerRole)
        ));
        assert!(effects.trace.is_empty());
    }
    let result = discover_shared_member(
        &db,
        row["share_role"].as_str(),
        row["share_key"].as_str(),
        row["profile_json"].as_str(),
        &mut effects,
    );
    db.close().unwrap();
    assert_eq!(fs::read(path).unwrap(), bytes);
    let (view, error) = match result {
        Ok(view) => (json!(view), None),
        Err(MemberDiscoveryError::Alias(error)) => {
            assert_eq!(error, "alias refusal");
            (Value::Null, Some(error))
        }
        Err(MemberDiscoveryError::Liveness(error)) => {
            assert_eq!(error, "liveness refusal");
            (Value::Null, Some(error))
        }
        Err(MemberDiscoveryError::Sql(error)) => {
            assert!(
                error.to_string().contains("no such table: services"),
                "{error}"
            );
            (Value::Null, Some("sql refusal"))
        }
        Err(error) => panic!("unexpected: {error:?}"),
    };
    let observation = json!({"view":view, "error":error, "trace": effects.trace});
    assert_eq!(observation, sample["expected"], "{}", sample["name"]);
    observation
}

#[test]
fn shared_member_samples() {
    let cases: Vec<Value> = serde_json::from_str(CASES).unwrap();
    let root = std::env::temp_dir().join(format!("witchgrid-shared-member-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    for sample in cases {
        let path = root.join(format!("{}.db", sample["name"].as_str().unwrap()));
        let db = Connection::open(&path).unwrap();
        if sample["missing_table"] == true {
            db.execute_batch("create table unused (id integer)")
                .unwrap();
        } else {
            db.execute_batch(SQL).unwrap();
        }
        db.close().unwrap();
        run_case(&path, &sample);
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "replay supplies separate private SQLite files and pinned source observations"]
fn shared_member_matches_pinned_source() {
    let cases: Vec<Value> = serde_json::from_str(CASES).unwrap();
    let supplied: Value = serde_json::from_reader(io::stdin().lock()).unwrap();
    assert_eq!(supplied.as_object().unwrap().len(), cases.len());
    for sample in cases {
        let name = sample["name"].as_str().unwrap();
        let case = &supplied[name];
        let actual = run_case(Path::new(case["path"].as_str().unwrap()), &sample);
        assert_eq!(case["observation"], actual, "{name}");
    }
}
