use std::{
    collections::{BTreeMap, HashMap},
    io,
};

use serde::Deserialize;
use serde_json::{Value, json};
use witchgrid_rust_agent::inventory::gpu_residual::{
    GpuMemory, GpuResidualError, GpuResidualErrorKind, gpu_residual,
};

#[derive(Deserialize)]
struct Case {
    name: String,
    gpus: Option<Vec<GpuMemory>>,
    services: Vec<Option<BTreeMap<String, i32>>>,
    source: Value,
    overflow: Option<Overflow>,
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
    let cases: Vec<Case> = serde_json::from_str(include_str!(
        "../fixtures/inventory_gpu_residual_cases.json"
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
        let services: Vec<_> = case.services.iter().map(Option::as_ref).collect();
        let result = gpu_residual(case.gpus.as_deref(), &services);
        if let Some(overflow) = case.overflow {
            let (kind, message) = match overflow.kind {
                OverflowKind::ServiceSum { service_row } => (
                    GpuResidualErrorKind::ServiceSum { service_row },
                    "[line 27] Integer overflow: i32 addition",
                ),
                OverflowKind::UsedFallback => (
                    GpuResidualErrorKind::UsedFallback,
                    "[line 28] Integer overflow: i32 subtraction",
                ),
                OverflowKind::Residual => (
                    GpuResidualErrorKind::Residual,
                    "[line 29] Integer overflow: i32 subtraction",
                ),
            };
            assert_eq!(case.source["error"], message, "{}", case.name);
            assert_eq!(case.source["completed"], overflow.gpu_row, "{}", case.name);
            assert_eq!(
                result,
                Err(GpuResidualError {
                    gpu_row: overflow.gpu_row,
                    kind,
                }),
                "{}",
                case.name
            );
        } else {
            let result = result.unwrap();
            let rows = case.source["gpus"].as_array().unwrap();
            let types = case.source["types"].as_array().unwrap();
            assert_eq!(result.len(), rows.len(), "{}", case.name);
            assert_eq!(result.len(), types.len(), "{}", case.name);
            for ((actual, expected), types) in result.iter().zip(rows).zip(types) {
                assert_eq!(*types, json!(["i32", "i32", "i32"]), "{}", case.name);
                assert_eq!(expected["index"], actual.index, "{}", case.name);
                assert_eq!(expected["used_mb"], actual.used_mb, "{}", case.name);
                assert_eq!(expected["services_mb"], actual.services_mb, "{}", case.name);
                assert_eq!(expected["other_mb"], actual.other_mb, "{}", case.name);
            }
        }
    }
}

#[test]
fn gpu_residual_samples() {
    check_cases(None);
}

#[test]
#[ignore = "run_gpu_residual_source.py supplies fresh pinned Hemlock observations"]
fn gpu_residual_samples_match_pinned_source() {
    check_cases(Some(serde_json::from_reader(io::stdin().lock()).unwrap()));
}
