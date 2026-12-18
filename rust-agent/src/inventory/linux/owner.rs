use std::path::Path;

use super::gpu_command::{GpuCaptureError, capture_command};
use crate::inventory::unmanaged::OwnerOutput;

/// Run the v0.9.7 owner query against a caller-supplied absolute executable.
/// Missing commands and unsuccessful exits yield no owner result. Successful
/// stdout is retained for the existing unmanaged parser, including empty or
/// malformed text. Capture safeguards are returned to the caller.
pub fn run_owner_query(
    executable: &Path,
    pid: i32,
) -> Result<Option<OwnerOutput>, GpuCaptureError> {
    let path = format!("/proc/{pid}");
    capture_command(executable, &["-c", "%U %u", &path])
        .map(|capture| capture.map(|(exit_code, output)| OwnerOutput { exit_code, output }))
}
