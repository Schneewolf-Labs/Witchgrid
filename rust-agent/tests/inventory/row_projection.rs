use std::{collections::HashMap, io};

use serde::Deserialize;
use serde_json::Value;
use witchgrid_rust_agent::inventory::{
    app_claims::ServiceClaims,
    compute_apps::ComputeApp,
    gpu_accum::accumulate_gpu_usage_with_totals,
    row_projection::{MeasurementMetadata, project_measurement_row},
};

#[derive(Deserialize)]
struct Row {
    id: String,
    profile: String,
    port: i32,
    pid: i32,
    state: String,
    gpus_json: Option<String>,
    uptime_s: Option<i64>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    row: Row,
    per: std::collections::BTreeMap<String, i32>,
    total: i32,
    profile_fp: String,
    source: Value,
}

fn check_cases(observed: Option<HashMap<String, Value>>) {
    let cases: Vec<Case> = serde_json::from_str(include_str!(
        "../fixtures/inventory_row_projection_cases.json"
    ))
    .unwrap();
    assert!(!cases.is_empty());
    if let Some(source) = &observed {
        assert_eq!(source.len(), cases.len());
    }

    for case in cases {
        // Build the already-successful input pair through the previous helper.
        // The source oracle receives that same map and total directly.
        let apps: Vec<_> = case
            .per
            .iter()
            .map(|(key, &used_mb)| ComputeApp {
                pid: case.row.pid,
                gpu_index: key.parse().unwrap(),
                used_mb,
            })
            .collect();
        let claims = [ServiceClaims {
            service_index: 13,
            app_indices: (0..apps.len()).collect(),
        }];
        let usage = accumulate_gpu_usage_with_totals(&claims, &apps).unwrap();
        assert_eq!(usage[0].0.per, case.per, "{}", case.name);
        assert_eq!(usage[0].1, case.total, "{}", case.name);
        let row = MeasurementMetadata {
            id: &case.row.id,
            profile: &case.row.profile,
            port: case.row.port,
            pid: case.row.pid,
            state: &case.row.state,
            gpus_json: case.row.gpus_json.as_deref(),
            uptime_s: case.row.uptime_s,
            profile_fp: &case.profile_fp,
        };
        let actual = project_measurement_row(&row, &usage[0]);
        assert_eq!(actual, case.source, "{}", case.name);
        if let Some(source) = &observed {
            assert_eq!(actual, source[&case.name], "source: {}", case.name);
        }
    }
}

#[test]
fn row_projection_samples() {
    check_cases(None);
}

#[test]
#[ignore = "run_row_projection_source.py supplies fresh pinned Hemlock observations"]
fn row_projection_samples_match_pinned_source() {
    check_cases(Some(serde_json::from_reader(io::stdin().lock()).unwrap()));
}
