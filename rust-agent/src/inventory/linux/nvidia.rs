use std::path::Path;

use super::gpu_command::{CommandCapture, GpuCaptureError, capture_command};
use crate::inventory::nvidia::{NvidiaGpu, NvidiaOutput, NvidiaParseError, parse_nvidia_csv};

const ARGS: [&str; 2] = [
    "--query-gpu=index,name,memory.total,memory.free,uuid,power.draw,power.limit,temperature.gpu",
    "--format=csv,noheader,nounits",
];

/// Owns the capture so parsed names and UUIDs can borrow directly from stdout.
pub struct NvidiaCommandOutput(CommandCapture);

impl NvidiaCommandOutput {
    /// Unavailable captures and nonzero exits yield an empty GPU list.
    pub fn parse(&self) -> Result<Vec<NvidiaGpu<'_>>, NvidiaParseError> {
        parse_nvidia_csv(self.0.as_ref().ok().and_then(Option::as_ref).map(
            |(exit_code, stdout)| NvidiaOutput {
                exit_code: *exit_code,
                stdout,
            },
        ))
    }

    pub(super) fn check_capture(&self) -> Result<(), GpuCaptureError> {
        self.0.as_ref().map(|_| ()).map_err(|err| *err)
    }
}

/// Run the fixed NVIDIA inventory query with a trusted absolute executable path.
/// Capture up to 64 KiB of UTF-8 stdout within two seconds and reap the direct
/// child. Stdin and stderr go to /dev/null. Capture failures are unavailable.
pub fn run_nvidia_smi(executable: &Path) -> NvidiaCommandOutput {
    NvidiaCommandOutput(capture_command(executable, &ARGS))
}
