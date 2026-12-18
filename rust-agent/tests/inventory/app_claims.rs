use std::{
    collections::{HashMap, HashSet},
    io,
};

use serde::Deserialize;
use serde_json::{Value, to_value};
use witchgrid_rust_agent::inventory::{
    app_claims::{ServiceMembership, ServiceState, attribute_compute_apps},
    compute_apps::ComputeApp,
};

#[derive(Deserialize)]
struct Row {
    pid: i32,
    #[serde(flatten)]
    state: ServiceState,
}

#[derive(Deserialize)]
struct App {
    pid: i32,
    gpu_index: i32,
    used_mb: i32,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    agent_pid: i32,
    rows: Vec<Row>,
    memberships: HashMap<String, HashSet<String>>,
    apps: Vec<App>,
    source: Value,
}

fn check_cases(observed: Option<HashMap<String, Value>>) {
    let cases: Vec<Case> =
        serde_json::from_str(include_str!("../fixtures/inventory_app_claims_cases.json")).unwrap();
    assert!(!cases.is_empty());
    if let Some(source) = &observed {
        assert_eq!(source.len(), cases.len());
    }
    for case in cases {
        if let Some(source) = &observed {
            assert_eq!(source[&case.name], case.source, "source: {}", case.name);
        }
        let services: Vec<_> = case
            .rows
            .into_iter()
            .map(|row| ServiceMembership {
                pid: row.pid,
                state: row.state,
                members: &case.memberships[&row.pid.to_string()],
            })
            .collect();
        let apps: Vec<_> = case
            .apps
            .into_iter()
            .map(|app| ComputeApp {
                pid: app.pid,
                gpu_index: app.gpu_index,
                used_mb: app.used_mb,
            })
            .collect();
        assert_eq!(
            to_value(attribute_compute_apps(&services, &apps, case.agent_pid)).unwrap(),
            case.source,
            "{}",
            case.name
        );
    }
}

#[test]
fn app_claims_samples() {
    check_cases(None);
}

#[test]
#[ignore = "run_app_claims_source.py supplies fresh pinned Hemlock observations"]
fn app_claims_samples_match_pinned_source() {
    check_cases(Some(serde_json::from_reader(io::stdin().lock()).unwrap()));
}
