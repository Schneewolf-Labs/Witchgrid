use std::{io, path::PathBuf};

use serde::Serialize;
use serde_json::Value;

use super::{
    Gpu, GpuCaptureError, GpuParseError, InventoryError, MemoryField, SysinfoSample, cpu_count,
    disk_path_exists, gpus::parse_amd_and_merge, memory_to_mib, online_cpus, read_cpu_temp,
    read_sysinfo, run_df, run_nvidia_smi, run_rocm_smi, sample_disks, sample_memory,
};
use crate::inventory::{DiskField, DiskParseErrorKind, DiskRole, Inventory, parse_disk};

/// Caller-resolved inventory paths. Command paths must be trusted and absolute,
/// including when a command is absent. The sysfs root must be trusted.
pub struct HardwareInputs {
    pub canonical: Option<String>,
    pub scan_dirs: Vec<String>,
    pub df: PathBuf,
    pub nvidia_smi: PathBuf,
    pub rocm_smi: PathBuf,
    pub sysfs_root: PathBuf,
    /// The Metal fallback's `system_profiler` (macOS only; v0.9.7 also
    /// tries it on Linux, where it is absent and yields no GPUs).
    #[cfg(target_os = "macos")]
    pub system_profiler: PathBuf,
}

#[derive(Debug)]
pub enum HardwareError {
    Worker(tokio::task::JoinError),
    Memory(InventoryError<'static>),
    NvidiaCapture(GpuCaptureError),
    AmdCapture(GpuCaptureError),
    Gpu(GpuParseError),
    RelativeDfExecutable,
    /// `system_profiler` ran but timed out, overflowed or failed to read.
    #[cfg(target_os = "macos")]
    MetalCapture(crate::command::CaptureError),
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

    let unified_ram = (ram.total_mb > 0).then_some((ram.total_mb, ram.free_mb));
    let nvidia = run_nvidia_smi(&inputs.nvidia_smi);
    nvidia
        .check_capture()
        .map_err(HardwareError::NvidiaCapture)?;
    let nvidia = nvidia
        .parse_with_unified_ram(unified_ram)
        .map_err(|error| HardwareError::Gpu(GpuParseError::Nvidia(error)))?;
    let amd = run_rocm_smi(&inputs.rocm_smi);
    amd.check_capture().map_err(HardwareError::AmdCapture)?;
    let gpus = parse_amd_and_merge(nvidia, &amd).map_err(HardwareError::Gpu)?;
    #[cfg(target_os = "macos")]
    let gpus = if gpus.is_empty() {
        let mut errors = Vec::new();
        let output = run_system_profiler(&inputs.system_profiler, &mut errors);
        if let Some(error) = errors.pop() {
            return Err(error);
        }
        crate::macos::metal_gpus(output.as_deref(), ram.total_mb, ram.free_mb)
            .into_iter()
            .map(Gpu::Metal)
            .collect()
    } else {
        gpus
    };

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

/// Every step of a production sample that failed and was degraded, in
/// collection order. v0.9.7 either reports an unavailable vendor/disk as
/// absent or (for malformed numbers and failed RAM reads) throws out of the
/// whole probe; Rust keeps registering and records why a field degraded.
#[derive(Debug)]
pub struct DegradedSample {
    pub sample: HardwareSample,
    pub errors: Vec<HardwareError>,
}

#[derive(Serialize)]
struct DegradedHardware<'a> {
    role: &'static str,
    #[serde(flatten)]
    inventory: Inventory<'a>,
    gpus: Vec<Value>,
}

/// The production probe: the same adapters and order as [`sample_hardware`]
/// (RAM, NVIDIA, AMD, disks, CPU, temperature), but a failed step never
/// fails the sample. A RAM read reports 0 MB for that field, a failed or
/// malformed GPU vendor reports no cards from that vendor (AMD numbering
/// still continues after the NVIDIA rows that did parse), and a malformed
/// `df` row skips that disk. Blocking: call it on a blocking worker.
pub fn sample_hardware_degraded(inputs: &HardwareInputs) -> DegradedSample {
    sample_degraded_with(inputs, online_cpus, read_sysinfo)
}

pub(super) fn sample_degraded_with(
    inputs: &HardwareInputs,
    online_cpus: impl FnOnce() -> libc::c_long,
    mut sysinfo: impl FnMut() -> io::Result<SysinfoSample>,
) -> DegradedSample {
    let mut errors = Vec::new();
    // Hemlock reads sysinfo separately for total and free memory.
    let total = sysinfo()
        .map_err(|err| InventoryError::MemoryUnavailable(MemoryField::Total, err))
        .and_then(|info| {
            memory_to_mib(u128::from(info.totalram), info.mem_unit)
                .ok_or(InventoryError::MemoryOutOfRange(MemoryField::Total))
        });
    let free = sysinfo()
        .map_err(|err| InventoryError::MemoryUnavailable(MemoryField::Free, err))
        .and_then(|info| {
            memory_to_mib(
                u128::from(info.freeram) + u128::from(info.bufferram),
                info.mem_unit,
            )
            .ok_or(InventoryError::MemoryOutOfRange(MemoryField::Free))
        });
    let mut mib = |result: Result<i32, InventoryError<'static>>| {
        result.unwrap_or_else(|error| {
            errors.push(HardwareError::Memory(error));
            0
        })
    };
    let (ram_total_mb, ram_free_mb) = (mib(total), mib(free));

    let unified_ram = (ram_total_mb > 0).then_some((ram_total_mb, ram_free_mb));
    let gpus = sample_gpus_degraded_with_ram(
        &inputs.nvidia_smi,
        &inputs.rocm_smi,
        unified_ram,
        &mut errors,
    );
    #[cfg(target_os = "macos")]
    let gpus = crate::macos::gpus_or_metal(gpus, ram_total_mb, ram_free_mb, || {
        run_system_profiler(&inputs.system_profiler, &mut errors)
    });

    let mut disks = Vec::new();
    if inputs.df.is_absolute() {
        let paths = inputs
            .canonical
            .as_deref()
            .map(|path| (path, DiskRole::Canonical))
            .into_iter()
            .chain(
                inputs
                    .scan_dirs
                    .iter()
                    .map(|path| (path.as_str(), DiskRole::Scan)),
            );
        for (path, role) in paths {
            if !disk_path_exists(path) {
                continue;
            }
            let output = run_df(&inputs.df, ["df", "-B1", "--", path]);
            match parse_disk(path, output.as_deref(), role) {
                Ok(Some(disk)) => disks.push(disk),
                Ok(None) => {}
                Err(error) => errors.push(HardwareError::Disk {
                    path: error.path.to_owned(),
                    field: error.field,
                    kind: error.kind,
                }),
            }
        }
    } else {
        errors.push(HardwareError::RelativeDfExecutable);
    }

    let role = if gpus.is_empty() { "cpu" } else { "gpu" };
    let hardware = serde_json::to_value(DegradedHardware {
        role,
        inventory: Inventory {
            cpu_cores: cpu_count(online_cpus()),
            cpu_temp_c: read_cpu_temp(&inputs.sysfs_root),
            ram_total_mb,
            ram_free_mb,
            disks,
        },
        gpus,
    })
    .unwrap_or_else(|error| {
        errors.push(HardwareError::Serialize(error));
        Value::Null
    });
    DegradedSample {
        sample: HardwareSample { role, hardware },
        errors,
    }
}

/// v0.9.7 `probe_gpus` on Linux (NVIDIA rows, then AMD numbered after them)
/// as JSON values, degrading each vendor independently to no cards.
pub fn sample_gpus_degraded(
    nvidia_smi: &std::path::Path,
    rocm_smi: &std::path::Path,
    errors: &mut Vec<HardwareError>,
) -> Vec<Value> {
    sample_gpus_degraded_with_ram(nvidia_smi, rocm_smi, None, errors)
}

/// Like [`sample_gpus_degraded`], substituting `unified_ram` `(total_mb, free_mb)`
/// when a unified-memory NVIDIA GPU reports `[N/A]` for VRAM.
pub fn sample_gpus_degraded_with_ram(
    nvidia_smi: &std::path::Path,
    rocm_smi: &std::path::Path,
    unified_ram: Option<(i32, i32)>,
    errors: &mut Vec<HardwareError>,
) -> Vec<Value> {
    let nvidia_output = run_nvidia_smi(nvidia_smi);
    let nvidia = match nvidia_output.check_capture() {
        Err(error) => {
            errors.push(HardwareError::NvidiaCapture(error));
            Vec::new()
        }
        Ok(()) => nvidia_output
            .parse_with_unified_ram(unified_ram)
            .unwrap_or_else(|error| {
                errors.push(HardwareError::Gpu(GpuParseError::Nvidia(error)));
                Vec::new()
            }),
    };
    let amd_output = run_rocm_smi(rocm_smi);
    let start_index = i32::try_from(nvidia.len()).expect("NVIDIA stdout is bounded to 64 KiB");
    let amd = match amd_output.check_capture() {
        Err(error) => {
            errors.push(HardwareError::AmdCapture(error));
            Vec::new()
        }
        Ok(()) => amd_output.parse(start_index).unwrap_or_else(|error| {
            errors.push(HardwareError::Gpu(GpuParseError::Amd(error)));
            Vec::new()
        }),
    };
    nvidia
        .into_iter()
        .map(Gpu::Nvidia)
        .chain(amd.into_iter().map(Gpu::Amd))
        .filter_map(|gpu| serde_json::to_value(gpu).ok())
        .collect()
}

/// `system_profiler SPDisplaysDataType` for v0.9.7 `probe_gpus_metal`,
/// bounded. `None` (no GPU) for a missing command or a nonzero exit, as in
/// v0.9.7; a timeout, overflow or read error is also `None` but recorded.
/// Invalid UTF-8 is replaced, which cannot create an "Apple " chipset.
#[cfg(target_os = "macos")]
pub fn run_system_profiler(
    system_profiler: &std::path::Path,
    errors: &mut Vec<HardwareError>,
) -> Option<String> {
    use crate::command::{CaptureError, Limits, capture};
    let limits = Limits {
        bytes: 1 << 20,
        timeout: std::time::Duration::from_secs(20),
    };
    match capture(
        system_profiler.as_os_str(),
        &["SPDisplaysDataType".as_ref()],
        limits,
    ) {
        Ok(captured) if captured.exit_code == 0 => {
            Some(String::from_utf8_lossy(&captured.stdout).into_owned())
        }
        Ok(_) | Err(CaptureError::Spawn) => None,
        Err(error) => {
            errors.push(HardwareError::MetalCapture(error));
            None
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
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

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn scratch(name: &str) -> Scratch {
        let root = std::env::temp_dir().join(format!("wg-degraded-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("bin")).unwrap();
        std::fs::create_dir_all(root.join("models")).unwrap();
        Scratch(root)
    }

    fn command(root: &std::path::Path, name: &str, body: &str) -> PathBuf {
        let path = root.join("bin").join(name);
        crate::test_exe::write_executable(&path, format!("#!/bin/sh\n{body}\n"));
        path
    }

    fn degraded_inputs(root: &std::path::Path, scans: Vec<String>) -> HardwareInputs {
        HardwareInputs {
            canonical: Some(root.join("models").to_str().unwrap().to_owned()),
            scan_dirs: scans,
            df: root.join("bin/df"),
            nvidia_smi: root.join("bin/nvidia-smi"),
            rocm_smi: root.join("bin/rocm-smi"),
            sysfs_root: root.join("sys"),
        }
    }

    fn ram() -> io::Result<SysinfoSample> {
        Ok(SysinfoSample {
            totalram: 4096,
            freeram: 1024,
            bufferram: 1024,
            mem_unit: 1048576,
        })
    }

    const AMD: &str = r#"{"card0": {"Card series": "Navi", "VRAM Total Memory (B)": "2147483648", "VRAM Total Used Memory (B)": "1073741824"}}"#;
    const DF: &str = "echo 'Filesystem 1B-blocks Used Available Use% Mounted'; echo '/dev/x 2097152 0 1048576 50% /'";

    #[test]
    fn degraded_sample_without_failures_equals_the_strict_sample() {
        let lab = scratch("clean");
        command(
            &lab.0,
            "nvidia-smi",
            "echo '0, Fake, 1000, 400, GPU-0, 1.5, 2.5, 40'",
        );
        command(&lab.0, "rocm-smi", &format!("echo '{AMD}'"));
        command(&lab.0, "df", DF);
        let inputs = degraded_inputs(&lab.0, vec![]);
        let degraded = sample_degraded_with(&inputs, || 4, ram);
        assert!(degraded.errors.is_empty(), "{:?}", degraded.errors);
        let strict = sample(&inputs, || 4, ram).unwrap();
        assert_eq!(degraded.sample.hardware(), strict.hardware());
        assert_eq!(degraded.sample.role(), "gpu");
        let gpus = degraded.sample.hardware()["gpus"].as_array().unwrap();
        assert_eq!(
            (gpus[0]["index"].as_i64(), gpus[1]["index"].as_i64()),
            (Some(0), Some(1))
        );
    }

    #[test]
    fn missing_or_failing_commands_are_absent_without_errors() {
        let lab = scratch("absent");
        command(&lab.0, "rocm-smi", "exit 3");
        command(&lab.0, "df", "exit 1");
        let degraded = sample_degraded_with(&degraded_inputs(&lab.0, vec![]), || 2, ram);
        assert!(degraded.errors.is_empty(), "{:?}", degraded.errors);
        let hardware = degraded.sample.hardware();
        assert_eq!(degraded.sample.role(), "cpu");
        assert_eq!(hardware["role"], "cpu");
        assert_eq!(hardware["gpus"], serde_json::json!([]));
        assert_eq!(hardware["disks"], serde_json::json!([]));
        assert_eq!(
            (
                hardware["ram_total_mb"].as_i64(),
                hardware["ram_free_mb"].as_i64()
            ),
            (Some(4096), Some(2048))
        );
    }

    #[test]
    fn malformed_vendor_output_drops_only_that_vendor_and_keeps_numbering() {
        let lab = scratch("garbage");
        command(&lab.0, "nvidia-smi", "echo '0, Fake, lots, 400, GPU-0'");
        command(&lab.0, "rocm-smi", &format!("echo '{AMD}'"));
        command(&lab.0, "df", DF);
        let degraded = sample_degraded_with(&degraded_inputs(&lab.0, vec![]), || 2, ram);
        assert!(matches!(
            degraded.errors.as_slice(),
            [HardwareError::Gpu(GpuParseError::Nvidia(
                NvidiaParseError {
                    field: NvidiaField::TotalMb,
                    ..
                }
            ))]
        ));
        let gpus = degraded.sample.hardware()["gpus"].as_array().unwrap();
        assert_eq!(gpus.len(), 1);
        assert_eq!(gpus[0]["uuid"], "card0");
        assert_eq!(gpus[0]["index"], 0);
        assert_eq!(degraded.sample.role(), "gpu");
        // Non-JSON rocm-smi output is no AMD cards, as in v0.9.7, not an error.
        command(&lab.0, "nvidia-smi", "exit 0");
        command(&lab.0, "rocm-smi", "echo 'not json at all'");
        let degraded = sample_degraded_with(&degraded_inputs(&lab.0, vec![]), || 2, ram);
        assert!(degraded.errors.is_empty(), "{:?}", degraded.errors);
        assert_eq!(degraded.sample.role(), "cpu");
        // A card field v0.9.7 cannot convert throws there; Rust drops AMD.
        command(
            &lab.0,
            "rocm-smi",
            r#"echo '{"card0": {"VRAM Total Memory (B)": "lots"}}'"#,
        );
        let degraded = sample_degraded_with(&degraded_inputs(&lab.0, vec![]), || 2, ram);
        assert!(matches!(
            degraded.errors.as_slice(),
            [HardwareError::Gpu(GpuParseError::Amd(_))]
        ));
        assert_eq!(degraded.sample.hardware()["gpus"], serde_json::json!([]));
    }

    #[test]
    fn malformed_disk_rows_skip_that_disk_and_ram_failures_report_zero() {
        let lab = scratch("disk-ram");
        let scan = lab.0.join("scan");
        std::fs::create_dir(&scan).unwrap();
        command(
            &lab.0,
            "df",
            &format!(
                "echo 'Filesystem 1B-blocks Used Available Use% Mounted'\n\
                 if [ \"$3\" = '{}' ]; then echo '/dev/x bad 0 1 1% /'; else echo '/dev/x 2097152 0 1048576 50% /'; fi",
                scan.display()
            ),
        );
        let inputs = degraded_inputs(
            &lab.0,
            vec![scan.to_str().unwrap().into(), "missing-scan".into()],
        );
        let mut reads = [
            Err(io::Error::other("injected total failure")),
            Ok(SysinfoSample {
                totalram: 0,
                freeram: 3,
                bufferram: 1,
                mem_unit: 1048576,
            }),
        ]
        .into_iter();
        let degraded = sample_degraded_with(&inputs, || 0, move || reads.next().unwrap());
        assert!(
            matches!(
                degraded.errors.as_slice(),
                [
                    HardwareError::Memory(InventoryError::MemoryUnavailable(MemoryField::Total, _)),
                    HardwareError::Disk {
                        field: DiskField::Total,
                        kind: DiskParseErrorKind::InvalidNumber,
                        ..
                    },
                ]
            ),
            "{:?}",
            degraded.errors
        );
        let hardware = degraded.sample.hardware();
        assert_eq!(
            (
                hardware["ram_total_mb"].as_i64(),
                hardware["ram_free_mb"].as_i64()
            ),
            (Some(0), Some(4))
        );
        assert_eq!(hardware["cpu_cores"], 1);
        let disks = hardware["disks"].as_array().unwrap();
        assert_eq!(disks.len(), 1);
        assert_eq!(disks[0]["role"], "canonical");
        // The strict sample refuses the same inputs outright.
        let mut reads = [ram(), ram()].into_iter();
        assert!(matches!(
            sample(&inputs, || 0, move || reads.next().unwrap()),
            Err(HardwareError::Disk { .. })
        ));
    }
}
