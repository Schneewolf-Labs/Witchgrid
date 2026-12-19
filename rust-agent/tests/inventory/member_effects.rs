use super::write_callback::effect_case;
use super::*;
use witchgrid_rust_agent::inventory::{
    binary_compose::{
        MemberEffectsCandidate, MemberQueryRow, compose_ordered_inventory_with_members,
    },
    vram_total::VramTotalError,
};

const NAMES: [&str; 9] = [
    "success",
    "empty-null-key",
    "query-refusal",
    "first-member-refusal",
    "later-member-refusal",
    "failed-update",
    "total-overflow-after-update",
    "row-fingerprint-refusal",
    "accumulation-overflow-before-update",
];

const MEMBERS: [(&str, Option<&str>, &str); 6] = [
    ("alpha", Some(r#"{"binary":"first"}"#), "fp-first"),
    ("beta", None, ""),
    ("delta", Some("null"), ""),
    ("gamma", Some("malformed"), ""),
    ("omega", Some(r#"{"binary":"last"}"#), "fp-last"),
    ("omega", Some(r#"{"binary":"tail"}"#), "fp-tail"),
];

fn supplied_case(name: &str) -> Case {
    let mut case = effect_case(name);
    let guard = |pid, role: &str, state: &str| {
        let mut service = effect_case("success").services.remove(0);
        service.row.pid = pid;
        service.row.share_role = Some(role.into());
        service.row.state = state.into();
        service.row.share_key = Some("must-not-query".into());
        service
    };
    let mut expired = guard(50, "server", "stopped");
    expired.row.since_s = Some(3601);
    case.services.splice(
        0..0,
        [
            guard(10, "member", "running"),
            guard(10, "server", "failed"),
            guard(1, "server", "running"),
            guard(999, "server", "running"),
            expired,
        ],
    );
    case.services[6].row.share_key = (name != "empty-null-key").then(|| "shared/key".into());
    case.services[6].members = if name == "empty-null-key" {
        Vec::new()
    } else {
        MEMBERS
            .iter()
            .map(|(profile, _, fp)| Member {
                profile: (*profile).into(),
                fp: (*fp).into(),
            })
            .collect()
    };
    case.services[7].row.share_role = Some("Server".into());
    case.services[7].row.share_key = Some("must-not-query".into());
    case
}

fn check_effects(observed: Option<BTreeMap<String, Value>>) {
    if let Some(source) = &observed {
        assert_eq!(source.len(), NAMES.len());
    }
    for name in NAMES {
        let mut case = supplied_case(name);
        let pure = compose_with_order(&case, &RefCell::new(Vec::new()), true);
        for service in &mut case.services {
            service.profile_fp = "poisoned row fingerprint".into();
            service.members = vec![Member {
                profile: "poisoned member".into(),
                fp: "poisoned member fingerprint".into(),
            }];
        }
        let calls = RefCell::new(Vec::new());
        let supplied_members: Vec<_> = case
            .services
            .iter()
            .map(|service| {
                service
                    .members
                    .iter()
                    .map(|member| MeasurementMember {
                        profile: &member.profile,
                        fp: &member.fp,
                    })
                    .collect()
            })
            .collect();
        let mut candidates: Vec<_> = prepare_candidates(&case, &supplied_members, &calls)
            .into_iter()
            .zip(&case.services)
            .map(|(candidate, service)| MemberEffectsCandidate {
                candidate,
                share_key: service.row.share_key.as_deref(),
            })
            .collect();
        let apps: Vec<_> = case
            .apps
            .iter()
            .map(|app| ComputeApp {
                pid: app.pid,
                gpu_index: app.gpu_index,
                used_mb: app.used_mb,
            })
            .collect();
        let mut completed = Vec::new();
        let actual = compose_ordered_inventory_with_members(
            &case.measured_at,
            &mut candidates,
            &apps,
            None,
            case.agent_pid,
            &case.table,
            (
                |index, per: &str, now: &str, id: &str| {
                    calls
                        .borrow_mut()
                        .push(json!([index, "update", per, now, id]));
                    if name == "failed-update" && id == "server" {
                        return Err("fixture write failure".into());
                    }
                    completed.push(id.to_owned());
                    Ok(())
                },
                |index, row: &MeasurementMetadata<'_>, text: Option<&str>| {
                    calls
                        .borrow_mut()
                        .push(json!([index, "fingerprint", row.id, text]));
                    if name == "row-fingerprint-refusal" && row.id == "server" {
                        return Err("fixture fingerprint failure".into());
                    }
                    let profile: Value = serde_json::from_str(text.unwrap()).unwrap();
                    Ok(format!("fp-{}", profile["binary"].as_str().unwrap()))
                },
                |index, key: Option<&str>| {
                    calls.borrow_mut().push(json!([index, "query", key]));
                    if name == "query-refusal" {
                        return Err("fixture member query failure".into());
                    }
                    if name == "empty-null-key" {
                        return Ok(Vec::new());
                    }
                    Ok(MEMBERS
                        .iter()
                        .map(|(profile, text, _)| MemberQueryRow {
                            profile: (*profile).into(),
                            profile_json: text.map(str::to_owned),
                        })
                        .collect())
                },
                |index, member_index, member: &MemberQueryRow| {
                    calls.borrow_mut().push(json!([
                        index,
                        "member_fingerprint",
                        member_index,
                        member.profile,
                        member.profile_json
                    ]));
                    // This fake represents row_profile_fp, including the common
                    // null/rejected parse cases. Only valid objects reach the
                    // supplied sentinel fingerprint dependency.
                    let Some(profile) = member
                        .profile_json
                        .as_deref()
                        .and_then(|text| serde_json::from_str::<Value>(text).ok())
                        .filter(|value| !value.is_null())
                    else {
                        return Ok(String::new());
                    };
                    let binary = profile["binary"].as_str().unwrap();
                    if (name == "first-member-refusal" && binary == "first")
                        || (name == "later-member-refusal" && binary == "last")
                    {
                        return Err("fixture fingerprint failure".into());
                    }
                    Ok(format!("fp-{binary}"))
                },
            ),
        );

        let write =
            |index, per: &str, id: &str| json!([index, "update", per, case.measured_at, id]);
        let fingerprint = |index, candidate: usize| {
            let row = &case.services[candidate].row;
            json!([index, "fingerprint", row.id, row.profile_json])
        };
        let mut expected_calls = vec![write(3, r#"{"0":3}"#, "ordinary"), fingerprint(3, 5)];
        let mut writes = vec!["ordinary"];
        if name != "accumulation-overflow-before-update" {
            let per = if name == "total-overflow-after-update" {
                r#"{"1":2147483647,"0":5}"#
            } else {
                r#"{"1":7,"0":5}"#
            };
            expected_calls.push(write(4, per, "server"));
            if name != "failed-update" {
                writes.push("server");
            }
        }
        if matches!(
            name,
            "success"
                | "empty-null-key"
                | "query-refusal"
                | "first-member-refusal"
                | "later-member-refusal"
                | "row-fingerprint-refusal"
        ) {
            expected_calls.push(fingerprint(4, 6));
        }
        if matches!(
            name,
            "success"
                | "empty-null-key"
                | "query-refusal"
                | "first-member-refusal"
                | "later-member-refusal"
        ) {
            expected_calls.push(json!([4, "query", case.services[6].row.share_key]));
        }
        if matches!(
            name,
            "success" | "first-member-refusal" | "later-member-refusal"
        ) {
            let count = match name {
                "first-member-refusal" => 1,
                "later-member-refusal" => 5,
                _ => MEMBERS.len(),
            };
            for (index, (profile, text, _)) in MEMBERS.iter().take(count).enumerate() {
                expected_calls.push(json!([4, "member_fingerprint", index, profile, text]));
            }
        }
        let expected = match name {
            "success" | "empty-null-key" => {
                expected_calls.extend([
                    json!([5, "get_pid"]),
                    json!([5, "row_binary", case.services[7].row.profile_json]),
                    json!([5, "group_alive", 30]),
                    write(5, "{}", "later"),
                    fingerprint(5, 7),
                ]);
                writes.push("later");
                assert!(pure.is_ok());
                pure
            }
            "query-refusal" => Err(BinaryCompositionError::MemberQuery {
                query_index: 4,
                error: "fixture member query failure".into(),
            }),
            "first-member-refusal" | "later-member-refusal" => {
                Err(BinaryCompositionError::MemberFingerprint {
                    query_index: 4,
                    member_index: if name == "first-member-refusal" { 0 } else { 4 },
                    error: "fixture fingerprint failure".into(),
                })
            }
            "failed-update" => Err(BinaryCompositionError::Write {
                query_index: 4,
                error: "fixture write failure".into(),
            }),
            "row-fingerprint-refusal" => Err(BinaryCompositionError::Fingerprint {
                query_index: 4,
                error: "fixture fingerprint failure".into(),
            }),
            "total-overflow-after-update" => Err(BinaryCompositionError::Measurement(
                GpuCompositionError::Services(GpuUsageTotalError::Total {
                    service_index: 4,
                    kind: VramTotalError::Overflow { key_index: 1 },
                }),
            )),
            "accumulation-overflow-before-update" => Err(BinaryCompositionError::Measurement(
                GpuCompositionError::Services(GpuUsageTotalError::Accumulation(GpuAccumError {
                    service_index: 4,
                    app_index: 2,
                    kind: GpuAccumErrorKind::Overflow { gpu_index: 1 },
                })),
            )),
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
            let rust_trace: Vec<_> = actual_calls.iter().filter_map(|call| match call[1].as_str().unwrap() {
                "update" => Some(json!([
                    "update",
                    "update services set vram_json = ?, vram_measured_at = ? where id = ?",
                    [call[2], call[3], call[4]]
                ])),
                "query" => Some(json!([
                    "query",
                    "select profile, profile_json from services where share_key = ? and share_role = 'member' and state = 'running' order by profile asc",
                    [call[2]]
                ])),
                "fingerprint" | "member_fingerprint" => {
                    let text = if call[1] == "fingerprint" { &call[3] } else { &call[4] };
                    let parsed: Value = serde_json::from_str(text.as_str()?).ok()?;
                    (!parsed.is_null()).then(|| json!(["fingerprint", parsed["binary"]]))
                }
                "get_pid" => Some(json!(["get_pid"])),
                "group_alive" => Some(json!(["group_alive", call[2]])),
                "row_binary" => None, // source observes its downstream dependency
                _ => unreachable!(),
            }).collect();
            assert_eq!(
                rust_trace,
                source["trace"].as_array().unwrap()[4..],
                "{name}"
            );
        }
    }
}

#[test]
fn measurement_member_effect_samples() {
    check_effects(None);
}

#[test]
#[ignore = "replay supplies fresh pinned Hemlock observations"]
fn measurement_member_effects_match_pinned_source() {
    check_effects(Some(serde_json::from_reader(io::stdin().lock()).unwrap()));
}
