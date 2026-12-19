use super::*;
use witchgrid_rust_agent::inventory::{
    gpu_residual::{GpuResidualError, GpuResidualErrorKind},
    vram_total::VramTotalError,
};

fn failure_cases() -> Vec<Case> {
    serde_json::from_str(include_str!(
        "../fixtures/inventory_failure_order_cases.json"
    ))
    .unwrap()
}

fn check_ordered_failure_cases(observed: Option<BTreeMap<String, Value>>) {
    let cases = failure_cases();
    assert_eq!(cases.len(), 6);
    if let Some(source) = &observed {
        assert_eq!(source.len(), cases.len());
    }

    for case in cases {
        let source = observed
            .as_ref()
            .map_or(&case.source, |observed| &observed[&case.name]);
        assert_eq!(source, &case.source, "source: {}", case.name);
        let measurement = &source["measurement"];
        // Only decision callbacks are observable at the Rust input boundary.
        let mut decision_calls: Vec<_> = source["calls"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|call| call[1] != "membership" && call[1] != "addition")
            .cloned()
            .collect();
        let expected = match case.name.as_str() {
            "overflow-before-later-unsupported"
            | "overflow-with-guarded-later-unsupported"
            | "overflow-before-later-supported" => {
                assert_eq!(measurement["phase"], "accumulation");
                assert_eq!(
                    measurement["error"],
                    "[line 177] Integer overflow: i32 addition"
                );
                assert_eq!(measurement["service_index"], 2);
                assert_eq!(measurement["app_index"], 1);
                assert_eq!(measurement["gpu_index"], 0);
                assert_eq!(measurement["services_completed"], 0);
                assert!(decision_calls.iter().all(|call| call[0] == 2));
                Err(BinaryCompositionError::Measurement(
                    GpuCompositionError::Services(GpuUsageTotalError::Accumulation(
                        GpuAccumError {
                            service_index: 2,
                            app_index: 1,
                            kind: GpuAccumErrorKind::Overflow { gpu_index: 0 },
                        },
                    )),
                ))
            }
            "unsupported-before-later-overflow" | "successful-arithmetic-before-unsupported" => {
                let query_index = if case.name == "unsupported-before-later-overflow" {
                    2
                } else {
                    3
                };
                assert_eq!(measurement["phase"], "decision");
                assert_eq!(measurement["error"], "Cannot convert array to string");
                assert_eq!(measurement["service_index"], query_index);
                assert_eq!(measurement["services_completed"], query_index - 2);
                let lookup = source["lookups"].as_array().unwrap().last().unwrap();
                assert_eq!(lookup["query_index"], query_index);
                assert_eq!(lookup["type"], "array");
                // Rust refuses at lookup, before the source's liveness call.
                let lookup_position = decision_calls
                    .iter()
                    .position(|call| call[0] == query_index && call[1] == "row_binary")
                    .unwrap();
                decision_calls.truncate(lookup_position + 1);
                Err(BinaryCompositionError::Binary {
                    query_index,
                    error: NonStringBinary,
                })
            }
            "successful-arithmetic-and-supported" => {
                assert!(measurement.get("phase").is_none());
                Ok(measurement.clone())
            }
            name => panic!("unexpected failure-order case: {name}"),
        };
        let calls = RefCell::new(Vec::new());
        assert_eq!(
            compose_with_order(&case, &calls, true),
            expected,
            "{}",
            case.name
        );
        assert_eq!(
            calls.into_inner(),
            decision_calls,
            "decision calls: {}",
            case.name
        );
    }
}

#[test]
fn ordered_failure_samples() {
    check_ordered_failure_cases(None);
}

#[test]
#[ignore = "run_failure_order_source.py supplies fresh pinned Hemlock observations"]
fn ordered_failure_matches_pinned_source() {
    check_ordered_failure_cases(Some(serde_json::from_reader(io::stdin().lock()).unwrap()));
}

#[test]
fn ordered_inherited_samples() {
    check_cases_with_order(None, |case, calls| compose_with_order(case, calls, true));
}

#[test]
#[ignore = "run_binary_compose_source.py supplies fresh pinned Hemlock observations"]
fn ordered_inherited_matches_pinned_source() {
    check_cases_with_order(
        Some(serde_json::from_reader(io::stdin().lock()).unwrap()),
        |case, calls| compose_with_order(case, calls, true),
    );
}

#[test]
fn service_total_overflow_precedes_later_lookup() {
    let mut case = failure_cases()
        .into_iter()
        .find(|case| case.name == "overflow-before-later-unsupported")
        .unwrap();
    // Each GPU accumulation fits individually, but the service total overflows.
    case.apps[1].gpu_index = 1;
    let calls = RefCell::new(Vec::new());
    assert_eq!(
        compose_with_order(&case, &calls, true),
        Err(BinaryCompositionError::Measurement(
            GpuCompositionError::Services(GpuUsageTotalError::Total {
                service_index: 2,
                kind: VramTotalError::Overflow { key_index: 1 },
            },)
        ))
    );
    assert_eq!(
        calls.into_inner(),
        vec![
            json!([2, "get_pid"]),
            json!([2, "row_binary", case.services[4].row.profile_json]),
            json!([2, "group_alive", 83]),
        ]
    );
}

#[test]
fn gpu_residuals_follow_successful_rows() {
    for (name, expected) in [
        (
            "successful-arithmetic-before-unsupported",
            Err(BinaryCompositionError::Binary {
                query_index: 3,
                error: NonStringBinary,
            }),
        ),
        (
            "successful-arithmetic-and-supported",
            Err(BinaryCompositionError::Measurement(
                GpuCompositionError::Residual(GpuResidualError {
                    gpu_row: 0,
                    kind: GpuResidualErrorKind::UsedFallback,
                }),
            )),
        ),
    ] {
        let mut case = failure_cases()
            .into_iter()
            .find(|case| case.name == name)
            .unwrap();
        case.gpus = Some(vec![Gpu {
            memory: GpuMemory {
                index: 0,
                total_mb: i32::MAX,
                free_mb: -1,
                used_mb: None,
            },
            name: None,
        }]);
        let calls = RefCell::new(Vec::new());
        assert_eq!(compose_with_order(&case, &calls, true), expected, "{name}");
        assert!(
            calls
                .into_inner()
                .iter()
                .any(|call| call[0] == 3 && call[1] == "row_binary")
        );
    }
}
