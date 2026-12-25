//! Pure per-GPU service and residual memory from v0.9.7 services.hml:1262–1269.

use std::collections::BTreeMap;

use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub struct GpuMemory {
    pub index: i32,
    pub total_mb: i32,
    pub free_mb: i32,
    pub used_mb: Option<i32>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct GpuResidual {
    pub index: i32,
    pub used_mb: i32,
    pub services_mb: i32,
    pub other_mb: i32,
}

#[derive(Debug, PartialEq, Eq)]
pub struct GpuResidualError {
    /// Zero-based position in the supplied GPU slice.
    pub gpu_row: usize,
    pub kind: GpuResidualErrorKind,
}

#[derive(Debug, PartialEq, Eq)]
pub enum GpuResidualErrorKind {
    ServiceSum { service_row: usize },
    UsedFallback,
    Residual,
}

/// Supply GPUs and per-service maps in their source encounter order.
/// A null GPU list is empty; a null map or absent decimal GPU key contributes
/// zero. Each GPU row is independent, including repeated indices. Check the
/// service sum before evaluating the optional used-memory fallback, then
/// check the subtraction before clamping negative residuals to zero.
/// Return the first overflowing operation without any partial results.
pub fn gpu_residual(
    gpus: Option<&[GpuMemory]>,
    services: &[Option<&BTreeMap<String, i32>>],
) -> Result<Vec<GpuResidual>, GpuResidualError> {
    let gpus = gpus.unwrap_or_default();
    let mut residuals = Vec::with_capacity(gpus.len());
    for (gpu_row, gpu) in gpus.iter().enumerate() {
        let error = |kind| GpuResidualError { gpu_row, kind };
        let key = gpu.index.to_string();
        let mut services_mb = 0_i32;
        for (service_row, per) in services.iter().enumerate() {
            let usage = per.and_then(|map| map.get(&key)).copied().unwrap_or(0);
            services_mb = services_mb
                .checked_add(usage)
                .ok_or_else(|| error(GpuResidualErrorKind::ServiceSum { service_row }))?;
        }
        let used_mb = match gpu.used_mb {
            Some(used) => used,
            None => gpu
                .total_mb
                .checked_sub(gpu.free_mb)
                .ok_or_else(|| error(GpuResidualErrorKind::UsedFallback))?,
        };
        let other_mb = used_mb
            .checked_sub(services_mb)
            .ok_or_else(|| error(GpuResidualErrorKind::Residual))?
            .max(0);
        residuals.push(GpuResidual {
            index: gpu.index,
            used_mb,
            services_mb,
            other_mb,
        });
    }
    Ok(residuals)
}
