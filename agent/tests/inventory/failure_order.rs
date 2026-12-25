use super::*;

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum RustOutcome {
    Refusal {
        query_index: usize,
    },
    Overflow {
        service_index: usize,
        app_index: usize,
        gpu_index: i32,
    },
    Measurement,
}

#[derive(Deserialize)]
struct FailureOrderCase {
    #[serde(flatten)]
    case: Case,
    rust_calls: Vec<Value>,
    rust_outcome: RustOutcome,
}

fn check_failure_order(observed: Option<BTreeMap<String, Value>>) {
    let cases: Vec<FailureOrderCase> = serde_json::from_str(include_str!(
        "../fixtures/inventory_failure_order_cases.json"
    ))
    .unwrap();
    assert_eq!(cases.len(), 6);
    if let Some(source) = &observed {
        assert_eq!(source.len(), cases.len());
    }

    for sample in cases {
        let case = &sample.case;
        let source = observed
            .as_ref()
            .map_or(&case.source, |observed| &observed[&case.name]);
        assert_eq!(source, &case.source, "source: {}", case.name);

        // Assert current Rust outcomes independently of source failure order.
        // In particular, a later refusal can mask an earlier source overflow.
        let expected = match sample.rust_outcome {
            RustOutcome::Refusal { query_index } => Err(BinaryCompositionError::Binary {
                query_index,
                error: NonStringBinary,
            }),
            RustOutcome::Overflow {
                service_index,
                app_index,
                gpu_index,
            } => Err(BinaryCompositionError::Measurement(
                GpuCompositionError::Services(GpuUsageTotalError::Accumulation(GpuAccumError {
                    service_index,
                    app_index,
                    kind: GpuAccumErrorKind::Overflow { gpu_index },
                })),
            )),
            RustOutcome::Measurement => Ok(source["measurement"].clone()),
        };
        let calls = RefCell::new(Vec::new());
        assert_eq!(compose(case, &calls), expected, "Rust: {}", case.name);
        assert_eq!(
            calls.into_inner(),
            sample.rust_calls,
            "Rust decision calls: {}",
            case.name
        );
    }
}

#[test]
fn failure_order_samples() {
    check_failure_order(None);
}

#[test]
#[ignore = "run_failure_order_source.py supplies fresh pinned Hemlock observations"]
fn failure_order_matches_pinned_source() {
    check_failure_order(Some(serde_json::from_reader(io::stdin().lock()).unwrap()));
}
