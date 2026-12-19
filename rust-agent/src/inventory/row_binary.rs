//! Supplied profile-text binary lookup from v0.9.7 services.hml:1099–1103.

use serde_json::Value;

/// Hemlock can return a non-string binary despite its string return annotation.
/// This typed helper refuses that input explicitly.
#[derive(Debug, PartialEq, Eq)]
pub struct NonStringBinary;

/// Look up the top-level binary in supplied profile JSON text.
///
/// Missing text, rejected JSON, a missing binary and a null binary select the
/// legacy default. String values, including empty strings, pass through.
/// Parsing uses Serde JSON; equivalence is limited to the tested common JSON
/// inputs and malformed samples. General parser acceptance, duplicate keys,
/// numeric types and non-string dynamic return values are outside this boundary.
pub fn row_binary(profile_json: Option<&str>) -> Result<String, NonStringBinary> {
    let profile = profile_json.and_then(|text| serde_json::from_str::<Value>(text).ok());
    match profile.as_ref().and_then(|value| value.get("binary")) {
        None | Some(Value::Null) => Ok("llama-server".to_owned()),
        Some(Value::String(binary)) => Ok(binary.clone()),
        Some(_) => Err(NonStringBinary),
    }
}
