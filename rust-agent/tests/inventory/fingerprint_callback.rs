use super::*;
use witchgrid_rust_agent::inventory::vram_total::VramTotalError;

use super::write_callback::effect_case;

fn check_effects(observed: Option<BTreeMap<String, Value>>) {
    let names = [
        "success",
        "first-fingerprint-failure",
        "later-fingerprint-failure",
        "failed-update",
        "total-overflow-after-update",
        "accumulation-overflow-before-update",
    ];
    if let Some(source) = &observed {
        assert_eq!(source.len(), names.len());
    }
    for name in names {
        let mut case = effect_case(name);
        let mut filtered = effect_case("success").services.remove(0);
        filtered.row.share_role = Some("member".into());
        let mut skipped = effect_case("success").services.remove(0);
        skipped.row.pid = 1;
        case.services.splice(0..0, [filtered, skipped]);

        let pure = compose_with_order(&case, &RefCell::new(Vec::new()), true);
        // The new path must use the returned fingerprint for projection.
        for service in &mut case.services {
            service.profile_fp = "unused supplied row fingerprint".into();
        }
        let calls = RefCell::new(Vec::new());
        let mut completed = Vec::new();
        let actual = compose_with_callbacks(
            &case,
            &calls,
            true,
            Some(|index, per: &str, now: &str, id: &str| {
                calls
                    .borrow_mut()
                    .push(json!([index, "update", per, now, id]));
                if name == "failed-update" && id == "server" {
                    return Err("fixture write failure".into());
                }
                completed.push(id.to_owned());
                Ok(())
            }),
            Some(
                |index, row: &MeasurementMetadata<'_>, profile_json: Option<&str>| {
                    calls
                        .borrow_mut()
                        .push(json!([index, "fingerprint", row.id, profile_json]));
                    let profile: Value = serde_json::from_str(profile_json.unwrap()).unwrap();
                    if (name == "first-fingerprint-failure" && row.id == "ordinary")
                        || (name == "later-fingerprint-failure" && row.id == "server")
                    {
                        return Err("fixture fingerprint failure".into());
                    }
                    Ok(format!("fp-{}", profile["binary"].as_str().unwrap()))
                },
            ),
        );

        let write =
            |index, per: &str, id: &str| json!([index, "update", per, case.measured_at, id]);
        let fingerprint = |index: usize, candidate: usize| {
            let row = &case.services[candidate].row;
            json!([index, "fingerprint", row.id, row.profile_json])
        };
        let mut expected_calls = vec![write(1, "{\"0\":3}", "ordinary"), fingerprint(1, 2)];
        if !matches!(
            name,
            "first-fingerprint-failure" | "accumulation-overflow-before-update"
        ) {
            let per = if name == "total-overflow-after-update" {
                "{\"1\":2147483647,\"0\":5}"
            } else {
                "{\"1\":7,\"0\":5}"
            };
            expected_calls.push(write(2, per, "server"));
        }
        if matches!(name, "success" | "later-fingerprint-failure") {
            expected_calls.push(fingerprint(2, 3));
        }

        let (expected, writes) = match name {
            "success" => {
                expected_calls.extend([
                    json!([3, "get_pid"]),
                    json!([3, "row_binary", case.services[4].row.profile_json]),
                    json!([3, "group_alive", 30]),
                    write(3, "{}", "later"),
                    fingerprint(3, 4),
                ]);
                assert!(pure.is_ok());
                (pure, vec!["ordinary", "server", "later"])
            }
            "first-fingerprint-failure" | "later-fingerprint-failure" => {
                let first = name == "first-fingerprint-failure";
                (
                    Err(BinaryCompositionError::Fingerprint {
                        query_index: if first { 1 } else { 2 },
                        error: "fixture fingerprint failure".into(),
                    }),
                    if first {
                        vec!["ordinary"]
                    } else {
                        vec!["ordinary", "server"]
                    },
                )
            }
            "failed-update" => (
                Err(BinaryCompositionError::Write {
                    query_index: 2,
                    error: "fixture write failure".into(),
                }),
                vec!["ordinary"],
            ),
            "total-overflow-after-update" => (
                Err(BinaryCompositionError::Measurement(
                    GpuCompositionError::Services(GpuUsageTotalError::Total {
                        service_index: 2,
                        kind: VramTotalError::Overflow { key_index: 1 },
                    }),
                )),
                vec!["ordinary", "server"],
            ),
            "accumulation-overflow-before-update" => (
                Err(BinaryCompositionError::Measurement(
                    GpuCompositionError::Services(GpuUsageTotalError::Accumulation(
                        GpuAccumError {
                            service_index: 2,
                            app_index: 2,
                            kind: GpuAccumErrorKind::Overflow { gpu_index: 1 },
                        },
                    )),
                )),
                vec!["ordinary"],
            ),
            _ => unreachable!(),
        };
        assert_eq!(actual, expected, "{name}");
        assert_eq!(completed, writes, "{name}");
        let actual_calls = calls.into_inner();
        assert_eq!(actual_calls, expected_calls, "{name}");
        if let Some(source) = &observed {
            let source = &source[name];
            assert_eq!(json!(completed), source["writes"], "{name}");
            assert_eq!(
                actual.as_ref().map_or(Value::Null, Clone::clone),
                source["measurement"],
                "{name}"
            );
            let rust_trace: Vec<_> = actual_calls
                .iter()
                .filter_map(|call| match call[1].as_str().unwrap() {
                    "update" => Some(json!([
                        "update",
                        "update services set vram_json = ?, vram_measured_at = ? where id = ?",
                        [call[2], call[3], call[4]]
                    ])),
                    "fingerprint" => {
                        let profile: Value =
                            serde_json::from_str(call[3].as_str().unwrap()).unwrap();
                        Some(json!(["fingerprint", profile["binary"]]))
                    }
                    "get_pid" => Some(json!(["get_pid"])),
                    "group_alive" => Some(json!(["group_alive", call[2]])),
                    _ => None,
                })
                .collect();
            // The independently asserted source member query and member
            // fingerprint remain separate supplied effects in Rust.
            let source_trace: Vec<_> = source["trace"]
                .as_array()
                .unwrap()
                .iter()
                .skip(4)
                .filter(|call| call[0] != "query" && *call != &json!(["fingerprint", "member"]))
                .cloned()
                .collect();
            assert_eq!(rust_trace, source_trace, "{name}");
        }
    }
}

#[test]
fn measurement_fingerprint_samples() {
    check_effects(None);
}

#[test]
#[ignore = "replay supplies fresh pinned Hemlock observations"]
fn measurement_fingerprint_matches_pinned_source() {
    check_effects(Some(serde_json::from_reader(io::stdin().lock()).unwrap()));
}
