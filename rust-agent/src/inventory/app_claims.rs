//! Pure compute-app claims from v0.9.7 services.hml::measure_services.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use super::compute_apps::ComputeApp;

/// State of a row already selected by the source measurement query.
#[derive(Debug, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum ServiceState {
    Running,
    Stopped { lingering: bool },
}

/// Supply memberships from the inventory PID-set boundary, and the result
/// of the stopped-row lingering check where applicable.
pub struct ServiceMembership<'a> {
    pub pid: i32,
    pub state: ServiceState,
    pub members: &'a HashSet<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct ServiceClaims {
    /// Position in the supplied service slice.
    pub service_index: usize,
    /// Positions in the supplied compute-app slice, in encounter order.
    pub app_indices: Vec<usize>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct AppAttribution<'a> {
    pub services: Vec<ServiceClaims>,
    pub other: Vec<&'a ComputeApp>,
}

/// Supply running/stopped, non-member rows in source query order
/// (started_at descending), and the agent PID from the same snapshot.
/// Every eligible service gets an entry, even with no claims. Each app row
/// can be claimed once by the first matching service; negative GPU indices
/// always remain unclaimed. This boundary provides no resource totals or
/// process identity.
pub fn attribute_compute_apps<'a>(
    services: &[ServiceMembership<'_>],
    apps: &'a [ComputeApp],
    agent_pid: i32,
) -> AppAttribution<'a> {
    let mut claimed = vec![false; apps.len()];
    let mut service_claims = Vec::new();
    for (service_index, service) in services.iter().enumerate() {
        if matches!(service.state, ServiceState::Stopped { lingering: false })
            || service.pid <= 1
            || service.pid == agent_pid
        {
            continue;
        }
        let mut app_indices = Vec::new();
        for (app_index, app) in apps.iter().enumerate() {
            if !claimed[app_index]
                && service.members.contains(&app.pid.to_string())
                && app.gpu_index >= 0
            {
                claimed[app_index] = true;
                app_indices.push(app_index);
            }
        }
        service_claims.push(ServiceClaims {
            service_index,
            app_indices,
        });
    }
    let other = apps
        .iter()
        .zip(claimed)
        .filter_map(|(app, claimed)| (!claimed).then_some(app))
        .collect();
    AppAttribution {
        services: service_claims,
        other,
    }
}
