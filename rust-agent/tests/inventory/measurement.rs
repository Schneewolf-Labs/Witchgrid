use std::{collections::HashMap, io};

use serde::Deserialize;
use serde_json::Value;
use witchgrid_rust_agent::inventory::measurement::assemble_measurement;

#[derive(Deserialize)]
struct Case {
    name: String,
    measured_at: String,
    services: Vec<Value>,
    gpus: Vec<Value>,
    other: Vec<Value>,
    source: Value,
}

fn check_cases(observed: Option<HashMap<String, Value>>) {
    let cases: Vec<Case> =
        serde_json::from_str(include_str!("../fixtures/inventory_measurement_cases.json")).unwrap();
    assert!(!cases.is_empty());
    if let Some(source) = &observed {
        assert_eq!(source.len(), cases.len());
    }
    for case in cases {
        let actual =
            assemble_measurement(&case.measured_at, &case.services, &case.gpus, &case.other);
        assert_eq!(actual, case.source, "{}", case.name);
        if let Some(source) = &observed {
            assert_eq!(actual, source[&case.name], "source: {}", case.name);
        }
    }
}

#[test]
fn measurement_samples() {
    check_cases(None);
}

#[test]
#[ignore = "run_measurement_source.py supplies fresh pinned Hemlock observations"]
fn measurement_samples_match_pinned_source() {
    check_cases(Some(serde_json::from_reader(io::stdin().lock()).unwrap()));
}
