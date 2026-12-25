use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap},
    io,
};

use serde::Deserialize;
use serde_json::{Value, json};
use witchgrid_rust_agent::inventory::{
    compute_apps::ComputeApp,
    gpu_accum::{GpuAccumError, GpuAccumErrorKind, GpuUsageTotalError},
    gpu_compose::GpuCompositionError,
    gpu_residual::GpuMemory,
    lingering::LingeringInputs,
    lingering_compose::{LingeringCandidate, compose_lingering_inventory},
    measured_compose::{SelectedMeasurementGpu, SelectedMeasurementService},
    members::MeasurementMember,
    row_projection::MeasurementMetadata,
    service_pids::ProcessTableEntry,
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
    since_s: Option<i32>,
    profile_json: Option<String>,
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
    dependencies: Dependencies,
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
struct Dependencies {
    binary: String,
    group_alive: bool,
    process_alive: bool,
    service_healthy: bool,
}

struct Supplied<'a> {
    agent_pid: i32,
    ordinal: usize,
    dependencies: &'a Dependencies,
    calls: &'a RefCell<Vec<Value>>,
}

impl LingeringInputs for Supplied<'_> {
    fn get_pid(&mut self) -> i32 {
        self.calls
            .borrow_mut()
            .push(json!([self.ordinal, "get_pid"]));
        self.agent_pid
    }

    fn row_binary(&mut self, profile_json: Option<&str>) -> String {
        self.calls
            .borrow_mut()
            .push(json!([self.ordinal, "row_binary", profile_json]));
        self.dependencies.binary.clone()
    }

    fn group_alive(&mut self, pid: i32) -> bool {
        self.calls
            .borrow_mut()
            .push(json!([self.ordinal, "group_alive", pid]));
        self.dependencies.group_alive
    }

    fn process_alive(&mut self, pid: i32) -> bool {
        self.calls
            .borrow_mut()
            .push(json!([self.ordinal, "process_alive", pid]));
        self.dependencies.process_alive
    }

    fn service_healthy(&mut self, pid: i32, binary: &str) -> bool {
        self.calls
            .borrow_mut()
            .push(json!([self.ordinal, "service_healthy", pid, binary]));
        self.dependencies.service_healthy
    }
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
}

fn cases() -> Vec<Case> {
    serde_json::from_str(include_str!(
        "../fixtures/inventory_lingering_compose_cases.json"
    ))
    .unwrap()
}

fn compose(case: &Case, calls: &RefCell<Vec<Value>>) -> Result<Value, GpuCompositionError> {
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
    let mut services: Vec<_> = case
        .services
        .iter()
        .zip(&members)
        .enumerate()
        .map(|(ordinal, (service, members))| {
            let row = &service.row;
            LingeringCandidate {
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
                since_s: row.since_s,
                profile_json: row.profile_json.as_deref(),
                inputs: Supplied {
                    agent_pid: case.agent_pid,
                    ordinal,
                    dependencies: &service.dependencies,
                    calls,
                },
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
    compose_lingering_inventory(
        &case.measured_at,
        &mut services,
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
        let measurement = &source["measurement"];
        let expected = if measurement["phase"] == "accumulation" {
            assert_eq!(
                measurement["error"],
                "[line 165] Integer overflow: i32 addition"
            );
            Err(GpuCompositionError::Services(
                GpuUsageTotalError::Accumulation(GpuAccumError {
                    service_index: measurement["service_index"].as_u64().unwrap() as usize,
                    app_index: measurement["app_index"].as_u64().unwrap() as usize,
                    kind: GpuAccumErrorKind::Overflow {
                        gpu_index: measurement["gpu_index"].as_i64().unwrap() as i32,
                    },
                }),
            ))
        } else {
            assert!(measurement.get("phase").is_none());
            Ok(measurement.clone())
        };
        let calls = RefCell::new(Vec::new());
        assert_eq!(compose(&case, &calls), expected, "{}", case.name);
        assert_eq!(
            json!(calls.into_inner()),
            source["calls"],
            "calls: {}",
            case.name
        );
    }
}

#[test]
fn lingering_compose_samples() {
    check_cases(None);
}

#[test]
#[ignore = "run_lingering_compose_source.py supplies fresh pinned Hemlock observations"]
fn lingering_compose_samples_match_pinned_source() {
    check_cases(Some(serde_json::from_reader(io::stdin().lock()).unwrap()));
}
