use std::path::Path;

use super::gpu_command::{CommandCapture, GpuCaptureError, capture_command};
use crate::inventory::compute_apps::{ComputeApp, ComputeAppParseError, parse_compute_apps};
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

#[derive(Debug, PartialEq, Eq)]
pub enum ComputeAppsError {
    Capture(GpuCaptureError),
    Parse(ComputeAppParseError),
}

/// Run the fixed compute-app query once with a trusted absolute executable.
/// Keep a slot for each supplied GPU, even if its UUID is missing. An empty
/// slice skips execution. Unavailable commands and failed exits yield no rows.
/// The two-second deadline and 64 KiB stdout limit are capture errors.
pub fn run_nvidia_compute_apps(
    executable: &Path,
    gpus: &[Option<(&str, i32)>],
) -> Result<Vec<ComputeApp>, ComputeAppsError> {
    const COMPUTE_ARGS: [&str; 2] = [
        "--query-compute-apps=pid,used_memory,gpu_uuid",
        "--format=csv,noheader,nounits",
    ];
    if gpus.is_empty() {
        return Ok(Vec::new());
    }
    let capture = capture_command(executable, &COMPUTE_ARGS).map_err(ComputeAppsError::Capture)?;
    let output = capture.as_ref().map(|(exit_code, stdout)| NvidiaOutput {
        exit_code: *exit_code,
        stdout,
    });
    parse_compute_apps(gpus, output).map_err(ComputeAppsError::Parse)
}
