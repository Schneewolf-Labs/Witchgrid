//! Pure composition of supplied service totals and per-GPU residual arithmetic.

use super::{
    gpu_accum::{GpuUsageTotalError, ServiceGpuUsage},
    gpu_residual::{GpuMemory, GpuResidual, GpuResidualError, gpu_residual},
};

#[derive(Debug, PartialEq, Eq)]
pub struct GpuUsageComposition {
    pub services: Vec<(ServiceGpuUsage, i32)>,
    pub gpus: Vec<GpuResidual>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum GpuCompositionError {
    Services(GpuUsageTotalError),
    Residual(GpuResidualError),
}

/// Supply the result of ordered per-service accumulation and totals, and
/// the GPU rows in source encounter order. All services must finish before
/// residual arithmetic begins. Preserve the supplied service maps, key order
/// and totals, and sum each GPU using the maps in service encounter order.
/// As in the source arithmetic sequence, an earlier service error takes
/// precedence over every GPU error. No partial results are returned.
pub fn compose_gpu_usage(
    services: Result<Vec<(ServiceGpuUsage, i32)>, GpuUsageTotalError>,
    gpus: Option<&[GpuMemory]>,
) -> Result<GpuUsageComposition, GpuCompositionError> {
    let services = services.map_err(GpuCompositionError::Services)?;
    let maps: Vec<_> = services.iter().map(|(usage, _)| Some(&usage.per)).collect();
    let gpus = gpu_residual(gpus, &maps).map_err(GpuCompositionError::Residual)?;
    Ok(GpuUsageComposition { services, gpus })
}
