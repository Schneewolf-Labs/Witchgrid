//! Fixture-only composition of successful measurement projections.

use serde_json::Value;

use super::{
    gpu_accum::ServiceGpuUsage,
    gpu_projection::{GpuMeasurementMetadata, project_gpu_measurement_row},
    gpu_residual::GpuResidual,
    measurement::assemble_measurement,
    members::{MeasurementMember, extend_measurement_members},
    row_projection::{MeasurementMetadata, project_measurement_row},
};

/// Pair one already-selected service row with its successful arithmetic and
/// fingerprint results, including the ordered selected members for a server.
pub struct SelectedServiceProjection<'a> {
    pub row: MeasurementMetadata<'a>,
    pub usage: &'a (ServiceGpuUsage, i32),
    pub share_role: Option<&'a str>,
    pub members: &'a [MeasurementMember<'a>],
}

/// Pair one hardware row with its corresponding successful residual result.
pub struct SelectedGpuProjection<'a> {
    pub row: GpuMeasurementMetadata<'a>,
    pub residual: &'a GpuResidual,
}

/// Compose the four existing projection stages in source encounter order.
/// The caller supplies correctly paired successful results, the timestamp
/// and already-unclaimed apps. Empty slices represent empty selections.
/// No selection, arithmetic, fingerprint calculation or persistence occurs.
pub fn compose_measurement_projection(
    measured_at: &str,
    services: &[SelectedServiceProjection<'_>],
    gpus: &[SelectedGpuProjection<'_>],
    other: &[Value],
) -> Value {
    let services = services
        .iter()
        .map(|service| {
            let mut entry = project_measurement_row(&service.row, service.usage);
            extend_measurement_members(
                entry.as_object_mut().expect("measurement row is an object"),
                service.share_role,
                service.members,
            );
            entry
        })
        .collect::<Vec<_>>();
    let gpus = gpus
        .iter()
        .map(|gpu| project_gpu_measurement_row(&gpu.row, gpu.residual))
        .collect::<Vec<_>>();
    assemble_measurement(measured_at, &services, &gpus, other)
}
