//! Pure per-service GPU accumulation from v0.9.7 services.hml:1226–1227.

use std::collections::BTreeMap;

use serde::Serialize;

use super::{app_claims::ServiceClaims, compute_apps::ComputeApp};

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct ServiceGpuUsage {
    pub service_index: usize,
    /// Canonical decimal GPU keys. Object member order is immaterial.
    pub per: BTreeMap<String, i32>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct GpuAccumError {
    pub service_index: usize,
    pub app_index: usize,
    pub kind: GpuAccumErrorKind,
}

#[derive(Debug, PartialEq, Eq)]
pub enum GpuAccumErrorKind {
    MissingApp,
    NegativeGpuIndex,
    Overflow { gpu_index: i32 },
}

/// Supply the ordered claims from `attribute_compute_apps` and the same
/// app slice. Claims must retain their unique app indices and encounter order.
/// Each service starts with an empty map. Each claimed row adds its signed i32
/// usage to the previous i32 value (or zero), including zero-valued entries.
/// The pinned Hemlock build throws on intermediate i32 addition overflow.
/// Return a typed error at the first such addition, without partial results.
/// Out-of-bounds app indices and negative claimed GPU indices are also refused.
/// This computes only the per-service maps, including empty ones.
pub fn accumulate_gpu_usage(
    claims: &[ServiceClaims],
    apps: &[ComputeApp],
) -> Result<Vec<ServiceGpuUsage>, GpuAccumError> {
    let mut services = Vec::with_capacity(claims.len());
    for claim in claims {
        let mut per = BTreeMap::new();
        for &app_index in &claim.app_indices {
            let error = |kind| GpuAccumError {
                service_index: claim.service_index,
                app_index,
                kind,
            };
            let app = apps
                .get(app_index)
                .ok_or_else(|| error(GpuAccumErrorKind::MissingApp))?;
            if app.gpu_index < 0 {
                return Err(error(GpuAccumErrorKind::NegativeGpuIndex));
            }
            let usage = per.entry(app.gpu_index.to_string()).or_insert(0_i32);
            *usage = usage.checked_add(app.used_mb).ok_or_else(|| {
                error(GpuAccumErrorKind::Overflow {
                    gpu_index: app.gpu_index,
                })
            })?;
        }
        services.push(ServiceGpuUsage {
            service_index: claim.service_index,
            per,
        });
    }
    Ok(services)
}
