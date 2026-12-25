//! Rust side of `tests/run_macos_source.py`: the runner feeds the pinned
//! v0.9.7 observations (injected command results, host spellings and the
//! source's outputs) on stdin; each is recomputed with the Rust parsers and
//! compared. Decided deviations are asserted explicitly on this side; the
//! runner asserts the v0.9.7 side.

use std::collections::BTreeMap;
use std::io;

use serde::Deserialize;
use serde_json::{Value, json};
use witchgrid_rust_agent::engine_install::{
    Host, Kind, Ran, Tools, host_platform, pick_backend, sd_asset_matches,
};
use witchgrid_rust_agent::inventory::{DiskInput, parse_disks};
use witchgrid_rust_agent::macos::{
    gpus_or_metal, metal_gpus, ps_arg_after, ps_column_args, ps_runs_binary, ps_state_alive,
    ps_uid_matches,
};

#[derive(Deserialize)]
struct Case {
    binary: String,
    query: Value,
}

#[derive(Deserialize)]
struct Observed {
    calls: Vec<Vec<String>>,
    result: Value,
}

#[derive(Deserialize)]
struct Observation {
    case: Case,
    observed: Observed,
}

/// No explicit flavor or non-CUDA backend may run a tool.
struct NoTools;

impl Tools for NoTools {
    fn run(&mut self, argv: &[&str]) -> Ran {
        panic!("unexpected tool run {argv:?}");
    }
}

/// What a Rust executor hands its parser: stdout of a zero exit, else None
/// (a missing command and a nonzero exit are both "unavailable").
fn output<'a>(query: &'a Value, command: &str) -> Option<&'a str> {
    let result = query["exec"].get(command)?;
    (result["exit_code"] == 0).then(|| result["output"].as_str().unwrap())
}

fn source_value(observed: &Observed) -> Option<&Value> {
    observed.result.get("value")
}

#[test]
#[ignore = "run_macos_source.py supplies pinned v0.9.7 observations"]
fn macos_parsers_match_pinned_source() {
    let observations: BTreeMap<String, Observation> =
        serde_json::from_reader(io::stdin().lock()).unwrap();
    assert!(!observations.is_empty());
    let mut decided = 0;
    for (name, Observation { case, observed }) in &observations {
        let q = &case.query;
        let op = q["op"].as_str().unwrap();
        let source = source_value(observed);
        let rust: Value = match (case.binary.as_str(), op) {
            ("services", _) => {
                let pid = q["pid"].as_i64().unwrap() as i32;
                let ps = output(q, "ps");
                let column = match op {
                    "process_alive" => "state",
                    "is_our_uid" => "uid",
                    _ => "command",
                };
                let mut argv = vec!["ps".to_owned()];
                argv.extend(ps_column_args(pid, column));
                assert_eq!(observed.calls, [argv], "{name}: ps argv");
                match op {
                    "proc_runs_binary" => ps_runs_binary(ps, q["arg"].as_str().unwrap()).into(),
                    "read_arg_after" => json!(ps_arg_after(ps, q["arg"].as_str().unwrap())),
                    "is_our_uid" => ps_uid_matches(ps, q["uid"].as_i64().unwrap() as i32).into(),
                    "process_alive" => ps_state_alive(ps).into(),
                    other => panic!("{name}: op {other}"),
                }
            }
            ("hardware", "probe_gpus_metal") => {
                let (total, free) = (q["total"].as_i64().unwrap(), q["free"].as_i64().unwrap());
                json!(metal_gpus(
                    output(q, "system_profiler"),
                    total as i32,
                    free as i32
                ))
            }
            ("hardware", "probe_gpus") => {
                let source = source.unwrap_or_else(|| panic!("{name}: {:?}", observed.result));
                let mut vendor = source["nvidia"].as_array().unwrap().clone();
                vendor.extend(source["amd"].as_array().unwrap().iter().cloned());
                let mut consulted = false;
                let gpus = gpus_or_metal(
                    vendor,
                    q["total"].as_i64().unwrap() as i32,
                    q["free"].as_i64().unwrap() as i32,
                    || {
                        consulted = true;
                        output(q, "system_profiler").map(str::to_owned)
                    },
                );
                let source_consulted = observed
                    .calls
                    .iter()
                    .any(|argv| argv[0] == "system_profiler");
                assert_eq!(consulted, source_consulted, "{name}: Metal consulted");
                assert_eq!(json!(gpus), source["gpus"], "{name}");
                continue;
            }
            ("hardware", "probe_disk") => {
                let path = q["path"].as_str().unwrap();
                // The runner's case directory holds `models` only.
                let exists = path == "models";
                if !exists {
                    assert!(
                        observed.calls.is_empty(),
                        "{name}: df ran for a missing path"
                    );
                } else {
                    // Decided (pre-existing): Rust passes `--` before the path.
                    assert_eq!(observed.calls, [["df", "-B1", path]], "{name}");
                    decided += 1;
                }
                let df = if exists { output(q, "df") } else { None };
                let input = DiskInput { path, output: df };
                match parse_disks(Some(input), &[]) {
                    Ok(disks) => disks
                        .first()
                        .map(|disk| serde_json::to_value(disk).unwrap())
                        .unwrap_or(Value::Null),
                    Err(_) => {
                        // v0.9.7 throws out of the probe; Rust reports a
                        // typed error and the degraded sample skips the disk.
                        assert!(observed.result.get("error").is_some(), "{name}");
                        continue;
                    }
                }
            }
            (engine @ ("llama" | "sd" | "whisper" | "piper"), "detect") => {
                let kind = match engine {
                    "llama" => Kind::Llama,
                    "sd" => Kind::Sd,
                    "whisper" => Kind::Whisper,
                    _ => Kind::Piper,
                };
                let (platform, arch) =
                    (q["platform"].as_str().unwrap(), q["arch"].as_str().unwrap());
                let rust = kind.detect_flavor_for(platform, arch, q["role"].as_str().unwrap());
                if platform == "macos" && arch == "arm64" {
                    // Decided: Hemlock 2.16.0 spells Apple hosts "macos"; v0.9.7
                    // compares with "darwin" and answers null on every Mac.
                    assert_eq!(source, Some(&Value::Null), "{name}");
                    assert_eq!(rust, Some("macos-arm64"), "{name}");
                    assert_eq!(host_platform("macos", "aarch64"), ("macos", "arm64"));
                    decided += 1;
                    continue;
                }
                json!(rust)
            }
            (engine @ ("llama" | "sd" | "whisper"), "cmake") => {
                let kind = match engine {
                    "llama" => Kind::Llama,
                    "sd" => Kind::Sd,
                    _ => Kind::Whisper,
                };
                json!(
                    kind.cmake_flags(
                        q["backend"].as_str().unwrap(),
                        &Host::default(),
                        &mut NoTools
                    )
                    .unwrap()
                )
            }
            ("sd", "asset") => {
                sd_asset_matches(q["name"].as_str().unwrap(), q["flavor"].as_str().unwrap()).into()
            }
            ("common", "pick") => pick_backend(
                q["flavor"].as_str().unwrap(),
                &Host::default(),
                &mut NoTools,
            )
            .into(),
            (binary, op) => panic!("{name}: unknown {binary} {op}"),
        };
        assert_eq!(
            Some(&rust),
            source,
            "{name}: Rust {rust} vs v0.9.7 {:?}",
            observed.result
        );
    }
    println!(
        "{} observations compared, {decided} decided",
        observations.len()
    );
}
