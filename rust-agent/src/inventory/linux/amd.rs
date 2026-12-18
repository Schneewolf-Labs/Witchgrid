use std::path::Path;

use super::gpu_command::{CommandCapture, GpuCaptureError, capture_command};
use crate::inventory::amd::{AmdGpu, AmdOutput, AmdParseError, parse_amd_json};

const ARGS: [&str; 6] = [
    "--showmeminfo",
    "vram",
    "--showproductname",
    "--showpower",
    "--showtemp",
    "--json",
];

pub struct AmdCommandOutput(CommandCapture);

impl AmdCommandOutput {
    /// Parse the response in card member order, numbering from `start_index`.
    pub fn parse(&self, start_index: i32) -> Result<Vec<AmdGpu>, AmdParseError> {
        let output = self
            .0
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .map(|(exit_code, stdout)| AmdOutput {
                exit_code: *exit_code,
                stdout,
            });
        parse_amd_json(output, start_index)
    }

    pub(super) fn check_capture(&self) -> Result<(), GpuCaptureError> {
        self.0.as_ref().map(|_| ()).map_err(|err| *err)
    }
}

/// Run the fixed AMD inventory query with a trusted absolute executable path.
/// Capture up to 64 KiB of UTF-8 stdout within two seconds and reap the direct
/// child. Stdin and stderr go to /dev/null. Capture failures are unavailable.
pub fn run_rocm_smi(executable: &Path) -> AmdCommandOutput {
    AmdCommandOutput(capture_command(executable, &ARGS))
}
