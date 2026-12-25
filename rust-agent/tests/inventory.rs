use std::io;

use serde_json::{Value, from_str, json, to_value};
use witchgrid_rust_agent::inventory::amd::{
    AmdField, AmdOutput, AmdParseError, AmdParseErrorKind, parse_amd_json,
};
use witchgrid_rust_agent::inventory::cmdline::parse_cmdline;
use witchgrid_rust_agent::inventory::compute_apps::parse_compute_apps;
#[cfg(target_os = "linux")]
use witchgrid_rust_agent::inventory::linux::{ComputeAppsError, ListeningPortsError};
use witchgrid_rust_agent::inventory::nvidia::{
    NvidiaGpu, NvidiaOutput, NvidiaParseError, parse_nvidia_csv,
};
use witchgrid_rust_agent::inventory::ports::{SsOutput, parse_listening_ports_by_pid};
use witchgrid_rust_agent::inventory::unmanaged::parse_unmanaged_procs;
use witchgrid_rust_agent::inventory::{
    DiskField, DiskInput, DiskParseError, DiskParseErrorKind, Inventory, Memory, parse_cpu_count,
    parse_cpu_temp, parse_disks, parse_linux_memory, parse_macos_memory,
};

#[cfg(target_os = "linux")]
#[path = "inventory/acquisition.rs"]
mod acquisition;
#[cfg(target_os = "linux")]
#[path = "inventory/amd_command.rs"]
mod amd_command;
#[path = "inventory/app_claims.rs"]
mod app_claims;
#[path = "inventory/attributed_compose.rs"]
mod attributed_compose;
#[path = "inventory/binary_compose.rs"]
mod binary_compose;
#[path = "inventory/binary_lingering.rs"]
mod binary_lingering;
#[path = "inventory/capacity_compose.rs"]
mod capacity_compose;
#[cfg(target_os = "linux")]
#[path = "inventory/cmdline_reader.rs"]
mod cmdline_reader;
#[path = "inventory/cmdline_text.rs"]
mod cmdline_text;
#[path = "inventory/gpu_accum.rs"]
mod gpu_accum;
#[path = "inventory/gpu_compose.rs"]
mod gpu_compose;
#[path = "inventory/gpu_order.rs"]
mod gpu_order;
#[path = "inventory/gpu_projection.rs"]
mod gpu_projection;
#[path = "inventory/gpu_residual.rs"]
mod gpu_residual;
#[path = "inventory/lingering.rs"]
mod lingering;
#[path = "inventory/lingering_compose.rs"]
mod lingering_compose;
#[path = "inventory/listing_storage.rs"]
mod listing_storage;
#[path = "inventory/main_sql.rs"]
mod main_sql;
#[path = "inventory/measured_compose.rs"]
mod measured_compose;
#[path = "inventory/measurement.rs"]
mod measurement;
#[path = "inventory/member_capacity.rs"]
mod member_capacity;
#[path = "inventory/members.rs"]
mod members;
#[path = "inventory/membership_compose.rs"]
mod membership_compose;
#[cfg(target_os = "linux")]
#[path = "inventory/nvidia_command.rs"]
mod nvidia_command;
#[cfg(target_os = "linux")]
#[path = "inventory/owner_command.rs"]
mod owner_command;
#[cfg(target_os = "linux")]
#[path = "inventory/ports_command.rs"]
mod ports_command;
#[cfg(target_os = "linux")]
#[path = "inventory/process_metadata.rs"]
mod process_metadata;
#[path = "inventory/projection_compose.rs"]
mod projection_compose;
#[path = "inventory/row_binary.rs"]
mod row_binary;
#[path = "inventory/row_projection.rs"]
mod row_projection;
#[path = "inventory/service_pids.rs"]
mod service_pids;
#[path = "inventory/shared_member.rs"]
mod shared_member;
#[path = "inventory/shared_server.rs"]
mod shared_server;
#[cfg(target_os = "linux")]
#[path = "inventory/unmanaged_batch.rs"]
mod unmanaged_batch;
#[path = "inventory/vram_storage.rs"]
mod vram_storage;
#[path = "inventory/vram_total.rs"]
mod vram_total;

// Serialize GPU script creation and execution to avoid inherited write
// descriptors causing ETXTBSY when tests fork concurrently.
#[cfg(target_os = "linux")]
static GPU_FIXTURE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

const DF: &str = include_str!("fixtures/inventory_df.txt");
const MEMINFO: &str = "MemTotal: 16777217 kB\nMemFree: 3071750 kB\nMemAvailable: 9000000 kB\n\
                       Buffers: 251 kB\nCached: 999999 kB\n";
const VM_STAT: &str = "Mach Virtual Memory Statistics: (page size of 16384 bytes):\n\
                       Pages free: 71.\nPages active: 900.\nPages inactive: 65.\n";

fn disk_corpus() -> Value {
    from_str(include_str!("fixtures/inventory_disk_cases.json")).unwrap()
}

fn check_nvidia_samples(source: Option<&Value>) {
    let corpus: Vec<Value> =
        from_str(include_str!("fixtures/inventory_nvidia_cases.json")).unwrap();
    if let Some(source) = source {
        assert_eq!(source.as_object().unwrap().len(), corpus.len());
    }
    for case in &corpus {
        let name = case["name"].as_str().unwrap();
        let expected = source.map_or(&case["source"], |source| &source[name]);
        assert_eq!(expected, &case["source"], "pinned source case {name}");
        let input = case["exit_code"].as_i64().map(|exit_code| NvidiaOutput {
            exit_code: i32::try_from(exit_code).unwrap(),
            stdout: case["stdout"].as_str().unwrap(),
        });
        #[cfg(target_os = "linux")]
        nvidia_command::check_fixture(case, expected, input.as_ref());
        assert_nvidia_result(case, expected, parse_nvidia_csv(input));
    }
}

fn assert_nvidia_result(
    case: &Value,
    expected: &Value,
    result: Result<Vec<NvidiaGpu<'_>>, NvidiaParseError>,
) {
    let name = case["name"].as_str().unwrap();
    if let Some(expected_error) = case.get("rust_error") {
        let error = result.expect_err(name);
        assert_eq!(
            &json!([
                error.line,
                format!("{:?}", error.field),
                format!("{:?}", error.kind)
            ]),
            expected_error,
            "{name}",
        );
    } else {
        assert_eq!(json!({ "gpus": result.expect(name) }), *expected, "{name}");
    }
}

#[test]
fn nvidia_samples_match_shared_fixtures() {
    check_nvidia_samples(None);
}

#[test]
#[ignore = "run_inventory_source.py supplies fresh pinned Hemlock observations on stdin"]
fn nvidia_samples_match_pinned_source() {
    let observed = serde_json::from_reader(io::stdin().lock()).unwrap();
    check_nvidia_samples(Some(&observed));
}

fn check_compute_apps_samples(source: Option<&Value>) {
    let corpus: Vec<Value> =
        from_str(include_str!("fixtures/inventory_compute_apps_cases.json")).unwrap();
    assert!(!corpus.is_empty());
    if let Some(source) = source {
        assert_eq!(source.as_object().unwrap().len(), corpus.len());
    }
    for case in &corpus {
        let name = case["name"].as_str().unwrap();
        let expected = source.map_or(&case["source"], |source| &source[name]);
        assert_eq!(expected, &case["source"], "pinned source case {name}");
        let gpus: Vec<_> = case["gpus"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|gpu| {
                let uuid = gpu["uuid"].as_str()?;
                let index = i32::try_from(gpu["index"].as_i64().unwrap()).unwrap();
                Some((uuid, index))
            })
            .collect();
        let output = case["exit_code"].as_i64().map(|exit_code| NvidiaOutput {
            exit_code: i32::try_from(exit_code).unwrap(),
            stdout: case["stdout"].as_str().unwrap(),
        });
        #[cfg(target_os = "linux")]
        let command = nvidia_command::run_compute_apps_fixture(name, &gpus, output.as_ref());
        let result = parse_compute_apps(&gpus, output);
        if expected["error"].is_string() {
            let error = result.as_ref().expect_err(name);
            assert_eq!(
                json!([error.line, format!("{:?}", error.kind)]),
                case["rust_error"],
                "{name}"
            );
        } else {
            assert_eq!(
                json!({"apps": result.as_ref().expect(name)}),
                *expected,
                "{name}"
            );
        }
        #[cfg(target_os = "linux")]
        assert_eq!(command, result.map_err(ComputeAppsError::Parse), "{name}");
    }
}

#[test]
fn compute_apps_samples_match_shared_fixtures() {
    check_compute_apps_samples(None);
}

#[test]
#[ignore = "run_inventory_source.py supplies fresh pinned Hemlock observations on stdin"]
fn compute_apps_samples_match_pinned_source() {
    let observed = serde_json::from_reader(io::stdin().lock()).unwrap();
    check_compute_apps_samples(Some(&observed));
}

fn check_unmanaged_samples(source: Option<&Value>) {
    let corpus: Vec<Value> =
        from_str(include_str!("fixtures/inventory_unmanaged_cases.json")).unwrap();
    assert!(!corpus.is_empty());
    if let Some(source) = source {
        assert_eq!(source.as_object().unwrap().len(), corpus.len());
    }
    for case in &corpus {
        let name = case["name"].as_str().unwrap();
        let expected = source.map_or(&case["source"], |source| &source[name]);
        assert_eq!(expected, &case["source"], "extracted source case {name}");
        let gpus: Vec<_> = case["gpus"]
            .as_array()
            .unwrap()
            .iter()
            .map(|gpu| {
                let uuid = gpu["uuid"].as_str()?;
                let index = i32::try_from(gpu["index"].as_i64().unwrap()).unwrap();
                Some((uuid, index))
            })
            .collect();
        let known: Vec<i32> = serde_json::from_value(case["known_pids"].clone()).unwrap();
        let metadata = serde_json::from_value(case["metadata"].clone()).unwrap();
        let query = &case["query"];
        let output = query["exit_code"].as_i64().map(|exit_code| NvidiaOutput {
            exit_code: i32::try_from(exit_code).unwrap(),
            stdout: query["output"].as_str().unwrap(),
        });
        #[cfg(target_os = "linux")]
        let command =
            nvidia_command::run_unmanaged_fixture(name, &gpus, &known, output.as_ref(), &metadata);
        let result = parse_unmanaged_procs(&gpus, &known, output, &metadata);
        #[cfg(target_os = "linux")]
        assert_eq!(command.parse(), result, "{name}");
        if expected["error"].is_string() {
            let error = result.expect_err(name);
            assert_eq!(
                json!([
                    error.line,
                    format!("{:?}", error.field),
                    format!("{:?}", error.kind)
                ]),
                case["rust_error"],
                "{name}"
            );
        } else {
            assert_eq!(json!({"procs": result.expect(name)}), *expected, "{name}");
        }
    }
}

#[test]
fn unmanaged_samples_match_shared_fixtures() {
    check_unmanaged_samples(None);
}

#[test]
#[ignore = "run_unmanaged_source.py supplies extracted/injected Hemlock observations on stdin"]
fn unmanaged_samples_match_pinned_source() {
    let observed = serde_json::from_reader(io::stdin().lock()).unwrap();
    check_unmanaged_samples(Some(&observed));
}

fn check_ports_samples(source: Option<&Value>) {
    let corpus: Vec<Value> = from_str(include_str!("fixtures/inventory_ports_cases.json")).unwrap();
    assert!(!corpus.is_empty());
    if let Some(source) = source {
        assert_eq!(source.as_object().unwrap().len(), corpus.len());
    }
    for case in &corpus {
        let name = case["name"].as_str().unwrap();
        let expected = source.map_or(&case["source"], |source| &source[name]);
        assert_eq!(expected, &case["source"], "extracted source case {name}");
        let query = &case["query"];
        let output = (!query.is_null()).then(|| SsOutput {
            exit_code: i32::try_from(query["exit_code"].as_i64().unwrap()).unwrap(),
            stdout: query["output"].as_str().unwrap(),
        });
        #[cfg(target_os = "linux")]
        let command = ports_command::run_ports_fixture(name, output.as_ref());
        let result = parse_listening_ports_by_pid(output);
        if expected["error"].is_string() {
            let error = result.as_ref().expect_err(name);
            assert_eq!(
                json!([error.line, format!("{:?}", error.kind)]),
                case["rust_error"],
                "{name}"
            );
        } else {
            assert_eq!(
                json!({"ports": result.as_ref().expect(name)}),
                *expected,
                "{name}"
            );
        }
        #[cfg(target_os = "linux")]
        assert_eq!(
            command,
            result.map_err(ListeningPortsError::Parse),
            "{name}"
        );
    }
}

#[test]
fn ports_samples_match_shared_fixtures() {
    check_ports_samples(None);
}

#[test]
#[ignore = "run_inventory_source.py --ports-only supplies extracted Hemlock observations on stdin"]
fn ports_samples_match_pinned_source() {
    let observed = serde_json::from_reader(io::stdin().lock()).unwrap();
    check_ports_samples(Some(&observed));
}

fn check_cmdline_samples(source: Option<&Value>) {
    let corpus: Vec<Value> =
        from_str(include_str!("fixtures/inventory_cmdline_cases.json")).unwrap();
    assert!(!corpus.is_empty());
    if let Some(source) = source {
        assert_eq!(source.as_object().unwrap().len(), corpus.len());
    }
    for case in &corpus {
        let name = case["name"].as_str().unwrap();
        let expected = source.map_or(&case["source"], |source| &source[name]);
        assert_eq!(expected, &case["source"], "extracted source case {name}");
        let input: Option<Vec<u8>> = serde_json::from_value(case["input"].clone()).unwrap();
        assert_eq!(json!(parse_cmdline(input.as_deref())), *expected, "{name}");
    }
}

#[test]
fn cmdline_samples_match_shared_fixtures() {
    check_cmdline_samples(None);
}

#[test]
#[ignore = "run_cmdline_source.py supplies extracted Hemlock output bytes on stdin"]
fn cmdline_samples_match_pinned_source() {
    let observed = serde_json::from_reader(io::stdin().lock()).unwrap();
    check_cmdline_samples(Some(&observed));
}

fn check_amd_samples(source: Option<&Value>) {
    let corpus: Vec<Value> = from_str(include_str!("fixtures/inventory_amd_cases.json")).unwrap();
    if let Some(source) = source {
        assert_eq!(source.as_object().unwrap().len(), corpus.len());
    }
    for case in &corpus {
        let name = case["name"].as_str().unwrap();
        let expected = source.map_or(&case["source"], |source| &source[name]);
        assert_eq!(expected, &case["source"], "pinned source case {name}");
        let input = case["exit_code"].as_i64().map(|exit_code| AmdOutput {
            exit_code: i32::try_from(exit_code).unwrap(),
            stdout: case["stdout"].as_str().unwrap(),
        });
        let start_index = i32::try_from(case["start_index"].as_i64().unwrap()).unwrap();
        #[cfg(target_os = "linux")]
        {
            let gpus = amd_command::run_fixture(name, input.as_ref(), start_index).expect(name);
            assert_eq!(json!({ "gpus": gpus }), *expected, "rocm-smi case {name}");
        }
        let gpus = parse_amd_json(input, start_index).expect(name);
        assert_eq!(json!({ "gpus": gpus }), *expected, "{name}");
    }
}

#[test]
fn amd_samples_match_shared_fixtures() {
    check_amd_samples(None);
}

#[test]
#[ignore = "run_inventory_source.py supplies fresh pinned Hemlock observations on stdin"]
fn amd_samples_match_pinned_source() {
    let observed = serde_json::from_reader(io::stdin().lock()).unwrap();
    check_amd_samples(Some(&observed));
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "run_inventory_source.py supplies private commands and fresh pinned Hemlock observations"]
fn mixed_samples_match_pinned_source() {
    use std::path::Path;
    use witchgrid_rust_agent::inventory::linux::run_gpu_commands;

    let samples: Vec<Value> = serde_json::from_reader(io::stdin().lock()).unwrap();
    assert_eq!(samples.len(), 3, "boot and two heartbeats");
    for (index, sample) in samples.iter().enumerate() {
        let commands = Path::new(sample["gpu_commands"].as_str().unwrap());
        let capture = run_gpu_commands(&commands.join("nvidia-smi"), &commands.join("rocm-smi"));
        assert_eq!(
            to_value(capture.parse().unwrap()).unwrap(),
            sample["expected"]["hardware"]["gpus"],
            "mixed sample {index}"
        );
    }
}

#[test]
fn amd_unsupported_reading_returns_typed_error() {
    let input = AmdOutput {
        exit_code: 0,
        stdout: r#"{"card0":{},"card1":{"VRAM Total Memory (B)":1048576}}"#,
    };
    let expected = AmdParseError::Field {
        card: "card1".into(),
        field: AmdField::TotalMb,
        kind: AmdParseErrorKind::UnsupportedValue,
    };
    #[cfg(target_os = "linux")]
    assert_eq!(
        amd_command::run_fixture("unsupported-reading", Some(&input), 0).unwrap_err(),
        expected,
    );
    assert_eq!(parse_amd_json(Some(input), 0).unwrap_err(), expected);
}

#[test]
fn linux_inventory_wire_fields_and_disk_order() {
    let memory = parse_linux_memory(MEMINFO).unwrap();
    let disks = parse_disks(
        Some(DiskInput {
            path: "models",
            output: Some(DF),
        }),
        &[
            DiskInput {
                path: "missing",
                output: None,
            },
            DiskInput {
                path: "failed",
                output: None,
            },
            DiskInput {
                path: "header-only",
                output: DF.get(..DF.find('\n').unwrap() + 1),
            },
            DiskInput {
                path: "scan with space",
                output: Some(DF),
            },
            DiskInput {
                path: "models",
                output: Some(DF),
            },
        ],
    )
    .unwrap();
    let inventory = Inventory {
        cpu_cores: parse_cpu_count(Some(" 16\n")),
        cpu_temp_c: parse_cpu_temp("acpitz 90000\ncoretemp 40500\nx86_pkg_temp 63999\n"),
        ram_total_mb: memory.total_mb,
        ram_free_mb: memory.free_mb,
        disks,
    };
    assert_eq!(
        to_value(inventory).unwrap(),
        json!({
            "cpu_cores": 16, "cpu_temp_c": 63, "ram_total_mb": 16384, "ram_free_mb": 3000,
            "disks": disk_corpus()["ordered"],
        })
    );
}

#[test]
fn cpu_fallbacks_and_sensor_bounds() {
    for output in [
        None,
        Some(""),
        Some("0"),
        Some("-1"),
        Some("eight"),
        Some("2147483648"),
    ] {
        assert_eq!(parse_cpu_count(output), 1);
    }
    assert_eq!(parse_cpu_temp("acpitz 120999\nk10temp 121000\n"), Some(120));
    assert_eq!(
        parse_cpu_temp("cpu_thermal 20000\nacpitz 90000\n"),
        Some(20)
    );
    assert_eq!(parse_cpu_temp(""), None);
    assert_eq!(
        parse_cpu_temp("coretemp bad\nacpitz 19999\nzenpower 99999999999\n"),
        None
    );
}

#[test]
fn linux_memory_requires_all_three_kib_fields() {
    for input in [
        "",
        "MemTotal: 5120 kB\nMemFree: 10 kB\nMemAvailable: 2048 kB\n",
        "MemTotal: 5120 MB\nMemFree: 10 kB\nBuffers: 10 kB\n",
        "MemTotal: 5120 kB\nMemFree: -10 kB\nBuffers: 10 kB\n",
        "MemTotal: 5120 kB\nMemFree: 9223372036854775807 kB\nBuffers: 1 kB\n",
    ] {
        assert_eq!(parse_linux_memory(input), None, "{input:?}");
    }
}

#[test]
fn macos_memory_uses_page_size_and_only_free_plus_inactive() {
    let memory = parse_macos_memory("8589934592\n", Some(VM_STAT)).unwrap();
    assert_eq!(
        memory,
        Memory {
            total_mb: 8192,
            free_mb: 2
        }
    );
    let inventory = Inventory {
        cpu_cores: parse_cpu_count(Some("8\n")),
        cpu_temp_c: None,
        ram_total_mb: memory.total_mb,
        ram_free_mb: memory.free_mb,
        disks: parse_disks(None, &[]).unwrap(),
    };
    assert_eq!(
        to_value(inventory).unwrap(),
        json!({
            "cpu_cores": 8, "cpu_temp_c": null, "ram_total_mb": 8192, "ram_free_mb": 2,
            "disks": [],
        })
    );
    assert_eq!(parse_macos_memory("8589934592", None).unwrap().free_mb, 819);
    assert_eq!(parse_macos_memory("", None), None);
    for input in [
        "",
        "Mach Virtual Memory Statistics: (page size of 4096 bytes):\nPages free: 12.\n",
        "Mach Virtual Memory Statistics: (page size of 4096 bytes):\n\
         Pages free: 9223372036854775807.\nPages inactive: 0.\n",
    ] {
        assert_eq!(
            parse_macos_memory("8589934592", Some(input)),
            None,
            "{input:?}"
        );
    }
}

#[test]
fn disk_samples_match_tagged_source_cases() {
    for case in disk_corpus()["cases"].as_array().unwrap() {
        let path = case["name"].as_str().unwrap();
        let result = parse_disks(
            Some(DiskInput {
                path,
                output: Some(case["stdout"].as_str().unwrap()),
            }),
            &[],
        );
        if let Some(error) = case["rust_error"].as_array() {
            let field = match error[0].as_str().unwrap() {
                "total" => DiskField::Total,
                "free" => DiskField::Free,
                value => panic!("{path}: unknown field {value}"),
            };
            let kind = match error[1].as_str().unwrap() {
                "invalid-number" => DiskParseErrorKind::InvalidNumber,
                "out-of-range" => DiskParseErrorKind::OutOfRange,
                value => panic!("{path}: unknown error kind {value}"),
            };
            assert_eq!(result.unwrap_err(), DiskParseError { path, field, kind });
        } else {
            let expected = match case.get("mib").unwrap() {
                Value::Null => json!([]),
                mib => json!([{
                    "path": path,
                    "role": "canonical",
                    "total_mb": mib[0],
                    "free_mb": mib[1],
                }]),
            };
            assert_eq!(to_value(result.unwrap()).unwrap(), expected, "{path}");
        }
    }
}

#[test]
fn invalid_scan_sample_fails_the_batch() {
    let result = parse_disks(
        Some(DiskInput {
            path: "models",
            output: Some(DF),
        }),
        &[DiskInput {
            path: "scan",
            output: Some("/dev/fixture 4194304 ignored bad ignored\n"),
        }],
    );
    assert_eq!(
        result.unwrap_err(),
        DiskParseError {
            path: "scan",
            field: DiskField::Free,
            kind: DiskParseErrorKind::InvalidNumber,
        }
    );
}

#[cfg(target_os = "linux")]
mod linux_collection {
    use std::io;

    use super::*;
    use witchgrid_rust_agent::inventory::linux::{
        InventoryError, MemoryField, SysinfoSample, collect_with,
    };

    fn sample() -> SysinfoSample {
        SysinfoSample {
            totalram: 4097,
            freeram: 1023,
            bufferram: 1,
            mem_unit: 4096,
        }
    }

    #[test]
    fn collects_ordered_disks_and_separate_memory_samples() {
        let literal_path = "-scan with space;$(touch fixture)";
        let mut checked = Vec::new();
        let mut invoked = Vec::new();
        let mut samples = [
            sample(),
            SysinfoSample {
                totalram: 0,
                freeram: 2047,
                bufferram: 1,
                mem_unit: 1024,
            },
        ]
        .into_iter();
        let inventory = collect_with(
            Some("models"),
            &["missing", "failed", "header-only", literal_path, "models"],
            || 16,
            || Ok(samples.next().unwrap()),
            |path| {
                checked.push(path.to_owned());
                path != "missing"
            },
            |[program, bytes, end_options, path]| {
                assert_eq!([program, bytes, end_options], ["df", "-B1", "--"]);
                invoked.push(path.to_owned());
                match path {
                    "failed" => None,
                    "header-only" => Some(DF.lines().next().unwrap().to_owned() + "\n"),
                    _ => Some(DF.to_owned()),
                }
            },
            None,
        )
        .unwrap();
        assert!(samples.next().is_none());
        assert_eq!(
            checked,
            [
                "models",
                "missing",
                "failed",
                "header-only",
                literal_path,
                "models"
            ]
        );
        assert_eq!(
            invoked,
            ["models", "failed", "header-only", literal_path, "models"]
        );
        let mut disks = disk_corpus()["ordered"].clone();
        disks[1]["path"] = json!(literal_path);
        assert_eq!(
            to_value(inventory).unwrap(),
            json!({
                "cpu_cores": 16, "cpu_temp_c": null, "ram_total_mb": 16, "ram_free_mb": 2,
                "disks": disks,
            })
        );
    }

    #[test]
    fn attaches_injected_temperature_to_successful_collection() {
        let inventory = collect_with(
            None,
            &[],
            || 1,
            || Ok(sample()),
            |_| panic!("no paths configured"),
            |_| panic!("no paths configured"),
            Some("coretemp 51000\n"),
        )
        .unwrap();
        assert_eq!(inventory.cpu_temp_c, Some(51));
    }

    #[test]
    fn nonpositive_sysconf_falls_back_to_one() {
        for count in [-1, 0] {
            let inventory = collect_with(
                None,
                &[],
                || count,
                || Ok(sample()),
                |_| panic!("no paths configured"),
                |_| panic!("no paths configured"),
                None,
            )
            .unwrap();
            assert_eq!(inventory.cpu_cores, 1);
            assert!(inventory.disks.is_empty());
        }
    }

    #[test]
    fn sysinfo_failure_surfaces_the_field_and_os_error() {
        for (failure_call, field) in [(1, MemoryField::Total), (2, MemoryField::Free)] {
            let mut calls = 0;
            let result = collect_with(
                Some("models"),
                &[],
                || panic!("RAM failure ends collection"),
                || {
                    calls += 1;
                    if calls == failure_call {
                        Err(io::Error::from_raw_os_error(libc::EIO))
                    } else {
                        Ok(sample())
                    }
                },
                |_| panic!("RAM failure ends collection"),
                |_| panic!("RAM failure ends collection"),
                None,
            );
            let Err(InventoryError::MemoryUnavailable(actual_field, err)) = result else {
                panic!("expected sysinfo error");
            };
            assert_eq!(actual_field, field);
            assert_eq!(err.raw_os_error(), Some(libc::EIO));
            assert_eq!(calls, failure_call);
        }
    }

    #[test]
    fn unrepresentable_memory_is_a_typed_error() {
        let result = collect_with(
            None,
            &[],
            || panic!("invalid RAM ends collection"),
            || {
                Ok(SysinfoSample {
                    totalram: libc::c_ulong::MAX,
                    mem_unit: libc::c_uint::MAX,
                    ..sample()
                })
            },
            |_| panic!("no paths configured"),
            |_| panic!("no paths configured"),
            None,
        );
        assert!(matches!(
            result,
            Err(InventoryError::MemoryOutOfRange(MemoryField::Total))
        ));

        let result = collect_with(
            None,
            &[],
            || panic!("invalid RAM ends collection"),
            || {
                Ok(SysinfoSample {
                    totalram: 1,
                    freeram: 1 << 31,
                    mem_unit: 1 << 20,
                    ..sample()
                })
            },
            |_| panic!("no paths configured"),
            |_| panic!("no paths configured"),
            None,
        );
        assert!(matches!(
            result,
            Err(InventoryError::MemoryOutOfRange(MemoryField::Free))
        ));
    }

    #[test]
    fn invalid_disk_sample_stops_the_batch() {
        let mut invoked = Vec::new();
        let result = collect_with(
            Some("models"),
            &["invalid", "later"],
            || panic!("invalid disk ends collection"),
            || Ok(sample()),
            |_| true,
            |[_, _, _, path]| {
                invoked.push(path.to_owned());
                Some(if path == "invalid" {
                    "/dev/fixture 4194304 ignored bad ignored\n".to_owned()
                } else {
                    DF.to_owned()
                })
            },
            None,
        );
        let Err(InventoryError::Disk(err)) = result else {
            panic!("expected invalid disk error");
        };
        assert_eq!(
            err,
            DiskParseError {
                path: "invalid",
                field: DiskField::Free,
                kind: DiskParseErrorKind::InvalidNumber,
            }
        );
        assert_eq!(invoked, ["models", "invalid"]);
    }
}
