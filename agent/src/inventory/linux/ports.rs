use std::{collections::HashMap, path::Path};

use super::gpu_command::{GpuCaptureError, capture_command};
use crate::inventory::ports::{PortParseError, SsOutput, parse_listening_ports_by_pid};

#[derive(Debug, PartialEq, Eq)]
pub enum ListeningPortsError {
    Capture(GpuCaptureError),
    Parse(PortParseError),
}

/// Run `ss -Hltnp` once with a trusted absolute executable path. Missing
/// commands, unsuccessful exits and empty stdout yield an empty map.
/// The 64 KiB stdout limit and two-second deadline are capture errors.
pub fn run_listening_ports(
    executable: &Path,
) -> Result<HashMap<String, Vec<i32>>, ListeningPortsError> {
    let capture = capture_command(executable, &["-Hltnp"]).map_err(ListeningPortsError::Capture)?;
    let output = capture.as_ref().map(|(exit_code, stdout)| SsOutput {
        exit_code: *exit_code,
        stdout,
    });
    parse_listening_ports_by_pid(output).map_err(ListeningPortsError::Parse)
}
