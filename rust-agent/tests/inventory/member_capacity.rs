use std::io;

use serde_json::{Value, json};
use witchgrid_rust_agent::inventory::member_capacity::{
    MemberCapacityError, MemberIntent, member_ctx_per_slot, member_slots,
};

const CASES: &str = include_str!("../fixtures/inventory_member_capacity_cases.json");

// This is a fixture adapter only. Any non-null value must be a signed i32;
// no dynamic coercion is admitted into the qualified boundary.
fn field(intent: &Value, name: &str) -> Option<i32> {
    let value = &intent[name];
    if value.is_null() {
        None
    } else {
        Some(i32::try_from(value.as_i64().unwrap()).unwrap())
    }
}

fn split_result(result: Result<i32, MemberCapacityError>) -> (Option<i32>, Option<String>) {
    match result {
        Ok(value) => (Some(value), None),
        Err(error) => (None, Some(error.to_string())),
    }
}

fn check_cases(source: Option<&Value>) {
    let cases: Vec<Value> = serde_json::from_str(CASES).unwrap();
    assert!(!cases.is_empty());
    if let Some(source) = source {
        assert_eq!(source.as_object().unwrap().len(), cases.len());
    }
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let profile = &case["profile"];
        assert!(profile.is_null() || profile.is_object(), "{name}");
        let intent = &profile["intent"];
        assert!(intent.is_null() || intent.is_object(), "{name}");
        let input = intent.is_object().then(|| MemberIntent {
            parallel_slots: field(intent, "parallel_slots"),
            context: field(intent, "context"),
        });
        let (slots, slots_error) = split_result(member_slots(input.as_ref()));
        let (ctx, ctx_error) = split_result(member_ctx_per_slot(input.as_ref()));
        let actual =
            json!({"slots": slots, "slots_error": slots_error, "ctx": ctx, "ctx_error": ctx_error});
        let expected = &case["expected"];
        assert_eq!(&actual, expected, "{name}");
        if let Some(source) = source {
            assert_eq!(&actual, &source[name], "pinned source {name}");
        }
    }
}

#[test]
fn member_capacity_samples() {
    check_cases(None);
}

#[test]
#[ignore = "run_member_capacity_source.py supplies pinned Hemlock observations on stdin"]
fn member_capacity_matches_pinned_source() {
    let source = serde_json::from_reader(io::stdin().lock()).unwrap();
    check_cases(Some(&source));
}
