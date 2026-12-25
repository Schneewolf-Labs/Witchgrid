use std::{collections::HashMap, io};

use serde::Deserialize;
use serde_json::Value;
use witchgrid_rust_agent::inventory::members::{MeasurementMember, extend_measurement_members};

#[derive(Deserialize)]
struct Member {
    profile: String,
    fp: String,
}

#[derive(Deserialize)]
struct Row {
    share_role: Option<String>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    base: String,
    row: Row,
    members: Vec<Member>,
    expected_members: Option<Value>,
}

#[derive(Deserialize)]
struct Base {
    name: String,
    source: Value,
}

fn check_cases(observed: Option<HashMap<String, Value>>) {
    let bases: Vec<Base> = serde_json::from_str(include_str!(
        "../fixtures/inventory_row_projection_cases.json"
    ))
    .unwrap();
    let cases: Vec<Case> =
        serde_json::from_str(include_str!("../fixtures/inventory_members_cases.json")).unwrap();
    assert!(!cases.is_empty());
    if let Some(source) = &observed {
        assert_eq!(source.len(), cases.len());
    }

    for case in cases {
        let base = &bases
            .iter()
            .find(|base| base.name == case.base)
            .unwrap()
            .source;
        let mut actual = base.clone();
        let members: Vec<_> = case
            .members
            .iter()
            .map(|member| MeasurementMember {
                profile: &member.profile,
                fp: &member.fp,
            })
            .collect();
        extend_measurement_members(
            actual.as_object_mut().unwrap(),
            case.row.share_role.as_deref(),
            &members,
        );
        let mut expected = base.clone();
        assert!(expected.get("members").is_none());
        if let Some(members) = case.expected_members {
            expected["members"] = members;
        }
        assert_eq!(actual, expected, "{}", case.name);
        if let Some(source) = &observed {
            assert_eq!(actual, source[&case.name]["entry"], "source: {}", case.name);
        }
    }
}

#[test]
fn members_samples() {
    check_cases(None);
}

#[test]
#[ignore = "run_members_source.py supplies fresh pinned Hemlock observations"]
fn members_samples_match_pinned_source() {
    check_cases(Some(serde_json::from_reader(io::stdin().lock()).unwrap()));
}
