use super::*;
use witchgrid_rust_agent::inventory::vram_total::VramTotalError;

const NOW: &str = "2026-12-18 00:00:00";

pub(super) fn effect_case(name: &str) -> Case {
    let row = |id: &str, pid: i32, binary: &str, state: &str, role: Option<&str>| {
        json!({
            "row": {"id": id, "profile": id, "pid": pid, "port": 8000 + pid,
                "state": state, "gpus_json": "[]", "uptime_s": 10, "since_s": 1,
                "profile_json": json!({"binary": binary}).to_string(), "share_role": role},
            "profile_fp": format!("fp-{binary}"),
            "members": if role == Some("server") { json!([{"profile":"alpha","fp":"fp-member"}, {"profile":"beta","fp":""}]) } else { json!([]) },
            "dependencies": {"group_alive": true, "process_alive": false, "service_healthy": false}
        })
    };
    let mut apps = json!([
        {"pid":10,"gpu_index":0,"used_mb":3},
        {"pid":20,"gpu_index":1,"used_mb":7},
        {"pid":20,"gpu_index":0,"used_mb":5}
    ]);
    if matches!(
        name,
        "total-overflow-after-update" | "accumulation-overflow-before-update"
    ) {
        apps[1]["used_mb"] = json!(i32::MAX);
    }
    if name == "accumulation-overflow-before-update" {
        apps[2]["gpu_index"] = json!(1);
    }
    serde_json::from_value(json!({
        "name": name, "measured_at": NOW, "services": [
            row("ordinary", 10, "ordinary", "running", None),
            row("server", 20, "server", "running", Some("server")),
            row("later", 30, "local", "stopped", None)
        ], "apps": apps, "gpus": null, "agent_pid": 999, "table": {}, "source": null
    }))
    .unwrap()
}

fn check_effects(observed: Option<BTreeMap<String, Value>>) {
    let names = [
        "success",
        "failed-update",
        "total-overflow-after-update",
        "accumulation-overflow-before-update",
    ];
    if let Some(source) = &observed {
        assert_eq!(source.len(), names.len());
    }
    for name in names {
        let case = effect_case(name);
        let calls = RefCell::new(Vec::new());
        let mut completed = Vec::new();
        let actual = compose_with_callback(
            &case,
            &calls,
            true,
            Some(|index, per: &str, now: &str, id: &str| {
                calls
                    .borrow_mut()
                    .push(json!([index, "update", per, now, id]));
                if name == "failed-update" && id == "server" {
                    return Err("fixture write failure".to_owned());
                }
                completed.push(id.to_owned());
                Ok(())
            }),
        );
        let mut expected_calls = vec![json!([0, "update", "{\"0\":3}", NOW, "ordinary"])];
        if name != "accumulation-overflow-before-update" {
            let per = if name == "total-overflow-after-update" {
                "{\"1\":2147483647,\"0\":5}"
            } else {
                "{\"1\":7,\"0\":5}"
            };
            expected_calls.push(json!([1, "update", per, NOW, "server"]));
        }
        let pure = compose_with_order(&case, &RefCell::new(Vec::new()), true);
        let (expected, writes) = match name {
            "success" => {
                expected_calls.extend([
                    json!([2, "get_pid"]),
                    json!([2, "row_binary", case.services[2].row.profile_json]),
                    json!([2, "group_alive", 30]),
                    json!([2, "update", "{}", NOW, "later"]),
                ]);
                assert!(pure.is_ok());
                (pure, vec!["ordinary", "server", "later"])
            }
            "failed-update" => (
                Err(BinaryCompositionError::Write {
                    query_index: 1,
                    error: "fixture write failure".into(),
                }),
                vec!["ordinary"],
            ),
            "total-overflow-after-update" => (
                Err(BinaryCompositionError::Measurement(
                    GpuCompositionError::Services(GpuUsageTotalError::Total {
                        service_index: 1,
                        kind: VramTotalError::Overflow { key_index: 1 },
                    }),
                )),
                vec!["ordinary", "server"],
            ),
            "accumulation-overflow-before-update" => (
                Err(BinaryCompositionError::Measurement(
                    GpuCompositionError::Services(GpuUsageTotalError::Accumulation(
                        GpuAccumError {
                            service_index: 1,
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
            // Compare the callback and liveness prefix. Query, fingerprint and
            // binary observation effects are outside this supplied-write boundary.
            let rust_trace: Vec<_> = actual_calls
                .iter()
                .filter_map(|call| match call[1].as_str().unwrap() {
                    "update" => Some(json!([
                        "update",
                        "update services set vram_json = ?, vram_measured_at = ? where id = ?",
                        [call[2], call[3], call[4]]
                    ])),
                    "get_pid" => Some(json!(["get_pid"])),
                    "group_alive" => Some(json!(["group_alive", call[2]])),
                    _ => None,
                })
                .collect();
            let source_trace: Vec<_> = source["trace"]
                .as_array()
                .unwrap()
                .iter()
                .skip(4)
                .filter(|call| {
                    matches!(call[0].as_str(), Some("update" | "get_pid" | "group_alive"))
                })
                .cloned()
                .collect();
            assert_eq!(rust_trace, source_trace, "{name}");
        }
    }
}

#[test]
fn measurement_write_samples() {
    check_effects(None);
}

#[test]
#[ignore = "replay supplies fresh pinned Hemlock observations"]
fn measurement_write_matches_pinned_source() {
    check_effects(Some(serde_json::from_reader(io::stdin().lock()).unwrap()));
}

#[test]
fn write_failure_retains_filtered_query_index_and_precedes_total() {
    let mut case = effect_case("total-overflow-after-update");
    let mut filtered = effect_case("success").services.remove(0);
    filtered.row.share_role = Some("member".into());
    let mut skipped = effect_case("success").services.remove(0);
    skipped.row.pid = 1;
    case.services.splice(0..0, [filtered, skipped]);
    let mut attempts = Vec::new();
    let calls = RefCell::new(Vec::new());
    let actual = compose_with_callback(
        &case,
        &calls,
        true,
        Some(|index, per: &str, _: &str, id: &str| {
            attempts.push((index, per.to_owned(), id.to_owned()));
            if id == "server" {
                Err("write blocked".into())
            } else {
                Ok(())
            }
        }),
    );
    assert_eq!(
        actual,
        Err(BinaryCompositionError::Write {
            query_index: 2,
            error: "write blocked".into()
        })
    );
    assert_eq!(
        attempts,
        vec![
            (1, "{\"0\":3}".into(), "ordinary".into()),
            (2, "{\"1\":2147483647,\"0\":5}".into(), "server".into())
        ]
    );
    assert!(calls.into_inner().is_empty());
}
