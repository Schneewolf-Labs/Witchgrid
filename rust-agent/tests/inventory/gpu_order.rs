use std::{collections::HashMap, io};

use serde::Deserialize;
use serde_json::{Value, json, to_value};
use witchgrid_rust_agent::inventory::{
    app_claims::ServiceClaims,
    compute_apps::ComputeApp,
    gpu_accum::{
        GpuAccumError, GpuAccumErrorKind, GpuUsageTotalError, accumulate_gpu_usage,
        accumulate_gpu_usage_with_totals,
    },
    vram_total::VramTotalError,
};

#[derive(Deserialize)]
struct Case {
    name: String,
    apps: Vec<App>,
    claims: Vec<Claims>,
    source: Value,
    overflow_index: Option<usize>,
}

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

fn check_cases(observed: Option<HashMap<String, Value>>) {
    let cases: Vec<Case> =
        serde_json::from_str(include_str!("../fixtures/inventory_gpu_order_cases.json")).unwrap();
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

        let actual = accumulate_gpu_usage_with_totals(&claims, &apps);
        match case.source["phase"].as_str() {
            Some("accumulation") => {
                assert_eq!(
                    case.source["error"],
                    "[line 32] Integer overflow: i32 addition"
                );
                assert_eq!(
                    actual.unwrap_err(),
                    GpuUsageTotalError::Accumulation(GpuAccumError {
                        service_index: case.source["service_index"].as_u64().unwrap() as usize,
                        app_index: case.source["app_index"].as_u64().unwrap() as usize,
                        kind: GpuAccumErrorKind::Overflow {
                            gpu_index: case.source["gpu_index"].as_i64().unwrap() as i32,
                        },
                    }),
                    "{}",
                    case.name
                );
            }
            Some("total") => {
                assert_eq!(
                    case.source["error"],
                    "[line 7] Integer overflow: i32 addition"
                );
                let service_index = case.source["service_index"].as_u64().unwrap() as usize;
                let claim = claims
                    .iter()
                    .find(|claim| claim.service_index == service_index)
                    .unwrap();
                let usage = accumulate_gpu_usage(std::slice::from_ref(claim), &apps).unwrap();
                assert_eq!(
                    to_value(&usage[0].per).unwrap(),
                    case.source["per"],
                    "{}",
                    case.name
                );
                assert_eq!(
                    to_value(usage[0].key_order()).unwrap(),
                    case.source["keys"],
                    "{}",
                    case.name
                );
                assert_eq!(
                    actual.unwrap_err(),
                    GpuUsageTotalError::Total {
                        service_index,
                        kind: VramTotalError::Overflow {
                            key_index: case.overflow_index.unwrap(),
                        },
                    },
                    "{}",
                    case.name
                );
            }
            None => {
                let services: Vec<_> = actual
                    .unwrap()
                    .into_iter()
                    .map(|(usage, total)| {
                        json!({
                            "service_index": usage.service_index,
                            "per": usage.per,
                            "keys": usage.key_order(),
                            "total": total,
                            "type": "i32",
                        })
                    })
                    .collect();
                assert_eq!(json!(services), case.source["services"], "{}", case.name);
            }
            phase => panic!("Unexpected source phase: {phase:?}"),
        }
    }
}

#[test]
fn gpu_order_samples() {
    check_cases(None);
}

#[test]
#[ignore = "run_gpu_order_source.py supplies fresh pinned Hemlock observations"]
fn gpu_order_samples_match_pinned_source() {
    check_cases(Some(serde_json::from_reader(io::stdin().lock()).unwrap()));
}

#[test]
fn gpu_order_retains_invalid_claim_errors() {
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
            accumulate_gpu_usage_with_totals(&claims, &apps),
            Err(GpuUsageTotalError::Accumulation(GpuAccumError {
                service_index: 5,
                app_index,
                kind,
            }))
        );
    }
}
