use std::{collections::HashMap, io};

use serde::Deserialize;
use serde_json::{Value, json};
use witchgrid_rust_agent::inventory::lingering::{
    LingeringInputs, StoppedRow, stopped_row_lingering,
};

#[derive(Deserialize)]
struct Row {
    share_role: Option<String>,
    since_s: Option<i32>,
    pid: i32,
    profile_json: Option<String>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    row: Row,
    agent_pid: i32,
    binary: String,
    group_alive: bool,
    process_alive: bool,
    service_healthy: bool,
    expected: Value,
}

struct Supplied<'a> {
    case: &'a Case,
    calls: Vec<Value>,
}

impl LingeringInputs for Supplied<'_> {
    fn get_pid(&mut self) -> i32 {
        self.calls.push(json!(["get_pid"]));
        self.case.agent_pid
    }

    fn row_binary(&mut self, profile_json: Option<&str>) -> String {
        self.calls.push(json!(["row_binary", profile_json]));
        self.case.binary.clone()
    }

    fn group_alive(&mut self, pid: i32) -> bool {
        self.calls.push(json!(["group_alive", pid]));
        self.case.group_alive
    }

    fn process_alive(&mut self, pid: i32) -> bool {
        self.calls.push(json!(["process_alive", pid]));
        self.case.process_alive
    }

    fn service_healthy(&mut self, pid: i32, binary: &str) -> bool {
        self.calls.push(json!(["service_healthy", pid, binary]));
        self.case.service_healthy
    }
}

fn check_cases(observed: Option<HashMap<String, Value>>) {
    let cases: Vec<Case> =
        serde_json::from_str(include_str!("../fixtures/inventory_lingering_cases.json")).unwrap();
    assert!(!cases.is_empty());
    if let Some(source) = &observed {
        assert_eq!(source.len(), cases.len());
    }
    for case in cases {
        let row = StoppedRow {
            share_role: case.row.share_role.as_deref(),
            since_s: case.row.since_s,
            pid: case.row.pid,
            profile_json: case.row.profile_json.as_deref(),
        };
        let mut supplied = Supplied {
            case: &case,
            calls: Vec::new(),
        };
        let lingering = stopped_row_lingering(&row, &mut supplied);
        let actual = json!({"lingering": lingering, "calls": supplied.calls});
        assert_eq!(actual, case.expected, "{}", case.name);
        if let Some(source) = &observed {
            assert_eq!(actual, source[&case.name], "source: {}", case.name);
        }
    }
}

#[test]
fn lingering_samples() {
    check_cases(None);
}

#[test]
#[ignore = "run_lingering_source.py supplies fresh pinned Hemlock observations"]
fn lingering_samples_match_pinned_source() {
    check_cases(Some(serde_json::from_reader(io::stdin().lock()).unwrap()));
}
