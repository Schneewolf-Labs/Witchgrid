use std::{
    collections::{BTreeMap, HashMap},
    io,
};

use serde::Deserialize;
use serde_json::Value;
use witchgrid_rust_agent::inventory::{
    compute_apps::ComputeApp,
    gpu_accum::{GpuAccumError, GpuAccumErrorKind, GpuUsageTotalError},
    gpu_compose::GpuCompositionError,
    gpu_residual::{GpuMemory, GpuResidualError, GpuResidualErrorKind},
    measured_compose::{SelectedMeasurementGpu, SelectedMeasurementService},
    members::MeasurementMember,
    membership_compose::{MembershipQueryRow, compose_membership_inventory},
    row_projection::MeasurementMetadata,
    service_pids::ProcessTableEntry,
    vram_total::VramTotalError,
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
    lingering: bool,
}

#[derive(Deserialize)]
struct Member {
    profile: String,
    fp: String,
}

#[derive(Deserialize)]
struct Service {
    row: Row,
    profile_fp: String,
    members: Vec<Member>,
}

#[derive(Deserialize)]
struct App {
    pid: i32,
    gpu_index: i32,
    used_mb: i32,
}

#[derive(Deserialize)]
struct Gpu {
    #[serde(flatten)]
    memory: GpuMemory,
    name: Option<String>,
}

#[derive(Deserialize)]
struct Overflow {
    gpu_row: usize,
    #[serde(flatten)]
    kind: OverflowKind,
}

#[derive(Deserialize)]
#[serde(tag = "kind")]
enum OverflowKind {
    ServiceSum { service_row: usize },
    UsedFallback,
    Residual,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    measured_at: String,
    services: Vec<Service>,
    apps: Vec<App>,
    gpus: Option<Vec<Gpu>>,
    agent_pid: i32,
    table: HashMap<String, ProcessTableEntry>,
    source: Value,
    overflow_index: Option<usize>,
    overflow: Option<Overflow>,
}

fn cases() -> Vec<Case> {
    serde_json::from_str(include_str!(
        "../fixtures/inventory_membership_compose_cases.json"
    ))
    .unwrap()
}

fn compose(case: &Case) -> Result<Value, GpuCompositionError> {
    let apps: Vec<_> = case
        .apps
        .iter()
        .map(|app| ComputeApp {
            pid: app.pid,
            gpu_index: app.gpu_index,
            used_mb: app.used_mb,
        })
        .collect();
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
        .zip(&members)
        .map(|(service, members)| {
            let row = &service.row;
            MembershipQueryRow {
                service: SelectedMeasurementService {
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
                    share_role: row.share_role.as_deref(),
                    members,
                },
                lingering: row.lingering,
            }
        })
        .collect();
    let gpus = case.gpus.as_ref().map(|gpus| {
        gpus.iter()
            .map(|gpu| SelectedMeasurementGpu {
                memory: GpuMemory {
                    index: gpu.memory.index,
                    total_mb: gpu.memory.total_mb,
                    free_mb: gpu.memory.free_mb,
                    used_mb: gpu.memory.used_mb,
                },
                name: gpu.name.as_deref(),
            })
            .collect()
    });
    compose_membership_inventory(
        &case.measured_at,
        &services,
        &apps,
        gpus,
        case.agent_pid,
        &case.table,
    )
}

fn check_cases(observed: Option<BTreeMap<String, Value>>) {
    let cases = cases();
    assert!(!cases.is_empty());
    if let Some(source) = &observed {
        assert_eq!(source.len(), cases.len());
    }
    for case in cases {
        let source = observed
            .as_ref()
            .map_or(&case.source, |observed| &observed[&case.name]);
        assert_eq!(source, &case.source, "source: {}", case.name);
        let expected = match source["phase"].as_str() {
            Some("accumulation") => {
                assert_eq!(source["error"], "[line 116] Integer overflow: i32 addition");
                Err(GpuCompositionError::Services(
                    GpuUsageTotalError::Accumulation(GpuAccumError {
                        service_index: source["service_index"].as_u64().unwrap() as usize,
                        app_index: source["app_index"].as_u64().unwrap() as usize,
                        kind: GpuAccumErrorKind::Overflow {
                            gpu_index: source["gpu_index"].as_i64().unwrap() as i32,
                        },
                    }),
                ))
            }
            Some("total") => {
                assert_eq!(source["error"], "[line 43] Integer overflow: i32 addition");
                Err(GpuCompositionError::Services(GpuUsageTotalError::Total {
                    service_index: source["service_index"].as_u64().unwrap() as usize,
                    kind: VramTotalError::Overflow {
                        key_index: case.overflow_index.unwrap(),
                    },
                }))
            }
            Some("residual") => {
                let overflow = case.overflow.as_ref().unwrap();
                let (kind, message) = match overflow.kind {
                    OverflowKind::ServiceSum { service_row } => (
                        GpuResidualErrorKind::ServiceSum { service_row },
                        "[line 162] Integer overflow: i32 addition",
                    ),
                    OverflowKind::UsedFallback => (
                        GpuResidualErrorKind::UsedFallback,
                        "[line 163] Integer overflow: i32 subtraction",
                    ),
                    OverflowKind::Residual => (
                        GpuResidualErrorKind::Residual,
                        "[line 164] Integer overflow: i32 subtraction",
                    ),
                };
                assert_eq!(source["error"], message, "{}", case.name);
                assert_eq!(source["gpu_row"], overflow.gpu_row, "{}", case.name);
                assert_eq!(
                    source["services_completed"],
                    case.services
                        .iter()
                        .filter(|service| {
                            let row = &service.row;
                            row.pid > 1
                                && row.pid != case.agent_pid
                                && (row.state != "stopped" || row.lingering)
                        })
                        .count()
                );
                Err(GpuCompositionError::Residual(GpuResidualError {
                    gpu_row: overflow.gpu_row,
                    kind,
                }))
            }
            None => Ok(source.clone()),
            Some(phase) => panic!("Unexpected phase: {phase}"),
        };
        assert_eq!(compose(&case), expected, "{}", case.name);
    }
}

#[test]
fn membership_compose_samples() {
    check_cases(None);
}

#[test]
#[ignore = "run_membership_compose_source.py supplies fresh pinned Hemlock observations"]
fn membership_compose_samples_match_pinned_source() {
    check_cases(Some(serde_json::from_reader(io::stdin().lock()).unwrap()));
}
