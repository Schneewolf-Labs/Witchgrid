use std::{collections::HashMap, io};

use serde::Deserialize;
use serde_json::{Value, json};
use witchgrid_rust_agent::inventory::{
    app_claims::ServiceClaims,
    compute_apps::ComputeApp,
    gpu_accum::{
        GpuAccumError, GpuAccumErrorKind, GpuUsageTotalError, accumulate_gpu_usage_with_totals,
    },
    gpu_compose::{GpuCompositionError, compose_gpu_usage},
    gpu_residual::{GpuMemory, GpuResidualError, GpuResidualErrorKind},
    vram_total::VramTotalError,
};

#[derive(Deserialize)]
struct Case {
    name: String,
    apps: Vec<App>,
    claims: Vec<Claims>,
    gpus: Option<Vec<GpuMemory>>,
    source: Value,
    overflow_index: Option<usize>,
    overflow: Option<Overflow>,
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

#[derive(Deserialize)]
struct Overflow {
    gpu_row: usize,
    #[serde(flatten)]
    kind: OverflowKind,
}

#[derive(Deserialize)]
#[serde(tag = "kind")]
enum OverflowKind {
    ServiceSum { service_row: usize },
    UsedFallback,
    Residual,
}

fn check_cases(observed: Option<HashMap<String, Value>>) {
    let cases: Vec<Case> =
        serde_json::from_str(include_str!("../fixtures/inventory_gpu_compose_cases.json")).unwrap();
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
        let services = accumulate_gpu_usage_with_totals(&claims, &apps);
        let result = compose_gpu_usage(services, case.gpus.as_deref());

        let expected_error = match case.source["phase"].as_str() {
            Some("accumulation") => {
                assert_eq!(
                    case.source["error"], "[line 41] Integer overflow: i32 addition",
                    "{}",
                    case.name
                );
                Some(GpuCompositionError::Services(
                    GpuUsageTotalError::Accumulation(GpuAccumError {
                        service_index: case.source["service_index"].as_u64().unwrap() as usize,
                        app_index: case.source["app_index"].as_u64().unwrap() as usize,
                        kind: GpuAccumErrorKind::Overflow {
                            gpu_index: case.source["gpu_index"].as_i64().unwrap() as i32,
                        },
                    }),
                ))
            }
            Some("total") => {
                assert_eq!(
                    case.source["error"], "[line 7] Integer overflow: i32 addition",
                    "{}",
                    case.name
                );
                Some(GpuCompositionError::Services(GpuUsageTotalError::Total {
                    service_index: case.source["service_index"].as_u64().unwrap() as usize,
                    kind: VramTotalError::Overflow {
                        key_index: case.overflow_index.unwrap(),
                    },
                }))
            }
            Some("residual") => {
                let overflow = case.overflow.unwrap();
                let (kind, message) = match overflow.kind {
                    OverflowKind::ServiceSum { service_row } => (
                        GpuResidualErrorKind::ServiceSum { service_row },
                        "[line 51] Integer overflow: i32 addition",
                    ),
                    OverflowKind::UsedFallback => (
                        GpuResidualErrorKind::UsedFallback,
                        "[line 52] Integer overflow: i32 subtraction",
                    ),
                    OverflowKind::Residual => (
                        GpuResidualErrorKind::Residual,
                        "[line 53] Integer overflow: i32 subtraction",
                    ),
                };
                assert_eq!(case.source["error"], message, "{}", case.name);
                assert_eq!(case.source["completed"], overflow.gpu_row, "{}", case.name);
                assert_eq!(
                    case.source["services_completed"],
                    claims.len(),
                    "{}",
                    case.name
                );
                Some(GpuCompositionError::Residual(GpuResidualError {
                    gpu_row: overflow.gpu_row,
                    kind,
                }))
            }
            None => None,
            phase => panic!("Unexpected source phase: {phase:?}"),
        };
        if let Some(error) = expected_error {
            assert_eq!(result, Err(error), "{}", case.name);
            continue;
        }

        let result = result.unwrap();
        let services: Vec<_> = result
            .services
            .into_iter()
            .map(|(usage, total)| {
                json!({
                    "service_index": usage.service_index,
                    "vram_mb": usage.per,
                    "keys": usage.key_order(),
                    "vram_total_mb": total,
                    "type": "i32",
                })
            })
            .collect();
        assert_eq!(json!(services), case.source["services"], "{}", case.name);
        let rows = case.source["gpus"].as_array().unwrap();
        let types = case.source["types"].as_array().unwrap();
        assert_eq!(result.gpus.len(), rows.len(), "{}", case.name);
        assert_eq!(result.gpus.len(), types.len(), "{}", case.name);
        for ((actual, expected), types) in result.gpus.iter().zip(rows).zip(types) {
            assert_eq!(*types, json!(["i32", "i32", "i32"]), "{}", case.name);
            assert_eq!(expected["index"], actual.index, "{}", case.name);
            assert_eq!(expected["used_mb"], actual.used_mb, "{}", case.name);
            assert_eq!(expected["services_mb"], actual.services_mb, "{}", case.name);
            assert_eq!(expected["other_mb"], actual.other_mb, "{}", case.name);
        }
    }
}

#[test]
fn gpu_compose_samples() {
    check_cases(None);
}

#[test]
#[ignore = "run_gpu_compose_source.py supplies fresh pinned Hemlock observations"]
fn gpu_compose_samples_match_pinned_source() {
    check_cases(Some(serde_json::from_reader(io::stdin().lock()).unwrap()));
}
