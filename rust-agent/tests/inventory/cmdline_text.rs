use std::{collections::HashMap, io};

use serde::Deserialize;
use serde_json::{Value, json};
use witchgrid_rust_agent::inventory::{
    cmdline::{CmdlineTextError, decode_cmdline},
    nvidia::NvidiaOutput,
    unmanaged::{OwnerOutput, ProcessMetadata, parse_unmanaged_procs},
};

#[derive(Deserialize)]
struct Case {
    name: String,
    bytes: Vec<u8>,
    port: i32,
    unsupported_utf8: bool,
}

fn check_samples(source: Option<&Value>) {
    let cases: Vec<Case> = serde_json::from_str(include_str!(
        "../fixtures/inventory_cmdline_text_cases.json"
    ))
    .unwrap();
    assert!(!cases.is_empty());
    if let Some(source) = source {
        assert_eq!(source.as_object().unwrap().len(), cases.len());
    }

    for case in cases {
        let name = &case.name;
        let observed = source.map(|source| &source[name]);
        let source_row = observed.map(|observed| {
            assert_eq!(observed["cmdline"], json!(case.bytes), "{name}");
            assert_eq!(observed["port"], case.port, "{name}");
            serde_json::from_value::<Vec<u8>>(observed["row"].clone()).unwrap()
        });
        let result = decode_cmdline(case.bytes.clone());
        if case.unsupported_utf8 {
            let CmdlineTextError::UnsupportedUtf8(error) = result.expect_err(name);
            assert_eq!(error.into_bytes(), case.bytes, "{name}");
            if let Some(row) = source_row {
                assert!(std::str::from_utf8(&row).is_err(), "{name}");
            }
            continue;
        }

        let cmdline = result.expect(name);
        assert_eq!(cmdline.as_bytes(), case.bytes, "{name}");
        let metadata = HashMap::from([(
            42,
            ProcessMetadata {
                cmdline,
                ports: Vec::new(),
                owner: Some(OwnerOutput {
                    exit_code: 0,
                    output: "fixture 1000".into(),
                }),
            },
        )]);
        let rows = parse_unmanaged_procs(
            &[Some(("GPU-test", 2))],
            &[],
            Some(NvidiaOutput {
                exit_code: 0,
                stdout: "42, server, 128, GPU-test",
            }),
            &metadata,
        )
        .expect(name);
        assert_eq!(rows.len(), 1, "{name}");
        // With no injected listening ports, this is exactly the effective
        // result of port_from_cmdline for the positive/no-port fixture values.
        let expected_ports: Vec<_> = (case.port > 0).then_some(case.port).into_iter().collect();
        assert_eq!(rows[0].ports, expected_ports, "{name}");
        let serialized = serde_json::to_vec(&rows[0]).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&serialized).unwrap(),
            json!({
                "pid": 42, "process_name": "server", "vram_mb": 128, "gpu_index": 2,
                "owner_name": "fixture", "owner_uid": 1000, "ports": expected_ports,
                "cmdline": metadata[&42].cmdline,
            }),
            "{name}"
        );
        if let Some(row) = source_row {
            assert_eq!(serialized, row, "{name}");
        }
    }
}

#[test]
fn cmdline_text_samples() {
    check_samples(None);
}

#[test]
#[ignore = "run_cmdline_text_source.py supplies actual port and individual row JSON bytes"]
fn cmdline_text_matches_pinned_source() {
    let observed = serde_json::from_reader(io::stdin().lock()).unwrap();
    check_samples(Some(&observed));
}
