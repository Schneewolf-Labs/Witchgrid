//! Fixture-only stopped-row decision and eligible membership composition.

use std::collections::HashMap;

use serde_json::Value;

use super::{
    compute_apps::ComputeApp,
    gpu_compose::GpuCompositionError,
    lingering::{LingeringInputs, StoppedRow, stopped_row_lingering},
    measured_compose::{SelectedMeasurementGpu, SelectedMeasurementService},
    membership_compose::{MembershipQueryRow, compose_membership_inventory},
    row_projection::MeasurementMetadata,
    service_pids::ProcessTableEntry,
};

/// One typed candidate row with successful supplied lingering dependencies.
pub struct LingeringCandidate<'a, I> {
    pub service: SelectedMeasurementService<'a>,
    pub since_s: Option<i32>,
    pub profile_json: Option<&'a str>,
    pub inputs: I,
}

/// Candidates are supplied in measurement query order (started_at descending).
/// Apply the source state and share-role predicate, then retain every query
/// index, including rows skipped by the lingering or PID guards. The agent
/// PID and each dependency's get_pid result belong to the same snapshot.
/// All lingering decisions precede membership and arithmetic here. Only
/// successful typed dependency/table inputs are qualified; no SQL, native
/// acquisition, or general source effect/interleaving equivalence is implied.
pub fn compose_lingering_inventory<I: LingeringInputs>(
    measured_at: &str,
    candidates: &mut [LingeringCandidate<'_, I>],
    apps: &[ComputeApp],
    gpus: Option<Vec<SelectedMeasurementGpu<'_>>>,
    agent_pid: i32,
    table: &HashMap<String, ProcessTableEntry>,
) -> Result<Value, GpuCompositionError> {
    let rows: Vec<_> = candidates
        .iter_mut()
        .filter(|candidate| {
            matches!(candidate.service.row.state, "running" | "stopped")
                && candidate.service.share_role != Some("member")
        })
        .map(|candidate| {
            let service = &candidate.service;
            let lingering = service.row.state == "stopped"
                && stopped_row_lingering(
                    &StoppedRow {
                        share_role: service.share_role,
                        since_s: candidate.since_s,
                        pid: service.row.pid,
                        profile_json: candidate.profile_json,
                    },
                    &mut candidate.inputs,
                );
            MembershipQueryRow {
                service: SelectedMeasurementService {
                    row: MeasurementMetadata { ..service.row },
                    share_role: service.share_role,
                    members: service.members,
                },
                lingering,
            }
        })
        .collect();
    compose_membership_inventory(measured_at, &rows, apps, gpus, agent_pid, table)
}
