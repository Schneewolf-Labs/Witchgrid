#[path = "../src/inventory.rs"]
mod inventory;

use inventory::{
    DiskField, DiskInput, DiskParseError, DiskParseErrorKind, Inventory, Memory, parse_cpu_count,
    parse_cpu_temp, parse_disks, parse_linux_memory, parse_macos_memory,
};
use serde_json::{Value, from_str, json, to_value};

const DF: &str = include_str!("fixtures/inventory_df.txt");
const MEMINFO: &str = "MemTotal: 16777217 kB\nMemFree: 3071750 kB\nMemAvailable: 9000000 kB\n\
                       Buffers: 251 kB\nCached: 999999 kB\n";
const VM_STAT: &str = "Mach Virtual Memory Statistics: (page size of 16384 bytes):\n\
                       Pages free: 71.\nPages active: 900.\nPages inactive: 65.\n";

fn disk_corpus() -> Value {
    from_str(include_str!("fixtures/inventory_disk_cases.json")).unwrap()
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
