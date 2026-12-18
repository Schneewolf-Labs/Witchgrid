use std::{collections::BTreeMap, io};

use serde::Deserialize;
use serde_json::Value;
use witchgrid_rust_agent::inventory::{
    app_claims::ServiceClaims,
    compute_apps::ComputeApp,
    gpu_accum::accumulate_gpu_usage_with_totals,
    gpu_projection::GpuMeasurementMetadata,
    gpu_residual::GpuResidual,
    members::MeasurementMember,
    projection_compose::{
        SelectedGpuProjection, SelectedServiceProjection, compose_measurement_projection,
    },
    row_projection::MeasurementMetadata,
};

#[derive(Deserialize)]
struct Row {
    id: String,
    profile: String,
    port: i32,
    pid: i32,
    state: String,
    gpus_json: Option<String>,
    uptime_s: Option<i64>,
    share_role: Option<String>,
}

#[derive(Deserialize)]
struct Member {
    profile: String,
    fp: String,
}

#[derive(Deserialize)]
struct Service {
    row: Row,
    per: BTreeMap<String, i32>,
    total: i32,
    profile_fp: String,
    members: Vec<Member>,
}

#[derive(Deserialize)]
struct Gpu {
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
struct GpuRow {
    gpu: Gpu,
    residual: Residual,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    measured_at: String,
    services: Vec<Service>,
    gpus: Option<Vec<GpuRow>>,
    other: Vec<Value>,
    source: Value,
}

fn check_cases(observed: Option<BTreeMap<String, Value>>) {
    let cases: Vec<Case> = serde_json::from_str(include_str!(
        "../fixtures/inventory_projection_compose_cases.json"
    ))
    .unwrap();
    assert!(!cases.is_empty());
    if let Some(source) = &observed {
        assert_eq!(source.len(), cases.len());
    }
    for case in cases {
        // Prepare successful typed usage pairs using the existing constructor
        // path. Both the fixture map and total must agree before projection.
        let mut apps = Vec::new();
        let mut claims = Vec::new();
        for (service_index, service) in case.services.iter().enumerate() {
            let start = apps.len();
            apps.extend(service.per.iter().map(|(key, &used_mb)| ComputeApp {
                pid: service.row.pid,
                gpu_index: key.parse().unwrap(),
                used_mb,
            }));
            claims.push(ServiceClaims {
                service_index,
                app_indices: (start..apps.len()).collect(),
            });
        }
        let usage = accumulate_gpu_usage_with_totals(&claims, &apps).unwrap();
        let members: Vec<Vec<_>> = case
            .services
            .iter()
            .map(|service| {
                service
                    .members
                    .iter()
                    .map(|member| MeasurementMember {
                        profile: &member.profile,
                        fp: &member.fp,
                    })
                    .collect()
            })
            .collect();
        let services: Vec<_> = case
            .services
            .iter()
            .enumerate()
            .map(|(index, service)| {
                assert_eq!(usage[index].0.per, service.per, "{}", case.name);
                assert_eq!(usage[index].1, service.total, "{}", case.name);
                let row = &service.row;
                SelectedServiceProjection {
                    row: MeasurementMetadata {
                        id: &row.id,
                        profile: &row.profile,
                        port: row.port,
                        pid: row.pid,
                        state: &row.state,
                        gpus_json: row.gpus_json.as_deref(),
                        uptime_s: row.uptime_s,
                        profile_fp: &service.profile_fp,
                    },
                    usage: &usage[index],
                    share_role: row.share_role.as_deref(),
                    members: &members[index],
                }
            })
            .collect();
        let gpu_rows = case.gpus.as_deref().unwrap_or_default();
        let residuals: Vec<_> = gpu_rows
            .iter()
            .map(|row| GpuResidual {
                index: row.gpu.index,
                used_mb: row.residual.used_mb,
                services_mb: row.residual.services_mb,
                other_mb: row.residual.other_mb,
            })
            .collect();
        let gpus: Vec<_> = gpu_rows
            .iter()
            .zip(&residuals)
            .map(|(row, residual)| SelectedGpuProjection {
                row: GpuMeasurementMetadata {
                    index: row.gpu.index,
                    name: row.gpu.name.as_deref(),
                    total_mb: row.gpu.total_mb,
                    free_mb: row.gpu.free_mb,
                },
                residual,
            })
            .collect();
        let actual =
            compose_measurement_projection(&case.measured_at, &services, &gpus, &case.other);
        assert_eq!(actual, case.source, "{}", case.name);
        if let Some(source) = &observed {
            assert_eq!(actual, source[&case.name], "source: {}", case.name);
        }
    }
}

#[test]
fn projection_compose_samples() {
    check_cases(None);
}

#[test]
#[ignore = "run_projection_compose_source.py supplies fresh pinned Hemlock observations"]
fn projection_compose_samples_match_pinned_source() {
    check_cases(Some(serde_json::from_reader(io::stdin().lock()).unwrap()));
}
