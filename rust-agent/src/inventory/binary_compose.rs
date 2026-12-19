//! Fixture-only fallible stopped-row decision and eligible membership composition.

use std::collections::HashMap;

use serde_json::{Value, json};

use super::{
    app_claims::{claim_service_apps, unclaimed_apps},
    binary_lingering::{BinaryLingeringInputs, stopped_row_binary_lingering},
    compute_apps::ComputeApp,
    gpu_accum::{GpuUsageTotalError, accumulate_service},
    gpu_compose::GpuCompositionError,
    lingering::StoppedRow,
    measured_compose::{
        SelectedMeasurementGpu, SelectedMeasurementService, finish_measured_inventory,
    },
    membership_compose::{MembershipQueryRow, compose_membership_inventory},
    row_binary::NonStringBinary,
    row_projection::MeasurementMetadata,
    service_pids::{ProcessTableEntry, service_pid_set},
};

/// One typed candidate row with successful supplied lingering dependencies.
pub struct BinaryLingeringCandidate<'a, I> {
    pub service: SelectedMeasurementService<'a>,
    pub since_s: Option<i32>,
    pub profile_json: Option<&'a str>,
    pub inputs: I,
}

/// A refusal identifies the original filtered query index, including skipped rows.
#[derive(Debug, PartialEq, Eq)]
pub enum BinaryCompositionError {
    Binary {
        query_index: usize,
        error: NonStringBinary,
    },
    Write {
        query_index: usize,
        error: String,
    },
    Fingerprint {
        query_index: usize,
        error: String,
    },
    Measurement(GpuCompositionError),
}

/// Candidates are supplied in measurement query order (started_at descending).
/// Apply the source state and share-role predicate, then retain every query
/// index, including rows skipped by the lingering or PID guards. The agent
/// PID and each dependency's get_pid result belong to the same snapshot.
/// All lingering decisions precede membership and arithmetic here. The first
/// reached refusal stops the decision pass and returns no measurement. Only
/// successful typed dependency/table inputs are qualified; no SQL, native
/// acquisition, or general source effect/interleaving equivalence is implied.
pub fn compose_binary_lingering_inventory<I: BinaryLingeringInputs>(
    measured_at: &str,
    candidates: &mut [BinaryLingeringCandidate<'_, I>],
    apps: &[ComputeApp],
    gpus: Option<Vec<SelectedMeasurementGpu<'_>>>,
    agent_pid: i32,
    table: &HashMap<String, ProcessTableEntry>,
) -> Result<Value, BinaryCompositionError> {
    let mut rows = Vec::new();
    for (query_index, candidate) in candidates
        .iter_mut()
        .filter(|candidate| candidate.selected())
        .enumerate()
    {
        let lingering = candidate.lingering(query_index)?;
        let service = &candidate.service;
        rows.push(MembershipQueryRow {
            service: SelectedMeasurementService {
                row: MeasurementMetadata { ..service.row },
                share_role: service.share_role,
                members: service.members,
            },
            lingering,
        });
    }
    compose_membership_inventory(measured_at, &rows, apps, gpus, agent_pid, table)
        .map_err(BinaryCompositionError::Measurement)
}

impl<I: BinaryLingeringInputs> BinaryLingeringCandidate<'_, I> {
    fn selected(&self) -> bool {
        matches!(self.service.row.state, "running" | "stopped")
            && self.service.share_role != Some("member")
    }

    fn lingering(&mut self, query_index: usize) -> Result<bool, BinaryCompositionError> {
        if self.service.row.state != "stopped" {
            return Ok(false);
        }
        stopped_row_binary_lingering(
            &StoppedRow {
                share_role: self.service.share_role,
                since_s: self.since_s,
                pid: self.service.row.pid,
                profile_json: self.profile_json,
            },
            &mut self.inputs,
        )
        .map_err(|error| BinaryCompositionError::Binary { query_index, error })
    }
}

/// Complete each selected row's decision, membership, claim and checked
/// arithmetic before evaluating the next row. Claim state belongs to the
/// original app slice, and errors keep their original filtered query index.
/// The first reached error returns no measurement. Only after successful
/// rows do we collect other apps and finish GPU residuals and projection.
/// Inputs and limitations are those of compose_binary_lingering_inventory.
pub fn compose_ordered_binary_lingering_inventory<I: BinaryLingeringInputs>(
    measured_at: &str,
    candidates: &mut [BinaryLingeringCandidate<'_, I>],
    apps: &[ComputeApp],
    gpus: Option<Vec<SelectedMeasurementGpu<'_>>>,
    agent_pid: i32,
    table: &HashMap<String, ProcessTableEntry>,
) -> Result<Value, BinaryCompositionError> {
    compose_ordered_inventory_with_write(
        measured_at,
        candidates,
        apps,
        gpus,
        agent_pid,
        table,
        |_, _, _, _| Ok(()),
    )
}

/// Fixture-only measurement write boundary. The callback receives the original
/// filtered query index, compact encounter-order VRAM JSON, timestamp and row ID.
/// An accumulation error prevents the write; a successful write precedes the
/// checked total. Callback errors stop immediately, with no rollback of earlier
/// callback completions. Fingerprints and selected members remain supplied
/// successful values; lazy fingerprint and member-query effects are unqualified.
pub fn compose_ordered_inventory_with_write<I: BinaryLingeringInputs>(
    measured_at: &str,
    candidates: &mut [BinaryLingeringCandidate<'_, I>],
    apps: &[ComputeApp],
    gpus: Option<Vec<SelectedMeasurementGpu<'_>>>,
    agent_pid: i32,
    table: &HashMap<String, ProcessTableEntry>,
    write: impl FnMut(usize, &str, &str, &str) -> Result<(), String>,
) -> Result<Value, BinaryCompositionError> {
    compose_ordered_inventory_with_fingerprint(
        measured_at,
        candidates,
        apps,
        gpus,
        agent_pid,
        table,
        (write, |_, row, _| Ok(row.profile_fp.to_owned())),
    )
}

/// Fixture-only row fingerprint boundary. The supplied callback represents
/// row_profile_fp, including parsing and any fallible fingerprint dependency.
/// It receives the filtered query index, row metadata and stored profile text.
/// Successful accumulation, write and total precede invocation. A refusal
/// stops the loop immediately; completed writes remain observable. Server
/// member selection and member fingerprints are still supplied separately.
pub fn compose_ordered_inventory_with_fingerprint<I, W, F>(
    measured_at: &str,
    candidates: &mut [BinaryLingeringCandidate<'_, I>],
    apps: &[ComputeApp],
    gpus: Option<Vec<SelectedMeasurementGpu<'_>>>,
    agent_pid: i32,
    table: &HashMap<String, ProcessTableEntry>,
    (mut write, mut fingerprint): (W, F),
) -> Result<Value, BinaryCompositionError>
where
    I: BinaryLingeringInputs,
    W: FnMut(usize, &str, &str, &str) -> Result<(), String>,
    F: FnMut(usize, &MeasurementMetadata<'_>, Option<&str>) -> Result<String, String>,
{
    let mut claimed = vec![false; apps.len()];
    let mut fingerprints = Vec::new();
    let mut services = Vec::new();
    let mut usage = Vec::new();
    for (query_index, candidate) in candidates
        .iter_mut()
        .filter(|candidate| candidate.selected())
        .enumerate()
    {
        let lingering = candidate.lingering(query_index)?;
        let service = &candidate.service;
        let pid = service.row.pid;
        if (service.row.state == "stopped" && !lingering) || pid <= 1 || pid == agent_pid {
            continue;
        }

        let members = service_pid_set(pid, table);
        let claim = claim_service_apps(query_index, &members, apps, &mut claimed);
        let service_usage = accumulate_service(&claim, apps)
            .map_err(GpuUsageTotalError::Accumulation)
            .map_err(GpuCompositionError::Services)
            .map_err(BinaryCompositionError::Measurement)?;
        write(
            query_index,
            &service_usage.measurement_json(),
            measured_at,
            service.row.id,
        )
        .map_err(|error| BinaryCompositionError::Write { query_index, error })?;
        let total = service_usage
            .total()
            .map_err(|kind| GpuUsageTotalError::Total {
                service_index: query_index,
                kind,
            })
            .map_err(GpuCompositionError::Services)
            .map_err(BinaryCompositionError::Measurement)?;
        let fp = fingerprint(query_index, &service.row, candidate.profile_json)
            .map_err(|error| BinaryCompositionError::Fingerprint { query_index, error })?;
        fingerprints.push(fp);
        usage.push((service_usage, total));
        services.push(SelectedMeasurementService {
            row: MeasurementMetadata { ..service.row },
            share_role: service.share_role,
            members: service.members,
        });
    }
    for (service, fp) in services.iter_mut().zip(&fingerprints) {
        service.row.profile_fp = fp;
    }
    let other: Vec<_> = unclaimed_apps(apps, &claimed)
        .map(|app| json!(app))
        .collect();
    finish_measured_inventory(measured_at, services, usage, gpus, &other)
        .map_err(BinaryCompositionError::Measurement)
}
