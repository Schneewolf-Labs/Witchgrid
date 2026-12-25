use std::{
    collections::{HashMap, HashSet},
    io,
};

use serde::Deserialize;
use witchgrid_rust_agent::inventory::service_pids::{ProcessTableEntry, service_pid_set};

#[derive(Deserialize)]
struct Case {
    name: String,
    pid: i32,
    table: HashMap<String, ProcessTableEntry>,
    source: HashSet<String>,
}

fn check_cases(observed: Option<HashMap<String, HashSet<String>>>) {
    let cases: Vec<Case> = serde_json::from_str(include_str!(
        "../fixtures/inventory_service_pids_cases.json"
    ))
    .unwrap();
    assert!(!cases.is_empty());
    if let Some(source) = &observed {
        assert_eq!(source.len(), cases.len());
    }
    for case in cases {
        if let Some(source) = &observed {
            assert_eq!(source[&case.name], case.source, "source: {}", case.name);
        }
        assert_eq!(
            service_pid_set(case.pid, &case.table),
            case.source,
            "{}",
            case.name
        );
    }
}

#[test]
fn service_pid_samples() {
    check_cases(None);
}

#[test]
#[ignore = "run_service_pids_source.py supplies fresh pinned Hemlock observations"]
fn service_pid_samples_match_pinned_source() {
    check_cases(Some(serde_json::from_reader(io::stdin().lock()).unwrap()));
}
