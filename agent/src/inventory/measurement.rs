//! Pure successful measurement-object assembly from v0.9.7 services.hml:1271.

use serde_json::{Value, json};

/// Assemble the four measurement fields from supplied successful outputs.
/// Rows must already be projected (including any service member extension),
/// and apps already unclaimed. Preserve every row and its encounter order.
/// The timestamp is supplied verbatim.
pub fn assemble_measurement(
    measured_at: &str,
    services: &[Value],
    gpus: &[Value],
    other: &[Value],
) -> Value {
    json!({
        "measured_at": measured_at,
        "gpus": gpus,
        "services": services,
        "other": other,
    })
}
