//! Fixture-only attribution and measured inventory composition.

use std::collections::HashSet;

use serde_json::{Value, json};

use super::{
    app_claims::{ServiceMembership, ServiceState, attribute_compute_apps},
    compute_apps::ComputeApp,
    gpu_compose::GpuCompositionError,
    measured_compose::{
        SelectedMeasurementGpu, SelectedMeasurementService, compose_measured_inventory,
    },
    row_projection::MeasurementMetadata,
};

/// One supplied query row, with its successful projection inputs and PID set.
/// The lingering result is relevant only to stopped rows.
pub struct MeasurementQueryRow<'a> {
    pub service: SelectedMeasurementService<'a>,
    pub pid_members: &'a HashSet<String>,
    pub lingering: bool,
}

/// Supply running/stopped non-member rows in source query order, their PID
/// sets and lingering results, and the agent PID from the same snapshot.
/// Derive claims and unclaimed apps from the same original app slice; pair
/// each eligible row with its claims by original query index, retaining
/// those indices for arithmetic errors. The projection inputs, including
/// timestamp and fingerprints, are already supplied. No IO or DB effects.
pub fn compose_attributed_inventory(
    measured_at: &str,
    rows: &[MeasurementQueryRow<'_>],
    apps: &[ComputeApp],
    gpus: Option<Vec<SelectedMeasurementGpu<'_>>>,
    agent_pid: i32,
) -> Result<Value, GpuCompositionError> {
    let memberships: Vec<_> = rows
        .iter()
        .map(|row| ServiceMembership {
            pid: row.service.row.pid,
            state: if row.service.row.state == "stopped" {
                ServiceState::Stopped {
                    lingering: row.lingering,
                }
            } else {
                ServiceState::Running
            },
            members: row.pid_members,
        })
        .collect();
    let attribution = attribute_compute_apps(&memberships, apps, agent_pid);
    let services = attribution
        .services
        .into_iter()
        .map(|claim| {
            let service = &rows[claim.service_index].service;
            (
                SelectedMeasurementService {
                    row: MeasurementMetadata { ..service.row },
                    share_role: service.share_role,
                    members: service.members,
                },
                claim,
            )
        })
        .collect();
    let other: Vec<_> = attribution
        .other
        .into_iter()
        .map(|app| json!(app))
        .collect();
    compose_measured_inventory(measured_at, services, apps, gpus, &other)
}
