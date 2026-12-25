//! Pure shared-server member extension from v0.9.7 services.hml:1244–1252.

use serde_json::{Map, Value, json};

/// One already-selected member and its supplied successful fingerprint.
pub struct MeasurementMember<'a> {
    pub profile: &'a str,
    pub fp: &'a str,
}

/// Extend the ten-field measurement entry from `project_measurement_row`.
/// The caller supplies the role and the ordered selected member rows with
/// successful fingerprints. The entry must initially have no members field.
/// Only the exact server role adds the field, including an empty array when
/// there are no members. Supplied order and duplicates are retained.
pub fn extend_measurement_members(
    entry: &mut Map<String, Value>,
    share_role: Option<&str>,
    members: &[MeasurementMember<'_>],
) {
    if share_role == Some("server") {
        let members = members
            .iter()
            .map(|member| json!({ "profile": member.profile, "fp": member.fp }))
            .collect();
        entry.insert("members".to_owned(), Value::Array(members));
    }
}
