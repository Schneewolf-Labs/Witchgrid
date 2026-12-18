use std::{collections::HashMap, io};

use serde::Deserialize;
use serde_json::Value;
use witchgrid_rust_agent::inventory::{
    gpu_projection::{GpuMeasurementMetadata, project_gpu_measurement_row},
    gpu_residual::GpuResidual,
};

#[derive(Deserialize)]
struct Hardware {
    index: i32,
    name: Option<String>,
    total_mb: i32,
    free_mb: i32,
}

#[derive(Deserialize)]
struct Residual {
    used_mb: i32,
    services_mb: i32,
    other_mb: i32,
}

#[derive(Deserialize)]
struct Row {
    gpu: Hardware,
    residual: Residual,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    rows: Vec<Row>,
    source: Value,
}

fn check_cases(observed: Option<HashMap<String, Value>>) {
    let cases: Vec<Case> = serde_json::from_str(include_str!(
        "../fixtures/inventory_gpu_projection_cases.json"
    ))
    .unwrap();
    assert!(!cases.is_empty());
    if let Some(source) = &observed {
        assert_eq!(source.len(), cases.len());
    }

    for case in cases {
        let actual = Value::Array(
            case.rows
                .iter()
                .map(|row| {
                    let metadata = GpuMeasurementMetadata {
                        index: row.gpu.index,
                        name: row.gpu.name.as_deref(),
                        total_mb: row.gpu.total_mb,
                        free_mb: row.gpu.free_mb,
                    };
                    let residual = GpuResidual {
                        index: row.gpu.index,
                        used_mb: row.residual.used_mb,
                        services_mb: row.residual.services_mb,
                        other_mb: row.residual.other_mb,
                    };
                    project_gpu_measurement_row(&metadata, &residual)
                })
                .collect(),
        );
        assert_eq!(actual, case.source, "{}", case.name);
        if let Some(source) = &observed {
            assert_eq!(actual, source[&case.name], "source: {}", case.name);
        }
    }
}

#[test]
fn gpu_projection_samples() {
    check_cases(None);
}

#[test]
#[ignore = "run_gpu_projection_source.py supplies fresh pinned Hemlock observations"]
fn gpu_projection_samples_match_pinned_source() {
    check_cases(Some(serde_json::from_reader(io::stdin().lock()).unwrap()));
}
