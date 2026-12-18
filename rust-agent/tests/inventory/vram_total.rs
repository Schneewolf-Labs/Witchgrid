use std::{
    collections::{BTreeMap, HashMap},
    io,
};

use serde::Deserialize;
use serde_json::{Value, to_value};
use witchgrid_rust_agent::inventory::vram_total::{VramTotalError, vram_total};

#[derive(Deserialize)]
struct Case {
    name: String,
    assignments: Option<Vec<(i32, i32)>>,
    source: Value,
    overflow_index: Option<usize>,
}

fn check_cases(observed: Option<HashMap<String, Value>>) {
    let cases: Vec<Case> =
        serde_json::from_str(include_str!("../fixtures/inventory_vram_total_cases.json")).unwrap();
    assert!(!cases.is_empty());
    if let Some(source) = &observed {
        assert_eq!(source.len(), cases.len());
    }
    for case in cases {
        if let Some(source) = &observed {
            assert_eq!(source[&case.name], case.source, "source: {}", case.name);
        }
        let mut keys = Vec::new();
        let per = case.assignments.map(|assignments| {
            let mut per = BTreeMap::new();
            for (gpu_index, value) in assignments {
                let key = gpu_index.to_string();
                if per.insert(key.clone(), value).is_none() {
                    keys.push(key);
                }
            }
            per
        });
        assert_eq!(
            to_value(&keys).unwrap(),
            case.source["keys"],
            "{}",
            case.name
        );
        let result = vram_total(per.as_ref().map(|per| (per, keys.as_slice())));
        if let Some(index) = case.overflow_index {
            assert_eq!(
                case.source["error"],
                "[line 7] Integer overflow: i32 addition"
            );
            assert_eq!(
                result,
                Err(VramTotalError::Overflow { key_index: index }),
                "{}",
                case.name
            );
        } else {
            assert_eq!(case.source["type"], "i32");
            assert_eq!(
                to_value(result.unwrap()).unwrap(),
                case.source["total"],
                "{}",
                case.name
            );
        }
    }
}

#[test]
fn vram_total_samples() {
    check_cases(None);
}

#[test]
#[ignore = "run_vram_total_source.py supplies fresh pinned Hemlock observations"]
fn vram_total_samples_match_pinned_source() {
    check_cases(Some(serde_json::from_reader(io::stdin().lock()).unwrap()));
}

#[test]
fn vram_total_rejects_invalid_key_order() {
    let per = BTreeMap::from([("0".to_owned(), 2), ("10".to_owned(), 3)]);
    for keys in [
        vec!["0"],
        vec!["0", "0"],
        vec!["0", "1"],
        vec!["0", "10", "10"],
    ] {
        let keys: Vec<String> = keys.into_iter().map(str::to_owned).collect();
        assert_eq!(
            vram_total(Some((&per, &keys))),
            Err(VramTotalError::InvalidKeyOrder)
        );
    }
}
