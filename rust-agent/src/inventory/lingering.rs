//! Supplied-input stopped-row decision from v0.9.7 services.hml:287–296.

const STOP_ESCALATE_WINDOW_SECONDS: i32 = 3600;

pub struct StoppedRow<'a> {
    pub share_role: Option<&'a str>,
    /// Null or the result of a successful source i32 conversion.
    pub since_s: Option<i32>,
    pub pid: i32,
    pub profile_json: Option<&'a str>,
}

/// Successful supplied results for the source dependency calls, evaluated lazily.
/// Implementations for this boundary use only fixture inputs.
pub trait LingeringInputs {
    fn get_pid(&mut self) -> i32;
    fn row_binary(&mut self, profile_json: Option<&str>) -> String;
    fn group_alive(&mut self, pid: i32) -> bool;
    fn process_alive(&mut self, pid: i32) -> bool;
    fn service_healthy(&mut self, pid: i32, binary: &str) -> bool;
}

/// The caller supplies a stopped row and successful, typed dependency results.
/// Dynamic conversion and dependency failures are outside this boundary.
pub fn stopped_row_lingering(row: &StoppedRow<'_>, inputs: &mut impl LingeringInputs) -> bool {
    if row.share_role == Some("member") {
        return false;
    }
    if row
        .since_s
        .is_some_and(|since| since > STOP_ESCALATE_WINDOW_SECONDS)
    {
        return false;
    }
    if row.pid <= 1 || row.pid == inputs.get_pid() {
        return false;
    }
    let binary = inputs.row_binary(row.profile_json);
    if binary == "local" {
        return inputs.group_alive(row.pid);
    }
    inputs.process_alive(row.pid) && inputs.service_healthy(row.pid, &binary)
}
