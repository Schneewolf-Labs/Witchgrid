use std::{collections::HashMap, io};

use serde::Deserialize;
use serde_json::{Value, json};
use witchgrid_rust_agent::inventory::binary_lingering::{
    BinaryLingeringInputs, stopped_row_binary_lingering,
};
use witchgrid_rust_agent::inventory::{lingering::StoppedRow, row_binary::NonStringBinary};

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
    rust_unsupported: bool,
    group_alive: bool,
    process_alive: bool,
    service_healthy: bool,
    expected: Value,
}

struct Supplied<'a> {
    case: &'a Case,
    calls: Vec<Value>,
}

impl BinaryLingeringInputs for Supplied<'_> {
    fn get_pid(&mut self) -> i32 {
        self.calls.push(json!(["get_pid"]));
        self.case.agent_pid
    }

    fn observe_row_binary(&mut self, profile_json: Option<&str>) {
        self.calls.push(json!(["row_binary", profile_json]));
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
    let cases: Vec<Case> = serde_json::from_str(include_str!(
        "../fixtures/inventory_binary_lingering_cases.json"
    ))
    .unwrap();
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
        let lingering = stopped_row_binary_lingering(&row, &mut supplied);
        let expected = if let Some(source) = &observed {
            assert_eq!(source[&case.name], case.expected, "source: {}", case.name);
            &source[&case.name]
        } else {
            &case.expected
        };
        let calls = expected["calls"].as_array().unwrap();
        if case.rust_unsupported {
            assert!(expected["lookup"]["type"].is_string());
            assert_ne!(expected["lookup"]["type"], "string");
            assert!(!expected["lookup"]["binary"].is_string());
            assert!(!expected["lookup"]["binary"].is_null());
            assert_eq!(lingering, Err(NonStringBinary), "{}", case.name);
            let lookup_index = calls
                .iter()
                .position(|call| call[0] == "row_binary")
                .unwrap();
            assert_eq!(supplied.calls, calls[..=lookup_index], "{}", case.name);
        } else {
            assert_eq!(
                lingering,
                Ok(expected["lingering"].as_bool().unwrap()),
                "{}",
                case.name
            );
            assert_eq!(supplied.calls, *calls, "{}", case.name);
        }
    }
}

#[test]
fn binary_lingering_samples() {
    check_cases(None);
}

#[test]
#[ignore = "run_binary_lingering_source.py supplies fresh pinned Hemlock observations"]
fn binary_lingering_samples_match_pinned_source() {
    check_cases(Some(serde_json::from_reader(io::stdin().lock()).unwrap()));
}
