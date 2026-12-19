//! Fixture-only arithmetic and successful measurement composition.

use serde_json::Value;

use super::{
    app_claims::ServiceClaims,
    compute_apps::ComputeApp,
    gpu_accum::{ServiceGpuUsage, accumulate_gpu_usage_with_totals},
    gpu_compose::{GpuCompositionError, compose_gpu_usage},
    gpu_projection::GpuMeasurementMetadata,
    gpu_residual::GpuMemory,
    members::MeasurementMember,
    projection_compose::{
        SelectedGpuProjection, SelectedServiceProjection, compose_measurement_projection,
    },
    row_projection::MeasurementMetadata,
};

/// An already-selected service, including supplied successful fingerprints.
pub struct SelectedMeasurementService<'a> {
    pub row: MeasurementMetadata<'a>,
    pub share_role: Option<&'a str>,
    pub members: &'a [MeasurementMember<'a>],
}

/// One hardware row with its supplied name and arithmetic inputs.
pub struct SelectedMeasurementGpu<'a> {
    pub memory: GpuMemory,
    pub name: Option<&'a str>,
}

/// Pair each selected service with its supplied claims in encounter order.
/// Claims refer to the original app slice and retain their service indices
/// for error reporting. The caller supplies the ordered unclaimed rows.
/// Finish each service's accumulation/total before the next service, then
/// finish ordered GPU residuals before composing the successful projection.
/// Return the original typed arithmetic error without any partial object.
/// Missing and empty GPU lists are equivalent. No IO or selection occurs.
pub fn compose_measured_inventory(
    measured_at: &str,
    services: Vec<(SelectedMeasurementService<'_>, ServiceClaims)>,
    apps: &[ComputeApp],
    gpus: Option<Vec<SelectedMeasurementGpu<'_>>>,
    other: &[Value],
) -> Result<Value, GpuCompositionError> {
    let (services, claims): (Vec<_>, Vec<_>) = services.into_iter().unzip();
    let usage =
        accumulate_gpu_usage_with_totals(&claims, apps).map_err(GpuCompositionError::Services)?;
    finish_measured_inventory(measured_at, services, usage, gpus, other)
}

/// Finish GPU residuals and projection using already successful row arithmetic.
pub(super) fn finish_measured_inventory(
    measured_at: &str,
    services: Vec<SelectedMeasurementService<'_>>,
    usage: Vec<(ServiceGpuUsage, i32)>,
    gpus: Option<Vec<SelectedMeasurementGpu<'_>>>,
    other: &[Value],
) -> Result<Value, GpuCompositionError> {
    let (memory, names): (Vec<_>, Vec<_>) = gpus
        .unwrap_or_default()
        .into_iter()
        .map(|gpu| (gpu.memory, gpu.name))
        .unzip();
    let arithmetic = compose_gpu_usage(Ok(usage), Some(&memory))?;
    let services: Vec<_> = services
        .into_iter()
        .zip(&arithmetic.services)
        .map(|(service, usage)| SelectedServiceProjection {
            row: service.row,
            usage,
            share_role: service.share_role,
            members: service.members,
        })
        .collect();
    let gpus: Vec<_> = memory
        .iter()
        .zip(names)
        .zip(&arithmetic.gpus)
        .map(|((gpu, name), residual)| SelectedGpuProjection {
            row: GpuMeasurementMetadata {
                index: gpu.index,
                name,
                total_mb: gpu.total_mb,
                free_mb: gpu.free_mb,
            },
            residual,
        })
        .collect();
    Ok(compose_measurement_projection(
        measured_at,
        &services,
        &gpus,
        other,
    ))
}
