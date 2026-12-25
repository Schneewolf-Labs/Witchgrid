//! Fixture-only process membership and attributed inventory composition.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use super::{
    attributed_compose::{MeasurementQueryRow, compose_attributed_inventory},
    compute_apps::ComputeApp,
    gpu_compose::GpuCompositionError,
    measured_compose::{SelectedMeasurementGpu, SelectedMeasurementService},
    row_projection::MeasurementMetadata,
    service_pids::{ProcessTableEntry, service_pid_set},
};

/// A supplied running/stopped non-member query row and its lingering result.
pub struct MembershipQueryRow<'a> {
    pub service: SelectedMeasurementService<'a>,
    pub lingering: bool,
}

/// Derive PID membership from one supplied typed process table. Skipped rows
/// retain their query indices but do not require membership calculation.
/// The remaining inputs and arithmetic error semantics are those of
/// compose_attributed_inventory. No native acquisition or persistence.
pub fn compose_membership_inventory(
    measured_at: &str,
    rows: &[MembershipQueryRow<'_>],
    apps: &[ComputeApp],
    gpus: Option<Vec<SelectedMeasurementGpu<'_>>>,
    agent_pid: i32,
    table: &HashMap<String, ProcessTableEntry>,
) -> Result<Value, GpuCompositionError> {
    let memberships: Vec<_> = rows
        .iter()
        .map(|row| {
            let metadata = &row.service.row;
            if metadata.pid <= 1
                || metadata.pid == agent_pid
                || (metadata.state == "stopped" && !row.lingering)
            {
                HashSet::new()
            } else {
                service_pid_set(metadata.pid, table)
            }
        })
        .collect();
    let attributed_rows: Vec<_> = rows
        .iter()
        .zip(&memberships)
        .map(|(row, pid_members)| MeasurementQueryRow {
            service: SelectedMeasurementService {
                row: MeasurementMetadata { ..row.service.row },
                share_role: row.service.share_role,
                members: row.service.members,
            },
            pid_members,
            lingering: row.lingering,
        })
        .collect();
    compose_attributed_inventory(measured_at, &attributed_rows, apps, gpus, agent_pid)
}
