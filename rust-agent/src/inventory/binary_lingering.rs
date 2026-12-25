//! Fixture-only fallible binary lookup in the stopped-row decision.

use super::{
    lingering::StoppedRow,
    row_binary::{NonStringBinary, row_binary},
};

/// Successful supplied dependencies and an observation of the binary lookup.
/// All callbacks are evaluated in source order.
pub trait BinaryLingeringInputs {
    fn get_pid(&mut self) -> i32;
    fn observe_row_binary(&mut self, profile_json: Option<&str>);
    fn group_alive(&mut self, pid: i32) -> bool;
    fn process_alive(&mut self, pid: i32) -> bool;
    fn service_healthy(&mut self, pid: i32, binary: &str) -> bool;
}

/// Fallible counterpart of the supplied-result stopped-row decision.
/// The lookup is reached only after the original member, age and PID guards.
/// Unsupported dynamic binary values stop evaluation at the lookup.
pub fn stopped_row_binary_lingering(
    row: &StoppedRow<'_>,
    inputs: &mut impl BinaryLingeringInputs,
) -> Result<bool, NonStringBinary> {
    if row.share_role == Some("member") {
        return Ok(false);
    }
    if row.since_s.is_some_and(|since| since > 3600) {
        return Ok(false);
    }
    if row.pid <= 1 || row.pid == inputs.get_pid() {
        return Ok(false);
    }
    inputs.observe_row_binary(row.profile_json);
    let binary = row_binary(row.profile_json)?;
    if binary == "local" {
        return Ok(inputs.group_alive(row.pid));
    }
    Ok(inputs.process_alive(row.pid) && inputs.service_healthy(row.pid, &binary))
}
