//! Pure ordinary measurement-row projection from v0.9.7 services.hml:1234–1241.

use serde_json::{Value, json};

use super::gpu_accum::ServiceGpuUsage;

/// Supplied metadata for an already selected ordinary service (running or
/// lingering stopped). The caller supplies the successful profile fingerprint
/// result, including the empty string for a missing/unparseable profile.
pub struct MeasurementMetadata<'a> {
    pub id: &'a str,
    pub profile: &'a str,
    pub port: i32,
    pub pid: i32,
    pub state: &'a str,
    pub gpus_json: Option<&'a str>,
    pub uptime_s: Option<i64>,
    pub profile_fp: &'a str,
}

/// Project the source entry using the successful usage/total pair belonging
/// to this service. Return the ten ordinary fields. The caller supplies
/// an already-selected row with no shared role.
///
/// GPU JSON uses Serde parsing. The qualified boundary covers the common
/// JSON values exercised by the source fixtures (signed i32 integers,
/// strings, booleans, null, arrays and unique-key objects), plus missing
/// text and the tested malformed strings. Null or rejected text defaults
/// to an empty array, other parsed values pass through. General parser
/// acceptance, dynamic number types and raw object order remain open.
pub fn project_measurement_row(
    row: &MeasurementMetadata<'_>,
    (usage, total): &(ServiceGpuUsage, i32),
) -> Value {
    let gpus = row
        .gpus_json
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .filter(|value| !value.is_null())
        .unwrap_or_else(|| json!([]));
    json!({
        "id": row.id,
        "profile": row.profile,
        "port": row.port,
        "pid": row.pid,
        "state": if row.state == "stopped" { "stopping" } else { row.state },
        "gpus": gpus,
        "vram_mb": usage.per,
        "vram_total_mb": total,
        "uptime_s": row.uptime_s,
        "profile_fp": row.profile_fp,
    })
}
