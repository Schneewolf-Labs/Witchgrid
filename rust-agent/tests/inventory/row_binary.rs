use std::{collections::HashMap, io};

use serde::Deserialize;
use serde_json::{Value, json};
use witchgrid_rust_agent::inventory::row_binary::{NonStringBinary, row_binary};

#[derive(Deserialize)]
struct Case {
    name: String,
    profile_json: Option<String>,
    expected: Value,
    rust_unsupported: bool,
}

fn check_cases(observed: Option<HashMap<String, Value>>) {
    let cases: Vec<Case> =
        serde_json::from_str(include_str!("../fixtures/inventory_row_binary_cases.json")).unwrap();
    assert!(!cases.is_empty());
    if let Some(source) = &observed {
        assert_eq!(source.len(), cases.len());
    }
    for case in cases {
        let actual = row_binary(case.profile_json.as_deref());
        let expected = if let Some(source) = &observed {
            assert_eq!(source[&case.name], case.expected, "source: {}", case.name);
            &source[&case.name]
        } else {
            &case.expected
        };
        if case.rust_unsupported {
            assert!(!expected["binary"].is_string() && !expected["binary"].is_null());
            assert_ne!(expected["type"], "string");
            assert_eq!(actual, Err(NonStringBinary), "{}", case.name);
        } else {
            assert_eq!(
                json!({"binary": actual.unwrap(), "type": "string"}),
                *expected,
                "{}",
                case.name
            );
        }
    }
}

#[test]
fn row_binary_samples() {
    check_cases(None);
}

#[test]
#[ignore = "run_row_binary_source.py supplies fresh pinned Hemlock observations"]
fn row_binary_samples_match_pinned_source() {
    check_cases(Some(serde_json::from_reader(io::stdin().lock()).unwrap()));
}
