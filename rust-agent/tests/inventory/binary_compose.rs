use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap},
    io,
};

use serde::Deserialize;
use serde_json::{Value, json};
use witchgrid_rust_agent::inventory::{
    binary_compose::{
        BinaryCompositionError, BinaryLingeringCandidate, compose_binary_lingering_inventory,
        compose_ordered_binary_lingering_inventory, compose_ordered_inventory_with_fingerprint,
        compose_ordered_inventory_with_write,
    },
    binary_lingering::BinaryLingeringInputs,
    compute_apps::ComputeApp,
    gpu_accum::{GpuAccumError, GpuAccumErrorKind, GpuUsageTotalError},
    gpu_compose::GpuCompositionError,
    gpu_residual::GpuMemory,
    measured_compose::{SelectedMeasurementGpu, SelectedMeasurementService},
    members::MeasurementMember,
    row_binary::NonStringBinary,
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
    share_key: Option<String>,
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

impl BinaryLingeringInputs for Supplied<'_> {
    fn get_pid(&mut self) -> i32 {
        self.calls
            .borrow_mut()
            .push(json!([self.ordinal, "get_pid"]));
        self.agent_pid
    }

    fn observe_row_binary(&mut self, profile_json: Option<&str>) {
        self.calls
            .borrow_mut()
            .push(json!([self.ordinal, "row_binary", profile_json]));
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
    rust_refusal: Option<usize>,
}

fn cases() -> Vec<Case> {
    serde_json::from_str(include_str!(
        "../fixtures/inventory_binary_compose_cases.json"
    ))
    .unwrap()
}

fn compose(case: &Case, calls: &RefCell<Vec<Value>>) -> Result<Value, BinaryCompositionError> {
    compose_with_order(case, calls, false)
}

fn compose_with_order(
    case: &Case,
    calls: &RefCell<Vec<Value>>,
    ordered: bool,
) -> Result<Value, BinaryCompositionError> {
    compose_with_callback(
        case,
        calls,
        ordered,
        None::<fn(usize, &str, &str, &str) -> Result<(), String>>,
    )
}

fn compose_with_callback(
    case: &Case,
    calls: &RefCell<Vec<Value>>,
    ordered: bool,
    write: Option<impl FnMut(usize, &str, &str, &str) -> Result<(), String>>,
) -> Result<Value, BinaryCompositionError> {
    compose_with_callbacks(
        case,
        calls,
        ordered,
        write,
        None::<fn(usize, &MeasurementMetadata<'_>, Option<&str>) -> Result<String, String>>,
    )
}

fn compose_with_callbacks(
    case: &Case,
    calls: &RefCell<Vec<Value>>,
    ordered: bool,
    write: Option<impl FnMut(usize, &str, &str, &str) -> Result<(), String>>,
    fingerprint: Option<
        impl FnMut(usize, &MeasurementMetadata<'_>, Option<&str>) -> Result<String, String>,
    >,
) -> Result<Value, BinaryCompositionError> {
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
    let mut services = prepare_candidates(case, &members, calls);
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
    if let Some(write) = write {
        if let Some(fingerprint) = fingerprint {
            return compose_ordered_inventory_with_fingerprint(
                &case.measured_at,
                &mut services,
                &apps,
                gpus,
                case.agent_pid,
                &case.table,
                (write, fingerprint),
            );
        }
        return compose_ordered_inventory_with_write(
            &case.measured_at,
            &mut services,
            &apps,
            gpus,
            case.agent_pid,
            &case.table,
            write,
        );
    }
    let compose = if ordered {
        compose_ordered_binary_lingering_inventory
    } else {
        compose_binary_lingering_inventory
    };
    compose(
        &case.measured_at,
        &mut services,
        &apps,
        gpus,
        case.agent_pid,
        &case.table,
    )
}

fn prepare_candidates<'a>(
    case: &'a Case,
    members: &'a [Vec<MeasurementMember<'a>>],
    calls: &'a RefCell<Vec<Value>>,
) -> Vec<BinaryLingeringCandidate<'a, Supplied<'a>>> {
    let mut query_index = 0;
    case.services
        .iter()
        .zip(members)
        .map(|(service, members)| {
            let row = &service.row;
            let eligible = matches!(row.state.as_str(), "running" | "stopped")
                && row.share_role.as_deref() != Some("member");
            let ordinal = if eligible {
                let ordinal = query_index;
                query_index += 1;
                ordinal
            } else {
                usize::MAX
            };
            BinaryLingeringCandidate {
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
        .collect()
}

fn check_cases(observed: Option<BTreeMap<String, Value>>) {
    check_cases_with_order(observed, compose);
}

fn check_cases_with_order(
    observed: Option<BTreeMap<String, Value>>,
    compose: impl Fn(&Case, &RefCell<Vec<Value>>) -> Result<Value, BinaryCompositionError>,
) {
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
        let source_calls = source["calls"].as_array().unwrap();
        if case.rust_refusal.is_none() {
            assert!(
                source["lookups"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|lookup| lookup["type"] == "string")
            );
        }
        let (expected, expected_calls) = if let Some(query_index) = case.rust_refusal {
            let first_unsupported = source["lookups"]
                .as_array()
                .unwrap()
                .iter()
                .find(|lookup| lookup["type"] != "string")
                .unwrap();
            assert_eq!(first_unsupported["query_index"], query_index);
            let lookup_position = source_calls
                .iter()
                .position(|call| call[0] == query_index && call[1] == "row_binary")
                .unwrap();
            (
                Err(BinaryCompositionError::Binary {
                    query_index,
                    error: NonStringBinary,
                }),
                &source_calls[..=lookup_position],
            )
        } else if measurement["phase"] == "accumulation" {
            assert_eq!(
                measurement["error"],
                "[line 175] Integer overflow: i32 addition"
            );
            (
                Err(BinaryCompositionError::Measurement(
                    GpuCompositionError::Services(GpuUsageTotalError::Accumulation(
                        GpuAccumError {
                            service_index: measurement["service_index"].as_u64().unwrap() as usize,
                            app_index: measurement["app_index"].as_u64().unwrap() as usize,
                            kind: GpuAccumErrorKind::Overflow {
                                gpu_index: measurement["gpu_index"].as_i64().unwrap() as i32,
                            },
                        },
                    )),
                )),
                source_calls.as_slice(),
            )
        } else {
            assert!(measurement.get("phase").is_none());
            (Ok(measurement.clone()), source_calls.as_slice())
        };
        let calls = RefCell::new(Vec::new());
        assert_eq!(compose(&case, &calls), expected, "{}", case.name);
        assert_eq!(
            json!(calls.into_inner()),
            json!(expected_calls),
            "calls: {}",
            case.name
        );
    }
}

#[test]
fn binary_compose_samples() {
    check_cases(None);
}

#[test]
#[ignore = "run_binary_compose_source.py supplies fresh pinned Hemlock observations"]
fn binary_compose_samples_match_pinned_source() {
    check_cases(Some(serde_json::from_reader(io::stdin().lock()).unwrap()));
}

#[path = "failure_order.rs"]
mod failure_order;

#[path = "ordered_compose.rs"]
mod ordered_compose;

#[path = "write_callback.rs"]
mod write_callback;

#[path = "fingerprint_callback.rs"]
mod fingerprint_callback;

#[path = "member_effects.rs"]
mod member_effects;

#[path = "member_sql.rs"]
mod member_sql;
