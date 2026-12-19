//! Pure per-service GPU accumulation from v0.9.7 services.hml:1226–1227.

use std::collections::{BTreeMap, btree_map::Entry};

use serde::Serialize;

use super::{
    app_claims::ServiceClaims,
    compute_apps::ComputeApp,
    vram_total::{VramTotalError, vram_total},
};

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct ServiceGpuUsage {
    pub service_index: usize,
    /// Canonical decimal GPU keys. Serialized object member order is immaterial.
    pub per: BTreeMap<String, i32>,
    #[serde(skip)]
    key_order: Vec<String>,
}

impl ServiceGpuUsage {
    /// Decimal GPU keys in first-claim encounter order.
    pub fn key_order(&self) -> &[String] {
        &self.key_order
    }

    /// Compact persistence text for the canonical decimal GPU keys and i32 values.
    pub(super) fn measurement_json(&self) -> String {
        let entries: Vec<_> = self
            .key_order
            .iter()
            .map(|key| format!("\"{key}\":{}", self.per[key]))
            .collect();
        format!("{{{}}}", entries.join(","))
    }

    /// Compute the checked i32 total in the retained source key order.
    pub fn total(&self) -> Result<i32, VramTotalError> {
        vram_total(Some((&self.per, &self.key_order)))
    }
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
    claims
        .iter()
        .map(|claim| accumulate_service(claim, apps))
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
pub enum GpuUsageTotalError {
    Accumulation(GpuAccumError),
    Total {
        service_index: usize,
        kind: VramTotalError,
    },
}

/// Compose accumulation and total for each supplied service in encounter
/// order. Finish its accumulation before totaling it, and stop on the first
/// error before processing subsequent services. Return no partial results.
pub fn accumulate_gpu_usage_with_totals(
    claims: &[ServiceClaims],
    apps: &[ComputeApp],
) -> Result<Vec<(ServiceGpuUsage, i32)>, GpuUsageTotalError> {
    claims
        .iter()
        .map(|claim| accumulate_service_with_total(claim, apps))
        .collect()
}

pub(super) fn accumulate_service_with_total(
    claim: &ServiceClaims,
    apps: &[ComputeApp],
) -> Result<(ServiceGpuUsage, i32), GpuUsageTotalError> {
    let usage = accumulate_service(claim, apps).map_err(GpuUsageTotalError::Accumulation)?;
    let total = usage.total().map_err(|kind| GpuUsageTotalError::Total {
        service_index: claim.service_index,
        kind,
    })?;
    Ok((usage, total))
}

pub(super) fn accumulate_service(
    claim: &ServiceClaims,
    apps: &[ComputeApp],
) -> Result<ServiceGpuUsage, GpuAccumError> {
    let mut per = BTreeMap::new();
    let mut key_order = Vec::new();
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
        let usage = match per.entry(app.gpu_index.to_string()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                key_order.push(entry.key().clone());
                entry.insert(0_i32)
            }
        };
        *usage = usage.checked_add(app.used_mb).ok_or_else(|| {
            error(GpuAccumErrorKind::Overflow {
                gpu_index: app.gpu_index,
            })
        })?;
    }
    Ok(ServiceGpuUsage {
        service_index: claim.service_index,
        per,
        key_order,
    })
}
