use std::{
    collections::HashMap,
    fs, io,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::Path,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use witchgrid_rust_agent::inventory::{
    linux::{GpuCaptureError, run_owner_query},
    nvidia::NvidiaOutput,
    unmanaged::{ProcessMetadata, parse_unmanaged_procs},
};

use super::GPU_FIXTURE_LOCK;

const HEADER: &str = r#"#!/bin/sh
dir="${0%/*}"
printf '%s\n' "$#" "$@" >> "$dir/args"
printf '%s\n' "$$" >> "$dir/child"
"#;

fn check_cases(source: Option<&Value>) {
    let cases: Vec<Value> =
        serde_json::from_str(include_str!("../fixtures/inventory_owner_cases.json")).unwrap();
    if let Some(source) = source {
        assert_eq!(source.as_object().unwrap().len(), cases.len());
    }
    let _lock = GPU_FIXTURE_LOCK
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let pid = i32::try_from(case["pid"].as_i64().unwrap()).unwrap();
        let expected = source.map_or(&case["source"], |source| &source[name]);
        assert_eq!(expected, &case["source"], "{name}");
        let dir =
            std::env::temp_dir().join(format!("witchgrid-owner-{}-{name}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let executable = dir.join("fake stat");
        if let Some(script) = case["script"].as_str() {
            fs::write(&executable, format!("{HEADER}{script}")).unwrap();
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let start = Instant::now();
        let result = run_owner_query(&executable, pid);
        let elapsed = start.elapsed();
        if executable.exists() {
            assert_eq!(
                fs::read_to_string(dir.join("args")).unwrap(),
                format!("3\n-c\n%U %u\n/proc/{pid}\n"),
                "{name}"
            );
            let child = fs::read_to_string(dir.join("child")).unwrap();
            // Only the private fake command's direct child is checked for cleanup.
            assert!(
                !Path::new(&format!("/proc/{}", child.trim())).exists(),
                "{name}"
            );
        } else {
            assert!(!dir.join("args").exists(), "{name}");
        }
        fs::remove_dir_all(dir).unwrap();

        if let Some(error) = case["rust_error"].as_str() {
            let expected_error = match error {
                "StdoutLimit" => GpuCaptureError::StdoutLimit,
                "Deadline" => GpuCaptureError::Deadline,
                "InvalidUtf8" => GpuCaptureError::InvalidUtf8,
                _ => panic!("unknown refusal {error}"),
            };
            assert_eq!(result.unwrap_err(), expected_error, "{name}");
            if expected_error == GpuCaptureError::Deadline {
                assert!((Duration::from_secs(2)..Duration::from_secs(5)).contains(&elapsed));
            }
            continue;
        }
        let owner = result.unwrap();
        if matches!(name, "missing" | "failed") {
            assert!(owner.is_none(), "{name}");
        } else {
            let captured = owner.as_ref().unwrap();
            assert_eq!(captured.exit_code, 0, "{name}");
            if name == "empty" {
                assert!(captured.output.is_empty());
            }
            if name == "exact_limit" {
                assert_eq!(captured.output.len(), 65_536);
            }
        }
        let metadata = HashMap::from([(
            pid,
            ProcessMetadata {
                owner,
                ..Default::default()
            },
        )]);
        let stdout = format!("{pid},worker,1,gpu");
        let rows = parse_unmanaged_procs(
            &[Some(("gpu", 0))],
            &[],
            Some(NvidiaOutput {
                exit_code: 0,
                stdout: &stdout,
            }),
            &metadata,
        )
        .unwrap();
        assert_eq!(rows.len(), 1, "{name}");
        assert_eq!(rows[0].pid, pid, "{name}");
        assert_eq!(
            json!({"name_bytes": rows[0].owner_name.as_bytes(), "uid": rows[0].owner_uid}),
            *expected,
            "{name}"
        );
    }
}

#[test]
fn owner_query_samples() {
    check_cases(None);
}

#[test]
fn owner_query_rejects_relative_executable() {
    assert_eq!(
        run_owner_query(Path::new("fake stat"), 42).unwrap_err(),
        GpuCaptureError::RelativeExecutable
    );
}

#[test]
#[ignore = "run_owner_source.py supplies the pinned source observations"]
fn owner_query_matches_pinned_source() {
    let source = serde_json::from_reader(io::stdin().lock()).unwrap();
    check_cases(Some(&source));
}
