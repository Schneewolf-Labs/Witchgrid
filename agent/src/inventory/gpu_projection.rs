//! Pure GPU measurement-row projection from v0.9.7 services.hml:1268–1269.

use serde_json::{Value, json};

use super::gpu_residual::GpuResidual;

/// Supplied hardware metadata for one GPU row.
pub struct GpuMeasurementMetadata<'a> {
    pub index: i32,
    pub name: Option<&'a str>,
    pub total_mb: i32,
    pub free_mb: i32,
}

/// Project the seven measurement fields from the hardware row and its
/// corresponding successful residual arithmetic result. The caller pairs
/// rows in encounter order, including repeated GPU indices.
pub fn project_gpu_measurement_row(
    gpu: &GpuMeasurementMetadata<'_>,
    residual: &GpuResidual,
) -> Value {
    json!({
        "index": gpu.index,
        "name": gpu.name,
        "total_mb": gpu.total_mb,
        "used_mb": residual.used_mb,
        "free_mb": gpu.free_mb,
        "services_mb": residual.services_mb,
        "other_mb": residual.other_mb,
    })
}
