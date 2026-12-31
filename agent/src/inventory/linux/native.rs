//! Production wiring of the Linux inventory adapters: native roots, PATH
//! lookup of the probe commands, the procfs process table and one complete
//! registration probe (hardware, unmanaged processes, compute apps).

use std::{
    collections::HashMap,
    ffi::OsString,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use serde_json::Value;

use super::{
    DegradedSample, HardwareError, HardwareInputs, acquire_unmanaged_inventory_degraded,
    run_nvidia_compute_apps, sample_gpus_degraded_with_ram, sample_hardware_degraded,
};
use crate::inventory::{compute_apps::ComputeApp, service_pids::ProcessTableEntry};

/// Where native collection looks. Production is always [`NativeRoots::production`]
/// (`/proc`, `/sys` and the agent's own `PATH`); nothing in the environment
/// or the database can move the roots. [`NativeRoots::with_roots`] exists for
/// tests that need a synthetic procfs/sysfs tree.
#[derive(Clone, Debug)]
pub struct NativeRoots {
    proc_root: PathBuf,
    sysfs_root: PathBuf,
    search_path: Option<OsString>,
}

impl NativeRoots {
    pub fn production() -> Self {
        Self::with_roots("/proc", "/sys", std::env::var_os("PATH"))
    }

    /// Test hook: synthetic roots and an explicit command search path.
    pub fn with_roots(
        proc_root: impl Into<PathBuf>,
        sysfs_root: impl Into<PathBuf>,
        search_path: Option<OsString>,
    ) -> Self {
        Self {
            proc_root: proc_root.into(),
            sysfs_root: sysfs_root.into(),
            search_path,
        }
    }

    pub fn proc_root(&self) -> &Path {
        &self.proc_root
    }

    /// v0.9.7 runs every probe as a bare name through the agent's `PATH`
    /// (`exec_argv(["nvidia-smi", …])`). Resolve the first absolute `PATH`
    /// entry holding an executable regular file of that name. Relative and
    /// empty entries are skipped (execvp would search the working directory).
    /// An unresolved command maps to `/`, which every exec refuses, so the
    /// adapters report it as unavailable exactly like a missing binary.
    pub fn command(&self, name: &str) -> PathBuf {
        let Some(search) = &self.search_path else {
            return PathBuf::from("/");
        };
        std::env::split_paths(search)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(name))
            .find(|candidate| {
                fs::metadata(candidate)
                    .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
            })
            .unwrap_or_else(|| PathBuf::from("/"))
    }

    pub fn hardware_inputs(
        &self,
        canonical: Option<String>,
        scan_dirs: Vec<String>,
    ) -> HardwareInputs {
        HardwareInputs {
            canonical,
            scan_dirs,
            df: self.command("df"),
            nvidia_smi: self.command("nvidia-smi"),
            rocm_smi: self.command("rocm-smi"),
            sysfs_root: self.sysfs_root.clone(),
            #[cfg(target_os = "macos")]
            system_profiler: self.command("system_profiler"),
        }
    }
}

/// v0.9.7 `proc_table`: `pid → {ppid, pgrp}` from every numeric
/// `<root>/<pid>/stat`, splitting after the last `)`. Unreadable or
/// malformed entries are skipped, as the source's per-entry `try` does.
pub fn read_proc_table(proc_root: &Path) -> HashMap<String, ProcessTableEntry> {
    let mut table = HashMap::new();
    let Ok(entries) = fs::read_dir(proc_root) else {
        return table;
    };
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !name.starts_with(|c: char| c.is_ascii_digit()) {
            continue;
        }
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        if let Some(parsed) = parse_stat(&stat) {
            table.insert(name, parsed);
        }
    }
    table
}

fn parse_stat(stat: &str) -> Option<ProcessTableEntry> {
    let close = stat.rfind(')')?;
    let fields: Vec<&str> = stat.get(close + 2..)?.split(' ').collect();
    if fields.len() <= 2 {
        return None;
    }
    Some(ProcessTableEntry {
        ppid: fields[1].parse().ok()?,
        pgrp: fields[2].parse().ok()?,
    })
}

/// v0.9.7 `group_member_pids(pgid)`: every PID whose process group is `pgid`.
pub fn group_member_pids(table: &HashMap<String, ProcessTableEntry>, pgid: i32) -> Vec<i32> {
    if pgid <= 1 {
        return Vec::new();
    }
    table
        .iter()
        .filter(|(_, entry)| entry.pgrp == pgid)
        .filter_map(|(pid, _)| pid.parse().ok())
        .collect()
}

/// Everything a registration needs from the host, collected without the
/// supervisor: the hardware object, the unmanaged GPU processes and the
/// compute apps `measure_services` attributes.
pub struct InventoryProbe {
    pub hardware: DegradedSample,
    pub unmanaged: Value,
    /// Err: the compute-app query failed; v0.9.7 then reports an empty
    /// measurement (`measure_vram`'s catch).
    pub apps: Result<Vec<ComputeApp>, String>,
    /// Non-fatal degradations other than hardware errors.
    pub degraded: Vec<String>,
}

impl InventoryProbe {
    pub fn gpus(&self) -> &[Value] {
        self.hardware.sample.hardware()["gpus"]
            .as_array()
            .map_or(&[], Vec::as_slice)
    }

    pub fn hardware_errors(&self) -> &[HardwareError] {
        &self.hardware.errors
    }
}

/// `(uuid, index)` per GPU for the compute-app and unmanaged queries, with a
/// `None` slot for a GPU without a string UUID (`g?.uuid != null`).
pub fn gpu_uuids(gpus: &[Value]) -> Vec<Option<(&str, i32)>> {
    gpus.iter()
        .map(|gpu| {
            let uuid = gpu["uuid"].as_str()?;
            let index = i32::try_from(gpu["index"].as_i64()?).ok()?;
            Some((uuid, index))
        })
        .collect()
}

/// The registration probe in v0.9.7 order: `probe(...)`, then
/// `probe_unmanaged_procs(hw.gpus, known_pids)`, then the compute apps of
/// `measure_vram`. Blocking: run it on a blocking worker.
pub fn probe_inventory(
    roots: &NativeRoots,
    inputs: &HardwareInputs,
    known_pids: &[i32],
) -> InventoryProbe {
    let hardware = sample_hardware_degraded(inputs);
    let mut degraded = Vec::new();
    let gpus: &[Value] = hardware.sample.hardware()["gpus"]
        .as_array()
        .map_or(&[], Vec::as_slice);
    let uuids = gpu_uuids(gpus);
    let nvidia = &inputs.nvidia_smi;
    let unmanaged = match acquire_unmanaged_inventory_degraded(
        nvidia,
        &roots.command("ss"),
        &roots.command("stat"),
        &uuids,
        known_pids,
        &roots.proc_root,
        &mut degraded,
    ) {
        Ok(batch) => match batch.parse() {
            Ok(rows) => serde_json::to_value(rows).unwrap_or_else(|_| Value::Array(Vec::new())),
            Err(error) => {
                degraded.push(format!("unmanaged processes: {error:?}"));
                Value::Array(Vec::new())
            }
        },
        Err(error) => {
            degraded.push(format!("unmanaged processes: {error:?}"));
            Value::Array(Vec::new())
        }
    };
    let apps = compute_apps(nvidia, &uuids);
    InventoryProbe {
        hardware,
        unmanaged,
        apps,
        degraded,
    }
}

/// v0.9.7 `probe_compute_apps(gpus)` (no rows without GPUs or a working
/// `nvidia-smi`). A capture or conversion failure is an error.
pub fn compute_apps(
    nvidia_smi: &Path,
    uuids: &[Option<(&str, i32)>],
) -> Result<Vec<ComputeApp>, String> {
    run_nvidia_compute_apps(nvidia_smi, uuids).map_err(|error| format!("{error:?}"))
}

/// `GET /vram`'s inputs: v0.9.7 `probe_gpu_list()` and the compute apps.
/// On Linux there is no Metal fallback, so its RAM reads are skipped.
pub fn probe_vram(
    roots: &NativeRoots,
) -> (
    Vec<Value>,
    Result<Vec<ComputeApp>, String>,
    Vec<HardwareError>,
) {
    let mut errors = Vec::new();
    let nvidia = roots.command("nvidia-smi");
    let unified_ram = super::sample_memory(super::read_sysinfo)
        .ok()
        .filter(|m| m.total_mb > 0)
        .map(|m| (m.total_mb, m.free_mb));
    let gpus = sample_gpus_degraded_with_ram(
        &nvidia,
        &roots.command("rocm-smi"),
        unified_ram,
        &mut errors,
    );
    // v0.9.7 `probe_gpu_list` reads RAM first for the Metal budget.
    #[cfg(target_os = "macos")]
    let gpus = {
        let mib = |bytes: Option<libc::c_ulong>| {
            bytes
                .and_then(|bytes| i64::try_from(bytes).ok())
                .and_then(crate::inventory::bytes_to_mib)
                .unwrap_or(0)
        };
        let total = mib(super::read_sysinfo().ok().map(|info| info.totalram));
        let free = mib(super::read_sysinfo().ok().map(|info| info.freeram));
        let system_profiler = roots.command("system_profiler");
        crate::macos::gpus_or_metal(gpus, total, free, || {
            super::hardware::run_system_profiler(&system_profiler, &mut errors)
        })
    };
    let apps = compute_apps(&nvidia, &gpu_uuids(&gpus));
    (gpus, apps, errors)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn dir(name: &str) -> Dir {
        let path = std::env::temp_dir().join(format!("wg-native-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Dir(path)
    }

    #[test]
    fn stat_lines_split_after_the_last_paren() {
        let entry = parse_stat("42 (a) b) (c) S 7 42 42 0").unwrap();
        assert_eq!((entry.ppid, entry.pgrp), (7, 42));
        assert!(parse_stat("42 (x) S 7").is_none());
        assert!(parse_stat("42 (x) S x 42").is_none());
        assert!(parse_stat("no paren").is_none());
    }

    #[test]
    fn proc_table_reads_numeric_entries_and_groups() {
        let root = dir("proc");
        for (pid, stat) in [
            ("10", "10 (leader) S 1 10 10"),
            ("11", "11 (worker x) S 10 10 10"),
            ("12", "12 (other) S 1 12 12"),
            ("13", "garbage"),
            ("self", "99 (self) S 1 99 99"),
        ] {
            fs::create_dir(root.0.join(pid)).unwrap();
            fs::write(root.0.join(pid).join("stat"), stat).unwrap();
        }
        fs::create_dir(root.0.join("14")).unwrap(); // no stat: skipped
        let table = read_proc_table(&root.0);
        let mut keys: Vec<_> = table.keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["10", "11", "12"]);
        let mut members = group_member_pids(&table, 10);
        members.sort();
        assert_eq!(members, [10, 11]);
        assert!(group_member_pids(&table, 1).is_empty());
        assert!(read_proc_table(&root.0.join("missing")).is_empty());
    }

    #[test]
    fn commands_resolve_through_absolute_path_entries_only() {
        let base = dir("path");
        let (first, second) = (base.0.join("first"), base.0.join("second"));
        fs::create_dir(&first).unwrap();
        fs::create_dir(&second).unwrap();
        // Not executable in the first entry, executable in the second.
        fs::write(first.join("nvidia-smi"), "#!/bin/sh\n").unwrap();
        crate::test_exe::write_executable(second.join("nvidia-smi"), "#!/bin/sh\n");
        fs::create_dir(second.join("rocm-smi")).unwrap(); // a directory is not a command
        let search = std::env::join_paths([
            "relative",
            "",
            first.to_str().unwrap(),
            second.to_str().unwrap(),
        ])
        .unwrap();
        let roots = NativeRoots::with_roots("/proc", "/sys", Some(search));
        assert_eq!(roots.command("nvidia-smi"), second.join("nvidia-smi"));
        assert_eq!(roots.command("rocm-smi"), PathBuf::from("/"));
        assert_eq!(roots.command("df"), PathBuf::from("/"));
        let unset = NativeRoots::with_roots("/proc", "/sys", None);
        assert_eq!(unset.command("df"), PathBuf::from("/"));
        let production = NativeRoots::production();
        assert_eq!(production.proc_root(), Path::new("/proc"));
        assert_eq!(production.sysfs_root, Path::new("/sys"));
    }

    #[test]
    fn unresolved_commands_degrade_to_an_empty_cpu_sample() {
        let models = dir("models");
        let roots =
            NativeRoots::with_roots("/proc", models.0.join("no-sys"), Some(OsString::new()));
        let inputs = roots.hardware_inputs(Some(models.0.to_str().unwrap().to_owned()), vec![]);
        let probe = probe_inventory(&roots, &inputs, &[]);
        assert_eq!(probe.hardware.sample.role(), "cpu");
        let hardware = probe.hardware.sample.hardware();
        assert_eq!(hardware["gpus"], serde_json::json!([]));
        // No df on PATH: the canonical directory exists but reports no disk.
        assert_eq!(hardware["disks"], serde_json::json!([]));
        assert_eq!(hardware["cpu_temp_c"], Value::Null);
        assert!(hardware["ram_total_mb"].as_i64().unwrap() > 0);
        assert_eq!(probe.unmanaged, serde_json::json!([]));
        assert_eq!(probe.apps, Ok(vec![]));
        assert!(
            probe.hardware_errors().is_empty(),
            "{:?}",
            probe.hardware_errors()
        );
    }

    #[test]
    fn gpu_uuid_slots_keep_one_entry_per_gpu() {
        let gpus = vec![
            serde_json::json!({"index": 0, "uuid": "GPU-a"}),
            serde_json::json!({"index": 1}),
            serde_json::json!({"index": 2, "uuid": "card0"}),
        ];
        assert_eq!(
            gpu_uuids(&gpus),
            [Some(("GPU-a", 0)), None, Some(("card0", 2))]
        );
    }
}
