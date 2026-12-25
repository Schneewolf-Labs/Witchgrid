use std::{collections::HashMap, io};

use serde::Deserialize;
use serde_json::{Value, to_value};
use witchgrid_rust_agent::inventory::{
    app_claims::ServiceClaims,
    compute_apps::ComputeApp,
    gpu_accum::{GpuAccumError, GpuAccumErrorKind, accumulate_gpu_usage},
};

#[derive(Deserialize)]
struct App {
    pid: i32,
    gpu_index: i32,
    used_mb: i32,
}

#[derive(Deserialize)]
struct Claims {
    service_index: usize,
    app_indices: Vec<usize>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    apps: Vec<App>,
    claims: Vec<Claims>,
    source: Value,
}

fn check_cases(observed: Option<HashMap<String, Value>>) {
    let cases: Vec<Case> =
        serde_json::from_str(include_str!("../fixtures/inventory_gpu_accum_cases.json")).unwrap();
    assert!(!cases.is_empty());
    if let Some(source) = &observed {
        assert_eq!(source.len(), cases.len());
    }
    for case in cases {
        if let Some(source) = &observed {
            assert_eq!(source[&case.name], case.source, "source: {}", case.name);
        }
        let apps: Vec<_> = case
            .apps
            .into_iter()
            .map(|app| ComputeApp {
                pid: app.pid,
                gpu_index: app.gpu_index,
                used_mb: app.used_mb,
            })
            .collect();
        let claims: Vec<_> = case
            .claims
            .into_iter()
            .map(|claim| ServiceClaims {
                service_index: claim.service_index,
                app_indices: claim.app_indices,
            })
            .collect();
        let actual = accumulate_gpu_usage(&claims, &apps);
        if let Some(error) = case.source.get("error") {
            assert_eq!(error, "[line 22] Integer overflow: i32 addition");
            assert_eq!(
                actual.unwrap_err(),
                GpuAccumError {
                    service_index: case.source["service_index"].as_u64().unwrap() as usize,
                    app_index: case.source["app_index"].as_u64().unwrap() as usize,
                    kind: GpuAccumErrorKind::Overflow {
                        gpu_index: case.source["gpu_index"].as_i64().unwrap() as i32,
                    },
                },
                "{}",
                case.name
            );
        } else {
            let mut expected = case.source["services"].clone();
            for service in expected.as_array_mut().unwrap() {
                let types = service.as_object_mut().unwrap().remove("types").unwrap();
                let per = service["per"].as_object().unwrap();
                let types = types.as_object().unwrap();
                assert_eq!(types.len(), per.len());
                for key in per.keys() {
                    assert_eq!(types[key], "i32");
                }
            }
            assert_eq!(
                to_value(actual.unwrap()).unwrap(),
                expected,
                "{}",
                case.name
            );
        }
    }
}

#[test]
fn gpu_accum_samples() {
    check_cases(None);
}

#[test]
#[ignore = "run_gpu_accum_source.py supplies fresh pinned Hemlock observations"]
fn gpu_accum_samples_match_pinned_source() {
    check_cases(Some(serde_json::from_reader(io::stdin().lock()).unwrap()));
}

#[test]
fn gpu_accum_rejects_invalid_claim_references() {
    let apps = [ComputeApp {
        pid: 42,
        gpu_index: -1,
        used_mb: 0,
    }];
    for (app_index, kind) in [
        (1, GpuAccumErrorKind::MissingApp),
        (0, GpuAccumErrorKind::NegativeGpuIndex),
    ] {
        let claims = [ServiceClaims {
            service_index: 5,
            app_indices: vec![app_index],
        }];
        assert_eq!(
            accumulate_gpu_usage(&claims, &apps),
            Err(GpuAccumError {
                service_index: 5,
                app_index,
                kind
            })
        );
    }
}
