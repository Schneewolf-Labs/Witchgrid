use std::{io, path::PathBuf};

use serde::Serialize;
use serde_json::Value;

use super::{
    Gpu, GpuCaptureError, GpuParseError, InventoryError, SysinfoSample, cpu_count,
    disk_path_exists, gpus::parse_amd_and_merge, online_cpus, read_cpu_temp, read_sysinfo, run_df,
    run_nvidia_smi, run_rocm_smi, sample_disks, sample_memory,
};
use crate::inventory::{DiskField, DiskParseErrorKind, Inventory};

/// Caller-resolved inventory paths. Command paths must be trusted and absolute,
/// including when a command is absent. The sysfs root must be trusted.
pub struct HardwareInputs {
    pub canonical: Option<String>,
    pub scan_dirs: Vec<String>,
    pub df: PathBuf,
    pub nvidia_smi: PathBuf,
    pub rocm_smi: PathBuf,
    pub sysfs_root: PathBuf,
}

#[derive(Debug)]
pub enum HardwareError {
    Worker(tokio::task::JoinError),
    Memory(InventoryError<'static>),
    NvidiaCapture(GpuCaptureError),
    AmdCapture(GpuCaptureError),
    Gpu(GpuParseError),
    RelativeDfExecutable,
    Disk {
        path: String,
        field: DiskField,
        kind: DiskParseErrorKind,
    },
    Serialize(serde_json::Error),
}

/// One complete Linux probe. The role is also the top-level registration role.
#[derive(Debug)]
pub struct HardwareSample {
    role: &'static str,
    hardware: Value,
}

impl HardwareSample {
    pub fn role(&self) -> &'static str {
        self.role
    }

    pub fn hardware(&self) -> &Value {
        &self.hardware
    }

    pub fn into_hardware(self) -> Value {
        self.hardware
    }
}

#[derive(Serialize)]
struct Hardware<'a> {
    role: &'static str,
    #[serde(flatten)]
    inventory: Inventory<'a>,
    gpus: Vec<Gpu<'a>>,
}

/// Sample fresh inventory on a blocking worker. This has no registration,
/// database, or startup side effects.
pub async fn sample_hardware(inputs: HardwareInputs) -> Result<HardwareSample, HardwareError> {
    sample_hardware_with(inputs, online_cpus, read_sysinfo).await
}

/// Use caller-supplied sysconf and sysinfo reads on the same blocking worker
/// as the disk, GPU and temperature probes.
pub async fn sample_hardware_with(
    inputs: HardwareInputs,
    online_cpus: impl FnOnce() -> libc::c_long + Send + 'static,
    sysinfo: impl FnMut() -> io::Result<SysinfoSample> + Send + 'static,
) -> Result<HardwareSample, HardwareError> {
    tokio::task::spawn_blocking(move || sample(&inputs, online_cpus, sysinfo))
        .await
        .map_err(HardwareError::Worker)?
}

fn sample(
    inputs: &HardwareInputs,
    online_cpus: impl FnOnce() -> libc::c_long,
    sysinfo: impl FnMut() -> io::Result<SysinfoSample>,
) -> Result<HardwareSample, HardwareError> {
    let ram = sample_memory(sysinfo).map_err(HardwareError::Memory)?;

    let nvidia = run_nvidia_smi(&inputs.nvidia_smi);
    nvidia
        .check_capture()
        .map_err(HardwareError::NvidiaCapture)?;
    let nvidia = nvidia
        .parse()
        .map_err(|error| HardwareError::Gpu(GpuParseError::Nvidia(error)))?;
    let amd = run_rocm_smi(&inputs.rocm_smi);
    amd.check_capture().map_err(HardwareError::AmdCapture)?;
    let gpus = parse_amd_and_merge(nvidia, &amd).map_err(HardwareError::Gpu)?;

    if !inputs.df.is_absolute() {
        return Err(HardwareError::RelativeDfExecutable);
    }
    let scans: Vec<_> = inputs.scan_dirs.iter().map(String::as_str).collect();
    let disks = sample_disks(
        inputs.canonical.as_deref(),
        &scans,
        disk_path_exists,
        |argv| run_df(&inputs.df, argv),
    )
    .map_err(|error| HardwareError::Disk {
        path: error.path.to_owned(),
        field: error.field,
        kind: error.kind,
    })?;
    let role = if gpus.is_empty() { "cpu" } else { "gpu" };
    let hardware = serde_json::to_value(Hardware {
        role,
        inventory: Inventory {
            cpu_cores: cpu_count(online_cpus()),
            cpu_temp_c: read_cpu_temp(&inputs.sysfs_root),
            ram_total_mb: ram.total_mb,
            ram_free_mb: ram.free_mb,
            disks,
        },
        gpus,
    })
    .map_err(HardwareError::Serialize)?;
    Ok(HardwareSample { role, hardware })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inventory::{
        amd::{AmdField, AmdParseError, AmdParseErrorKind},
        linux::MemoryField,
        nvidia::{NvidiaField, NvidiaParseError, NvidiaParseErrorKind},
    };

    #[derive(serde::Deserialize)]
    struct Observation {
        case: String,
        phase: String,
        scans: Vec<String>,
        sysfs_root: PathBuf,
        gpu_commands: PathBuf,
        expected: Option<Value>,
    }

    #[tokio::test(flavor = "current_thread")]
    #[ignore = "run_inventory_source.py supplies pinned source observations and private probe inputs"]
    async fn complete_samples_match_pinned_source() {
        let observations: Vec<Observation> = serde_json::from_reader(io::stdin().lock()).unwrap();
        assert_eq!(observations.len(), 13);
        let df = std::env::current_dir().unwrap().join("bin/rust-df");
        for observation in observations {
            let executor = std::thread::current().id();
            let mut ram = [
                Ok(SysinfoSample {
                    totalram: 4097,
                    freeram: 0,
                    bufferram: 0,
                    mem_unit: 2048,
                }),
                if observation.case == "ram" {
                    Err(io::Error::other("injected sysinfo failure"))
                } else {
                    Ok(SysinfoSample {
                        totalram: 0,
                        freeram: 3073,
                        bufferram: 1023,
                        mem_unit: 1024,
                    })
                },
            ]
            .into_iter();
            let inputs = HardwareInputs {
                canonical: Some("models".into()),
                scan_dirs: observation.scans,
                df: df.clone(),
                nvidia_smi: observation.gpu_commands.join("nvidia-smi"),
                rocm_smi: observation.gpu_commands.join("rocm-smi"),
                sysfs_root: observation.sysfs_root,
            };
            let result = sample_hardware_with(
                inputs,
                || 8,
                move || {
                    assert_ne!(std::thread::current().id(), executor);
                    ram.next().expect("two separate RAM reads")
                },
            )
            .await;
            match (observation.case.as_str(), result) {
                ("mixed" | "nonzero-nvidia", Ok(sample)) => assert_eq!(
                    serde_json::json!({"role": sample.role(), "hardware": sample.hardware()}),
                    observation.expected.unwrap(),
                    "{} {}",
                    observation.phase,
                    observation.case
                ),
                (
                    "ram",
                    Err(HardwareError::Memory(InventoryError::MemoryUnavailable(
                        MemoryField::Free,
                        _,
                    ))),
                )
                | (
                    "nvidia",
                    Err(HardwareError::Gpu(GpuParseError::Nvidia(NvidiaParseError {
                        line: 2,
                        field: NvidiaField::TotalMb,
                        kind: NvidiaParseErrorKind::InvalidNumber,
                    }))),
                )
                | (
                    "amd",
                    Err(HardwareError::Gpu(GpuParseError::Amd(AmdParseError::Field {
                        field: AmdField::TotalMb,
                        kind: AmdParseErrorKind::UnsupportedValue,
                        ..
                    }))),
                )
                | (
                    "amd-stdout-limit",
                    Err(HardwareError::AmdCapture(GpuCaptureError::StdoutLimit)),
                ) => {
                    assert!(observation.expected.is_none());
                }
                (
                    "disk",
                    Err(HardwareError::Disk {
                        path,
                        field: DiskField::Total,
                        kind: DiskParseErrorKind::InvalidNumber,
                    }),
                ) => {
                    assert_eq!(path, "malformed-total");
                    assert!(observation.expected.is_none());
                }
                (case, other) => panic!("{} {case}: {other:?}", observation.phase),
            }
        }
    }
}
