//! Unit tests for the pure planner, mirroring the branches of
//! `cp/layout.hml`.

use super::*;
use crate::hjson::parse_str;

fn mb(pairs: &[(&str, i64)]) -> OMap<i64> {
    let mut out = OMap::new();
    for (k, v) in pairs {
        out.set(k, *v);
    }
    out
}

fn member(profile: &str, port: i64, fp: &str) -> Member {
    Member {
        profile: profile.into(),
        port: json!(port),
        id: json!(format!("svc-{profile}")),
        fp: fp.into(),
        model_path: Value::Null,
        share: None,
        startup_s: None,
    }
}

fn service(uid: &str, node: &str, gpus: &[i64], used: &[(&str, i64)], m: Member) -> CurrentUnit {
    CurrentUnit {
        uid: uid.into(),
        kind: "service".into(),
        node_id: node.into(),
        gpus: ints(gpus),
        mb: mb(used),
        group: Value::Null,
        config: None,
        ports: Vec::new(),
        members: vec![m],
    }
}

fn want(node: &str, gpus: &[i64], need: &[(&str, i64)], m: Member) -> DesiredUnit {
    let need = mb(need);
    DesiredUnit {
        uid: m.profile.clone(),
        kind: "service".into(),
        node_id: node.into(),
        gpus: gpus.to_vec(),
        mb_raw: need.to_value(),
        mb: need,
        source: json!("test"),
        group: Value::Null,
        members: vec![m],
    }
}

/// One node "n" with two 24 GB cards.
fn input() -> PlanInput {
    PlanInput {
        capacity: mb(&[("n:0", 24000), ("n:1", 24000)]),
        fixed: mb(&[("n:0", 500), ("n:1", 500)]),
        ..PlanInput::default()
    }
}

fn ops(plan: &Value) -> Vec<String> {
    plan["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            format!(
                "{} {}",
                s["op"].as_str().unwrap(),
                s["profile"].as_str().unwrap()
            )
        })
        .collect()
}

#[test]
fn helpers_follow_release_arithmetic() {
    assert_eq!(spread_mb(10001, &[1, 0]), mb(&[("0", 5001), ("1", 5000)]));
    assert_eq!(spread_mb(5, &[]), OMap::new());
    assert_eq!(spread_mb(-7, &[0, 1]), mb(&[("0", -4), ("1", -3)]));
    assert_eq!(mb_total(&json!({"0": 10, "1": 2.9, "2": "3"})), 15);
    assert_eq!(sorted_ints(&json!([3, "1", 2.5])), [1, 2, 3]);
    assert!(same_gpus(&json!([1, 0]), &json!([0, 1])));
    assert!(!same_gpus(&json!([0]), &json!([0, 1])));
    assert_eq!(gpu_key("n", "0"), "n:0");
    assert_eq!(ival(&Value::Null), 0);
}

#[test]
fn merge_patch_is_rfc7386_on_ordered_values() {
    let target = parse_str(r#"{"b":1,"intent":{"x":1,"y":2},"pin":{"a":1},"l":[1]}"#).unwrap();
    let patch =
        parse_str(r#"{"intent":{"y":null,"z":3},"pin":null,"l":[2],"new":{"k":null}}"#).unwrap();
    assert_eq!(
        merge_patch(&target, &patch).stringify(),
        r#"{"b":1,"intent":{"x":1,"z":3},"l":[2],"new":{}}"#
    );
    // A non-object patch replaces; a non-object target is ignored.
    assert_eq!(merge_patch(&target, &HValue::Int(5)), HValue::Int(5));
    assert_eq!(
        merge_patch(&HValue::Int(5), &parse_str(r#"{"a":1}"#).unwrap()).stringify(),
        r#"{"a":1}"#
    );
}

#[test]
fn request_validation_messages_and_order() {
    let check = |v: Value| validate_layout_request(&v);
    assert_eq!(check(json!([])).unwrap(), "body must be a JSON object");
    assert!(
        check(json!({}))
            .unwrap()
            .starts_with("desired must be an array")
    );
    assert_eq!(
        check(json!({"desired": [5]})).unwrap(),
        "desired[0] must be an object"
    );
    assert_eq!(
        check(json!({"desired": [{"profile": ""}]})).unwrap(),
        "desired[0].profile (string) is required"
    );
    let e = |extra: Value| {
        let mut base = json!({"profile": "a", "node_id": "n", "gpus": [0]});
        for (k, v) in extra.as_object().unwrap() {
            base[k] = v.clone();
        }
        base
    };
    assert_eq!(
        check(json!({"desired": [e(json!({})), e(json!({}))]})).unwrap(),
        "profile 'a' is listed twice (one instance per profile)"
    );
    assert_eq!(
        check(json!({"desired": [e(json!({"node_id": 5}))]})).unwrap(),
        "desired[0].node_id (string) is required"
    );
    assert_eq!(
        check(json!({"desired": [e(json!({"gpus": [256]}))]})).unwrap(),
        "desired[0].gpus must hold GPU indices"
    );
    assert_eq!(
        check(json!({"desired": [e(json!({"gpus": 0}))]})).unwrap(),
        "desired[0].gpus must be an array of GPU indices ([] = CPU)"
    );
    assert_eq!(
        check(json!({"desired": [e(json!({"port": 80}))]})).unwrap(),
        "desired[0].port must be an integer 1024-65535"
    );
    let b = json!({"profile": "b", "node_id": "n", "gpus": [], "port": 9000});
    assert_eq!(
        check(json!({"desired": [e(json!({"port": 9000})), b]})).unwrap(),
        "port 9000 on n is used by both 'a' and 'b'"
    );
    assert!(
        check(json!({"desired": [e(json!({"vram_mb": -1}))]}))
            .unwrap()
            .starts_with("desired[0].vram_mb must be MB")
    );
    assert_eq!(
        check(json!({"desired": [e(json!({"vram_mb": {"0": 1}}))]})),
        None
    );
    assert_eq!(
        check(json!({"desired": [], "profile_patches": []})).unwrap(),
        "profile_patches must be an object { profile: patch }"
    );
    assert_eq!(
        check(json!({"desired": [], "margin_mb": 1.5})).unwrap(),
        "margin_mb must be a non-negative integer"
    );
    assert_eq!(check(json!({"desired": [], "margin_mb": 0})), None);
}

#[test]
fn unchanged_fleet_is_a_noop() {
    let mut inp = input();
    inp.current = vec![service(
        "s1",
        "n",
        &[0],
        &[("0", 8000)],
        member("chat", 18080, "fp1"),
    )];
    inp.desired = vec![want(
        "n",
        &[0],
        &[("0", 9000)],
        member("chat", 18080, "fp1"),
    )];
    let plan = plan_layout(&inp);
    assert_eq!(plan["ok"], json!(true));
    assert_eq!(plan["noop"], json!(true));
    assert_eq!(plan["unchanged"], json!(["chat"]));
    assert_eq!(plan["initial_mb"], json!({"n:0": 8500, "n:1": 500}));
    assert_eq!(plan["final_mb"], plan["initial_mb"]);
    assert_eq!(plan["usable_mb"], json!({"n:0": 23488, "n:1": 23488}));
    assert_eq!(plan["margin_mb"], json!(512));
}

#[test]
fn old_agents_without_fingerprints_count_as_unchanged_with_a_warning() {
    let mut inp = input();
    inp.current = vec![service(
        "s1",
        "n",
        &[0],
        &[("0", 8000)],
        member("chat", 18080, ""),
    )];
    inp.desired = vec![want(
        "n",
        &[0],
        &[("0", 8000)],
        member("chat", 18080, "new"),
    )];
    let plan = plan_layout(&inp);
    assert_eq!(plan["noop"], json!(true));
    assert!(
        plan["warnings"][0]
            .as_str()
            .unwrap()
            .contains("older agent")
    );
}

#[test]
fn version_change_restarts_in_place() {
    let mut inp = input();
    inp.current = vec![service(
        "s1",
        "n",
        &[0],
        &[("0", 8000)],
        member("chat", 18080, "v1"),
    )];
    let mut m = member("chat", 18080, "v2");
    m.startup_s = Some(12.5);
    inp.desired = vec![want("n", &[0], &[("0", 6000)], m)];
    let plan = plan_layout(&inp);
    assert_eq!(ops(&plan), ["restart chat"]);
    let step = &plan["steps"][0];
    assert_eq!(step["reason"], json!("profile change"));
    assert_eq!(step["from"]["service_id"], json!("svc-chat"));
    assert_eq!(step["est_s"], json!(15.5));
    assert_eq!(step["projected_mb"]["n:0"], json!(6500));
    assert_eq!(
        plan["downtime"],
        json!([{"profile": "chat", "expected_s": 15.5, "kind": "restart", "steps": [1]}])
    );
}

#[test]
fn move_starts_the_new_copy_first_when_it_fits() {
    let mut inp = input();
    inp.current = vec![service(
        "s1",
        "n",
        &[0],
        &[("0", 8000)],
        member("chat", 18080, "v1"),
    )];
    inp.desired = vec![want("n", &[1], &[("1", 8000)], member("chat", 18080, "v1"))];
    let plan = plan_layout(&inp);
    // Same node and port: no make-before-break (the port is held).
    assert_eq!(ops(&plan), ["stop chat", "start chat"]);
    assert_eq!(plan["steps"][0]["then_start"], json!(true));
    assert_eq!(
        plan["steps"][1]["reason"],
        json!("placement n[0]:18080 → n[1]:18080")
    );
    assert_eq!(plan["downtime"][0]["kind"], json!("move"));
    assert_eq!(plan["downtime"][0]["expected_s"], json!(33.0));
    // Another port: the new copy starts before the old one stops.
    inp.desired = vec![want("n", &[1], &[("1", 8000)], member("chat", 18081, "v1"))];
    let plan = plan_layout(&inp);
    assert_eq!(ops(&plan), ["start chat", "stop chat"]);
    assert_eq!(plan["steps"][0]["make_before_break"], json!(true));
    // As in the release, the start step's projection already has the old
    // copy gone (the simulated change includes its stop); the peak keeps
    // the initial usage.
    assert_eq!(
        plan["steps"][0]["projected_mb"],
        json!({"n:0": 500, "n:1": 8500})
    );
    assert_eq!(
        plan["steps"][1]["reason"],
        json!("moved (new copy already serving)")
    );
    assert_eq!(plan["peak_mb"], json!({"n:0": 8500, "n:1": 8500}));
    assert_eq!(plan["downtime"], json!([]));
}

#[test]
fn infeasible_end_state_names_each_overflowing_gpu() {
    let mut inp = input();
    inp.current = vec![service(
        "s1",
        "n",
        &[0],
        &[("0", 20000)],
        member("big", 18080, "a"),
    )];
    inp.desired = vec![
        want("n", &[0], &[("0", 20000)], member("big", 18080, "a")),
        want("n", &[0], &[("0", 4000)], member("new", 18081, "b")),
    ];
    let plan = plan_layout(&inp);
    assert_eq!(plan["ok"], json!(false));
    assert_eq!(
        plan["error"],
        json!("infeasible: the layout overflows n GPU 0 by 1012 MB (24500 of 23488 usable)")
    );
    let o = &plan["overflows"][0];
    assert_eq!(o["other_mb"], json!(500));
    assert_eq!(
        o["holders"],
        json!([{"profiles": ["big"], "mb": 20000, "source": "measured"},
               {"profiles": ["new"], "mb": 4000, "source": "test"}])
    );
    assert_eq!(plan["final_mb"]["n:0"], json!(24500));
}

#[test]
fn margin_decides_what_fits() {
    let mut inp = input();
    inp.desired = vec![want("n", &[0], &[("0", 23400)], member("a", 18080, "x"))];
    assert_eq!(plan_layout(&inp)["ok"], json!(false));
    inp.margin_mb = Some(0);
    let plan = plan_layout(&inp);
    assert_eq!(ops(&plan), ["start a"]);
    assert_eq!(plan["steps"][0]["reason"], json!("not running"));
    assert_eq!(plan["steps"][0]["est_s"], json!(30.0));
    assert_eq!(
        plan["downtime"],
        json!([]),
        "a fresh start has no downtime entry"
    );
}

#[test]
fn spread_estimates_across_gpus_and_blockers_move_first() {
    let mut inp = input();
    // "a" holds 20 GB on GPU 0; the layout moves it to GPU 1 and puts a
    // two-GPU service "b" (12 GB per card) where both fit only after.
    inp.current = vec![service(
        "s1",
        "n",
        &[0],
        &[("0", 20000)],
        member("a", 18080, "x"),
    )];
    let split = spread_mb(24001, &[0, 1]);
    assert_eq!(split, mb(&[("0", 12001), ("1", 12000)]));
    inp.desired = vec![
        want(
            "n",
            &[0, 1],
            &[("0", 2001), ("1", 2000)],
            member("b", 18090, "y"),
        ),
        want("n", &[1], &[("1", 20000)], member("a", 18081, "x")),
    ];
    let plan = plan_layout(&inp);
    assert_eq!(plan["ok"], json!(true), "{plan}");
    // Moving "a" first (make-before-break) unblocks nothing that "b"
    // needs, so request order breaks the tie.
    assert_eq!(ops(&plan), ["start b", "start a", "stop a"]);
    for s in plan["steps"].as_array().unwrap() {
        for (_, v) in s["projected_mb"].as_object().unwrap() {
            assert!(v.as_i64().unwrap() <= 23488);
        }
    }
}

#[test]
fn nothing_fits_parks_the_cheapest_blocker() {
    let mut inp = input();
    inp.margin_mb = Some(0);
    // Swap two 20 GB services between the cards: no order fits without
    // parking one of them first.
    inp.current = vec![
        service("s1", "n", &[0], &[("0", 20000)], member("a", 18080, "x")),
        service("s2", "n", &[1], &[("1", 20000)], member("b", 18081, "y")),
    ];
    let mut slow = member("b", 18081, "y");
    slow.startup_s = Some(90.0);
    inp.desired = vec![
        want("n", &[1], &[("1", 20000)], member("a", 18080, "x")),
        want("n", &[0], &[("0", 20000)], slow),
    ];
    let plan = plan_layout(&inp);
    assert_eq!(plan["ok"], json!(true), "{plan}");
    assert_eq!(ops(&plan), ["stop b", "stop a", "start a", "start b"]);
    assert_eq!(plan["steps"][0]["parked"], json!(true));
    assert_eq!(
        plan["steps"][3]["reason"],
        json!("was parked to make room; placement n[1]:18081 → n[0]:18081")
    );
    let kinds: Vec<&str> = plan["downtime"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["parked move", "move"]);
}

#[test]
fn keep_unlisted_false_stops_the_rest_and_extras() {
    let mut inp = input();
    inp.current = vec![
        service("s1", "n", &[0], &[("0", 4000)], member("a", 18080, "x")),
        service("s2", "n", &[1], &[("1", 4000)], member("old", 18081, "y")),
        service("s3", "n", &[1], &[("1", 1000)], member("a", 18082, "x")),
    ];
    inp.desired = vec![want("n", &[0], &[("0", 4000)], member("a", 18080, "x"))];
    // Kept by default: the extra instance of a listed profile still goes.
    let plan = plan_layout(&inp);
    assert_eq!(ops(&plan), ["stop a"]);
    assert_eq!(plan["steps"][0]["reason"], json!("extra instance"));
    assert_eq!(plan["steps"][0]["service_id"], json!("svc-a"));
    assert_eq!(plan["steps"][0]["port"], json!(18082));
    inp.keep_unlisted = Some(false);
    let plan = plan_layout(&inp);
    assert_eq!(ops(&plan), ["stop old", "stop a"]);
    assert_eq!(plan["steps"][0]["reason"], json!("not in the layout"));
    assert_eq!(plan["final_mb"], json!({"n:0": 4500, "n:1": 500}));
    assert_eq!(plan["downtime"][0]["expected_s"], json!(-1.0));
}

#[test]
fn patches_come_first_and_ports_held_elsewhere_block() {
    let mut inp = input();
    inp.patches = vec![PatchStep {
        profile: "a".into(),
        patch: json!({"pin": {"node_id": "n"}}),
        restart: false,
    }];
    inp.current = vec![CurrentUnit {
        kind: "stopping".into(),
        ports: vec![json!(18080)],
        members: Vec::new(),
        ..service("dying", "n", &[0], &[("0", 100)], member("z", 1, ""))
    }];
    inp.desired = vec![want("n", &[1], &[("1", 1000)], member("a", 18080, "x"))];
    let plan = plan_layout(&inp);
    assert_eq!(plan["ok"], json!(false));
    assert_eq!(
        plan["error"],
        json!(
            "no order fits within capacity − margin for: a (port 18080 on n is held by \
               (stopping)) (end state fits; try a smaller margin_mb or stop something first)"
        )
    );
    assert_eq!(ops(&plan), ["patch_profile a"]);
    assert_eq!(plan["steps"][0]["est_s"], json!(0.0));
    assert!(plan["steps"][0].get("n").is_none());
}

#[test]
fn members_join_a_matching_shared_server() {
    let mut inp = input();
    let share = |a: &str, slots| Share {
        adapters: vec![json!(a)],
        slots,
        ctx_per_slot: 4096,
    };
    let mut a = member("sa", 18400, "fa");
    a.share = Some(share("/l/a", 1));
    inp.current = vec![CurrentUnit {
        uid: "srv".into(),
        kind: "shared".into(),
        node_id: "n".into(),
        gpus: json!([0]),
        mb: mb(&[("0", 6000)]),
        group: json!("grp"),
        config: Some(share("/l/a", 2)),
        ports: Vec::new(),
        members: vec![a.clone()],
    }];
    let mut b = member("sb", 18401, "fb");
    b.share = Some(share("/l/b", 1));
    let unit = DesiredUnit {
        uid: "shared:grp|n|[0]|m".into(),
        kind: "shared".into(),
        group: json!("grp"),
        members: vec![a, b],
        ..want("n", &[0], &[("0", 7000)], member("x", 1, ""))
    };
    inp.desired = vec![unit];
    let plan = plan_layout(&inp);
    assert_eq!(plan["unchanged"], json!(["sa"]));
    assert_eq!(ops(&plan), ["start sb"]);
    let step = &plan["steps"][0];
    assert_eq!(step["joins"], json!(true));
    assert_eq!(step["restarts_shared"], json!(true));
    assert_eq!(step["reload_members"], json!(["sa"]));
    assert_eq!(step["shared_group"], json!("grp"));
    assert_eq!(step["projected_mb"]["n:0"], json!(7500));
    assert_eq!(plan["downtime"][0]["kind"], json!("shared server reload"));
}

// ── C66 (issue #46): which running instance counts as current ──────────

/// Two nodes, one 24 GB card each, plus node "n" from `input()`.
fn two_nodes() -> PlanInput {
    PlanInput {
        capacity: mb(&[
            ("a:0", 24000),
            ("b:0", 24000),
            ("n:0", 24000),
            ("n:1", 24000),
        ]),
        fixed: mb(&[("a:0", 500), ("b:0", 500), ("n:0", 500), ("n:1", 500)]),
        ..PlanInput::default()
    }
}

fn running(id: &str, node: &str, gpus: &[i64], port: i64) -> CurrentUnit {
    let mut m = member("chat", port, "v1");
    m.id = json!(id);
    let used: Vec<(String, i64)> = gpus.iter().map(|g| (g.to_string(), 8000)).collect();
    let used: Vec<(&str, i64)> = used.iter().map(|(g, v)| (g.as_str(), *v)).collect();
    service(id, node, gpus, &used, m)
}

/// Drive the planner the way `apply_run` does: replan before every step,
/// execute only the first step, until the plan is a no-op. `current` stays
/// in node_id order, as the snapshot lists it. Returns the executed steps
/// as "op node:port service-id" and the services left running.
fn apply_until_noop(mut inp: PlanInput) -> (Vec<String>, Vec<CurrentUnit>) {
    let mut done = Vec::new();
    let mut started = 0;
    for _ in 0..10 {
        let plan = plan_layout(&inp);
        assert_eq!(plan["ok"], json!(true), "{plan}");
        let Some(step) = plan["steps"].as_array().and_then(|s| s.first()).cloned() else {
            assert_eq!(plan["noop"], json!(true), "{plan}");
            return (done, inp.current);
        };
        let op = step["op"].as_str().unwrap();
        let node = step["node_id"].as_str().unwrap();
        let port = step["port"].as_i64().unwrap();
        match op {
            "start" => {
                started += 1;
                let id = format!("new-{started}");
                let gpus: Vec<i64> = step["gpus"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|g| g.as_i64().unwrap())
                    .collect();
                done.push(format!("start {node}:{port} {id}"));
                inp.current.push(running(&id, node, &gpus, port));
                inp.current.sort_by(|x, y| x.node_id.cmp(&y.node_id));
            }
            "stop" => {
                let id = step["service_id"].as_str().unwrap();
                done.push(format!("stop {node}:{port} {id}"));
                inp.current.retain(|cu| cu.members[0].id != json!(id));
            }
            other => panic!("unexpected step {other}: {step}"),
        }
    }
    panic!("did not converge: {done:?}");
}

fn assert_only(left: &[CurrentUnit], node: &str, gpus: &[i64], port: i64) {
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0].node_id, node);
    assert_eq!(left[0].gpus, ints(gpus));
    assert_eq!(left[0].members[0].port, json!(port));
}

#[test]
fn the_instance_already_in_place_is_current_not_the_first_listed() {
    // Mid-move: the old copy on "a" sorts first, the new one on "b" is
    // where the layout wants chat. Only the old copy is an extra.
    let mut inp = two_nodes();
    inp.current = vec![
        running("old", "a", &[0], 18080),
        running("new", "b", &[0], 18081),
    ];
    inp.desired = vec![want("b", &[0], &[("0", 8000)], member("chat", 18081, "v1"))];
    let plan = plan_layout(&inp);
    assert_eq!(ops(&plan), ["stop chat"]);
    assert_eq!(plan["steps"][0]["reason"], json!("extra instance"));
    assert_eq!(plan["steps"][0]["service_id"], json!("old"));
    assert_eq!(plan["steps"][0]["node_id"], json!("a"));
    assert_eq!(plan["unchanged"], json!(["chat"]));
    assert_eq!(plan["final_mb"]["a:0"], json!(500));
    assert_eq!(plan["final_mb"]["b:0"], json!(8500));
    // No instance in place: the first listed one is still current (moved).
    inp.desired = vec![want("n", &[0], &[("0", 8000)], member("chat", 18082, "v1"))];
    let plan = plan_layout(&inp);
    assert_eq!(ops(&plan), ["stop chat", "start chat", "stop chat"]);
    assert_eq!(plan["steps"][0]["service_id"], json!("new"));
    assert_eq!(plan["steps"][0]["reason"], json!("extra instance"));
    assert_eq!(plan["steps"][1]["node_id"], json!("n"));
    assert_eq!(plan["steps"][2]["service_id"], json!("old"));
    assert_eq!(
        plan["steps"][2]["reason"],
        json!("moved (new copy already serving)")
    );
}

#[test]
fn cross_node_move_to_a_later_node_converges() {
    let mut inp = two_nodes();
    inp.current = vec![running("old", "a", &[0], 18080)];
    inp.desired = vec![want("b", &[0], &[("0", 8000)], member("chat", 18081, "v1"))];
    let (done, left) = apply_until_noop(inp);
    // Start the new copy, then stop the old one; the new copy is never stopped.
    assert_eq!(done, ["start b:18081 new-1", "stop a:18080 old"]);
    assert_only(&left, "b", &[0], 18081);
}

#[test]
fn cross_node_move_to_an_earlier_node_converges() {
    let mut inp = two_nodes();
    inp.current = vec![running("old", "b", &[0], 18080)];
    inp.desired = vec![want("a", &[0], &[("0", 8000)], member("chat", 18081, "v1"))];
    let (done, left) = apply_until_noop(inp);
    assert_eq!(done, ["start a:18081 new-1", "stop b:18080 old"]);
    assert_only(&left, "a", &[0], 18081);
}

#[test]
fn same_node_moves_converge() {
    // Another card and another port: make-before-break.
    let mut inp = two_nodes();
    inp.current = vec![running("old", "n", &[0], 18080)];
    inp.desired = vec![want("n", &[1], &[("1", 8000)], member("chat", 18081, "v1"))];
    let (done, left) = apply_until_noop(inp);
    assert_eq!(done, ["start n:18081 new-1", "stop n:18080 old"]);
    assert_only(&left, "n", &[1], 18081);
    // Same port: the old copy has to go first.
    let mut inp = two_nodes();
    inp.current = vec![running("old", "n", &[0], 18080)];
    inp.desired = vec![want("n", &[1], &[("1", 8000)], member("chat", 18080, "v1"))];
    let (done, left) = apply_until_noop(inp);
    assert_eq!(done, ["stop n:18080 old", "start n:18080 new-1"]);
    assert_only(&left, "n", &[1], 18080);
}

// ── C89 (issue #70): a cross-node move with two live instances ─────────

#[test]
fn two_instance_cross_node_move_converges_c89() {
    // Two copies of chat on "n" (either listing order), the layout wants one
    // on "b" or "a" (a node sorting after or before "n"). The extra copy is
    // stopped, the new copy starts before the last old one stops (make
    // before break), and the next plan is a no-op: no step ever stops the
    // copy at the target, so an apply cannot oscillate into its 60-step cap.
    for (first, second) in [("x1", "x2"), ("x2", "x1")] {
        for target in ["b", "a"] {
            let mut inp = two_nodes();
            let gpu = |id: &str| if id == "x1" { 0 } else { 1 };
            let port = |id: &str| if id == "x1" { 18080 } else { 18081 };
            inp.current = vec![
                running(first, "n", &[gpu(first)], port(first)),
                running(second, "n", &[gpu(second)], port(second)),
            ];
            inp.desired = vec![want(
                target,
                &[0],
                &[("0", 8000)],
                member("chat", 18082, "v1"),
            )];
            let plan = plan_layout(&inp);
            assert_eq!(
                ops(&plan),
                ["stop chat", "start chat", "stop chat"],
                "{plan}"
            );
            assert_eq!(plan["steps"][0]["reason"], json!("extra instance"));
            assert_eq!(plan["steps"][0]["service_id"], json!(second));
            assert_eq!(plan["steps"][1]["make_before_break"], json!(true));
            assert_eq!(plan["steps"][1]["node_id"], json!(target));
            assert_eq!(plan["steps"][2]["service_id"], json!(first));
            assert_eq!(
                plan["steps"][2]["reason"],
                json!("moved (new copy already serving)")
            );
            let (done, left) = apply_until_noop(inp.clone());
            assert_eq!(
                done,
                [
                    format!("stop n:{} {second}", port(second)),
                    format!("start {target}:18082 new-1"),
                    format!("stop n:{} {first}", port(first)),
                ]
            );
            assert_only(&left, target, &[0], 18082);

            // Mid-move: the new copy already serves at the target while both
            // old copies still run. Both old copies are extras; the new one
            // is current and is never stopped.
            inp.current.push(running("new", target, &[0], 18082));
            inp.current.sort_by(|x, y| x.node_id.cmp(&y.node_id));
            let plan = plan_layout(&inp);
            assert_eq!(ops(&plan), ["stop chat", "stop chat"], "{plan}");
            for step in plan["steps"].as_array().unwrap() {
                assert_eq!(step["reason"], json!("extra instance"), "{plan}");
                assert_eq!(step["node_id"], json!("n"), "{plan}");
                assert_ne!(step["service_id"], json!("new"), "{plan}");
            }
            assert_eq!(plan["unchanged"], json!(["chat"]));
            let (done, left) = apply_until_noop(inp);
            assert_eq!(done.len(), 2, "{done:?}");
            assert!(done.iter().all(|d| d.starts_with("stop n:")), "{done:?}");
            assert_only(&left, target, &[0], 18082);
        }
    }
}
