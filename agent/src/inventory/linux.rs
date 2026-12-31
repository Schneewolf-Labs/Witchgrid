//! Standalone Linux inventory collection and bounded command execution.

mod acquisition;
mod amd;
mod cmdline;
mod config;
mod cpu_temp;
mod df;
mod gpu_command;
mod gpus;
mod hardware;
mod metadata;
mod native;
mod nvidia;
mod owner;
mod ports;
mod unmanaged_batch;

pub use acquisition::{
    InventoryAcquisitionError, acquire_unmanaged_inventory, acquire_unmanaged_inventory_degraded,
    acquire_unmanaged_inventory_from_proc_root,
};
pub use amd::{AmdCommandOutput, run_rocm_smi};
pub use cmdline::{CmdlineReadError, MAX_CMDLINE_BYTES, read_cmdline};
pub use config::{HardwareConfig, model_dirs_from_env, split_paths};
pub use cpu_temp::read_cpu_temp;
pub use df::run_df;
pub use gpu_command::GpuCaptureError;
pub use gpus::{Gpu, GpuCommandOutput, GpuParseError, run_gpu_commands};
pub use hardware::{
    DegradedSample, HardwareError, HardwareInputs, HardwareSample, sample_gpus_degraded,
    sample_gpus_degraded_with_ram, sample_hardware, sample_hardware_degraded, sample_hardware_with,
};
pub use metadata::{ProcessMetadataError, read_process_metadata};
pub use native::{
    InventoryProbe, NativeRoots, compute_apps, gpu_uuids, group_member_pids, probe_inventory,
    probe_vram, read_proc_table,
};
pub use nvidia::{
    ComputeAppsError, NvidiaCommandOutput, UnmanagedCommandOutput, run_nvidia_compute_apps,
    run_nvidia_smi, run_nvidia_unmanaged_procs,
};
pub use owner::run_owner_query;
pub use ports::{ListeningPortsError, run_listening_ports};
pub use unmanaged_batch::{
    ProcessMetadataInput, UnmanagedBatch, UnmanagedBatchError, read_unmanaged_batch,
};

use std::{fs, io, os::fd::AsRawFd, path::Path};

use super::{
    Disk, DiskParseError, DiskRole, Inventory, Memory, bytes_to_mib, parse_cpu_temp, parse_disk,
};

fn nonblocking_stdout_pipe() -> io::Result<(io::PipeReader, io::PipeWriter)> {
    let (reader, writer) = io::pipe()?;
    // SAFETY: reader owns the fresh descriptor. Only the read end becomes nonblocking.
    if unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok((reader, writer))
}

/// The RAM counters the Hemlock runtime reads: Linux `sysinfo(2)`. On
/// macOS [`read_sysinfo`] fills the same shape from the runtime's sources
/// there (`hw.memsize` total, `host_statistics64` free + inactive pages,
/// with `mem_unit` 1 and no buffers).
#[derive(Clone, Copy)]
pub struct SysinfoSample {
    pub totalram: libc::c_ulong,
    pub freeram: libc::c_ulong,
    pub bufferram: libc::c_ulong,
    pub mem_unit: libc::c_uint,
}

#[derive(Debug, PartialEq, Eq)]
pub enum MemoryField {
    Total,
    Free,
}

#[derive(Debug)]
pub enum InventoryError<'a> {
    MemoryUnavailable(MemoryField, io::Error),
    MemoryOutOfRange(MemoryField),
    Disk(DiskParseError<'a>),
}

/// Sample Linux CPU count, RAM and the supplied disk paths using a trusted
/// absolute GNU df executable. No temperature or GPU devices are queried.
pub fn sample_cpu_ram_disks<'a>(
    canonical: Option<&'a str>,
    extras: &[&'a str],
    df_executable: &Path,
) -> Result<Inventory<'a>, InventoryError<'a>> {
    sample_with(canonical, extras, df_executable, online_cpus, read_sysinfo)
}

fn sample_with<'a>(
    canonical: Option<&'a str>,
    extras: &[&'a str],
    df_executable: &Path,
    online_cpus: impl FnOnce() -> libc::c_long,
    sysinfo: impl FnMut() -> io::Result<SysinfoSample>,
) -> Result<Inventory<'a>, InventoryError<'a>> {
    collect_with(
        canonical,
        extras,
        online_cpus,
        sysinfo,
        disk_path_exists,
        |argv| run_df(df_executable, argv),
        None,
    )
}

fn disk_path_exists(path: &str) -> bool {
    fs::metadata(path).is_ok()
}

/// Read Linux CPU/RAM and check path existence using stat semantics.
/// The runner receives literal argv and returns stdout only on success.
pub fn collect<'a>(
    canonical: Option<&'a str>,
    extras: &[&'a str],
    run_df: impl FnMut([&str; 4]) -> Option<String>,
) -> Result<Inventory<'a>, InventoryError<'a>> {
    collect_with(
        canonical,
        extras,
        online_cpus,
        read_sysinfo,
        disk_path_exists,
        run_df,
        None,
    )
}

/// Collect with injected sysconf, sysinfo, existence and command samples.
/// Temperature output is optional successful sensor stdout. This adapter does
/// not read thermal devices.
pub fn collect_with<'a>(
    canonical: Option<&'a str>,
    extras: &[&'a str],
    online_cpus: impl FnOnce() -> libc::c_long,
    sysinfo: impl FnMut() -> io::Result<SysinfoSample>,
    exists: impl FnMut(&str) -> bool,
    run_df: impl FnMut([&str; 4]) -> Option<String>,
    cpu_temp_output: Option<&str>,
) -> Result<Inventory<'a>, InventoryError<'a>> {
    let ram = sample_memory(sysinfo)?;
    let disks = sample_disks(canonical, extras, exists, run_df).map_err(InventoryError::Disk)?;
    Ok(Inventory {
        cpu_cores: cpu_count(online_cpus()),
        cpu_temp_c: cpu_temp_output.and_then(parse_cpu_temp),
        ram_total_mb: ram.total_mb,
        ram_free_mb: ram.free_mb,
        disks,
    })
}

fn sample_memory<'a>(
    mut sysinfo: impl FnMut() -> io::Result<SysinfoSample>,
) -> Result<Memory, InventoryError<'a>> {
    // Hemlock reads sysinfo separately for total and free memory.
    let total =
        sysinfo().map_err(|err| InventoryError::MemoryUnavailable(MemoryField::Total, err))?;
    let free =
        sysinfo().map_err(|err| InventoryError::MemoryUnavailable(MemoryField::Free, err))?;
    let ram_total_mb = memory_to_mib(u128::from(total.totalram), total.mem_unit)
        .ok_or(InventoryError::MemoryOutOfRange(MemoryField::Total))?;
    let ram_free_mb = memory_to_mib(
        u128::from(free.freeram) + u128::from(free.bufferram),
        free.mem_unit,
    )
    .ok_or(InventoryError::MemoryOutOfRange(MemoryField::Free))?;
    Ok(Memory {
        total_mb: ram_total_mb,
        free_mb: ram_free_mb,
    })
}

fn sample_disks<'a>(
    canonical: Option<&'a str>,
    extras: &[&'a str],
    mut exists: impl FnMut(&str) -> bool,
    mut run_df: impl FnMut([&str; 4]) -> Option<String>,
) -> Result<Vec<Disk<'a>>, DiskParseError<'a>> {
    let mut disks = Vec::new();
    let paths = canonical
        .into_iter()
        .map(|path| (path, DiskRole::Canonical))
        .chain(extras.iter().map(|&path| (path, DiskRole::Scan)));
    for (path, role) in paths {
        if !exists(path) {
            continue;
        }
        let output = run_df(["df", "-B1", "--", path]);
        if let Some(disk) = parse_disk(path, output.as_deref(), role)? {
            disks.push(disk);
        }
    }

    Ok(disks)
}

fn cpu_count(cpus: libc::c_long) -> i32 {
    cpus.max(1) as i32
}

fn memory_to_mib(units: u128, mem_unit: libc::c_uint) -> Option<i32> {
    // Two unsigned-long counters times an unsigned-int unit fit in u128.
    i64::try_from(units * u128::from(mem_unit))
        .ok()
        .and_then(bytes_to_mib)
}

fn online_cpus() -> libc::c_long {
    // SAFETY: _SC_NPROCESSORS_ONLN is a valid selector and sysconf takes no pointers.
    unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) }
}

#[cfg(target_os = "linux")]
fn parse_proc_memavailable_kib(meminfo: &str) -> Option<u64> {
    for line in meminfo.lines() {
        let Some(rest) = line.strip_prefix("MemAvailable:") else {
            continue;
        };
        let mut fields = rest.split_whitespace();
        let value = fields.next()?.parse::<u64>().ok()?;
        if fields.next() == Some("kB") && fields.next().is_none() {
            return Some(value);
        }
        return None;
    }
    None
}

#[cfg(target_os = "linux")]
fn apply_memavailable_kib(raw: SysinfoSample, avail_kib: Option<u64>) -> SysinfoSample {
    let Some(avail_kib) = avail_kib else {
        return raw;
    };
    let total_kib = (u128::from(raw.totalram) * u128::from(raw.mem_unit)) / 1024;
    let Ok(totalram) = libc::c_ulong::try_from(total_kib) else {
        return raw;
    };
    let Ok(freeram) = libc::c_ulong::try_from(u128::from(avail_kib)) else {
        return raw;
    };
    SysinfoSample {
        totalram,
        freeram,
        bufferram: 0,
        mem_unit: 1024,
    }
}

#[cfg(target_os = "linux")]
fn read_sysinfo() -> io::Result<SysinfoSample> {
    let mut info = std::mem::MaybeUninit::<libc::sysinfo>::zeroed();
    // SAFETY: info provides aligned, writable storage for a libc::sysinfo.
    if unsafe { libc::sysinfo(info.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: sysinfo succeeded, so the kernel populated the fields we read.
    let info = unsafe { info.assume_init() };
    let raw = SysinfoSample {
        totalram: info.totalram,
        freeram: info.freeram,
        bufferram: info.bufferram,
        mem_unit: info.mem_unit,
    };
    // Prefer Linux's kernel MemAvailable (which counts reclaimable page cache)
    // over sysinfo's freeram + bufferram so CPU placement sees actual usable RAM.
    let avail_kib = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|text| parse_proc_memavailable_kib(&text));
    Ok(apply_memavailable_kib(raw, avail_kib))
}

/// Hemlock 2.16.0 `total_memory()`/`free_memory()` on macOS. A failed
/// `hw.memsize` read is an error (Hemlock exits the process); a failed
/// `host_statistics64` falls back to a tenth of `hw.memsize` as Hemlock does.
#[cfg(target_os = "macos")]
fn read_sysinfo() -> io::Result<SysinfoSample> {
    let memsize = macos_native::memsize()?;
    let free = crate::macos::free_memory_bytes(memsize, macos_native::vm_sample().ok())
        .ok_or_else(|| io::Error::other("free memory out of range"))?;
    let unsigned = |bytes: i64| {
        libc::c_ulong::try_from(bytes).map_err(|_| io::Error::other("negative memory size"))
    };
    Ok(SysinfoSample {
        totalram: unsigned(memsize)?,
        freeram: unsigned(free)?,
        bufferram: 0,
        mem_unit: 1,
    })
}

#[cfg(target_os = "macos")]
mod macos_native {
    use std::{io, mem::MaybeUninit};

    use crate::macos::VmSample;

    // <mach/mach_init.h>, <mach/mach_host.h> and <mach/mach_port.h>. libc
    // deprecates its bindings of the first two in favour of the mach2 crate;
    // these four signatures do not warrant a new dependency.
    unsafe extern "C" {
        static mach_task_self_: libc::mach_port_t;
        fn mach_host_self() -> libc::mach_port_t;
        fn host_page_size(
            host: libc::mach_port_t,
            out: *mut libc::vm_size_t,
        ) -> libc::kern_return_t;
        fn mach_port_deallocate(
            task: libc::mach_port_t,
            name: libc::mach_port_t,
        ) -> libc::kern_return_t;
    }

    /// `sysctl({CTL_HW, HW_MEMSIZE})`.
    pub(super) fn memsize() -> io::Result<i64> {
        let mut mib = [libc::CTL_HW, libc::HW_MEMSIZE];
        let mut value: i64 = 0;
        let mut len = std::mem::size_of::<i64>();
        // SAFETY: mib names a two-level integer sysctl; value/len describe
        // writable i64 storage and no new value is supplied.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                2,
                (&raw mut value).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        if len != std::mem::size_of::<i64>() {
            return Err(io::Error::other("unexpected hw.memsize size"));
        }
        Ok(value)
    }

    /// `host_page_size` + `host_statistics64(HOST_VM_INFO64)`.
    pub(super) fn vm_sample() -> io::Result<VmSample> {
        // SAFETY: mach_host_self has no preconditions; it returns a send
        // right that is released below.
        let host = unsafe { mach_host_self() };
        let result = sample(host);
        // SAFETY: mach_task_self_ is initialised by libSystem before main;
        // host is the send right returned above, owned by this task.
        unsafe { mach_port_deallocate(mach_task_self_, host) };
        result
    }

    fn sample(host: libc::mach_port_t) -> io::Result<VmSample> {
        let mut page_size: libc::vm_size_t = 0;
        // SAFETY: page_size is writable storage for one vm_size_t.
        if unsafe { host_page_size(host, &mut page_size) } != libc::KERN_SUCCESS {
            return Err(io::Error::other("host_page_size failed"));
        }
        let mut stats = MaybeUninit::<libc::vm_statistics64>::zeroed();
        let mut count = libc::HOST_VM_INFO64_COUNT;
        // SAFETY: stats is zeroed storage of HOST_VM_INFO64_COUNT integers,
        // the size count declares, for the HOST_VM_INFO64 flavor.
        let rc = unsafe {
            libc::host_statistics64(
                host,
                libc::HOST_VM_INFO64,
                stats.as_mut_ptr().cast(),
                &mut count,
            )
        };
        if rc != libc::KERN_SUCCESS {
            return Err(io::Error::other("host_statistics64 failed"));
        }
        // SAFETY: the call succeeded and filled the structure (it was zeroed).
        let stats = unsafe { stats.assume_init() };
        Ok(VmSample {
            free_count: stats.free_count,
            inactive_count: stats.inactive_count,
            page_size: page_size as u64,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[derive(serde::Deserialize)]
    struct Sample {
        cpu: libc::c_long,
        scans: Vec<String>,
        expected: Value,
    }

    #[test]
    #[ignore = "run_inventory_source.py supplies the pinned source observations and private df"]
    fn cpu_ram_disk_samples_match_pinned_source() {
        let samples: Vec<Sample> = serde_json::from_reader(io::stdin().lock()).unwrap();
        assert_eq!(samples.len(), 2, "boot and a fresh heartbeat");
        let df = std::env::current_dir().unwrap().join("bin/rust-df");
        for sample in samples {
            let mut ram = [
                SysinfoSample {
                    totalram: 4097,
                    freeram: 0,
                    bufferram: 0,
                    mem_unit: 2048,
                },
                SysinfoSample {
                    totalram: 0,
                    freeram: 3073,
                    bufferram: 1023,
                    mem_unit: 1024,
                },
            ]
            .into_iter();
            let scans: Vec<_> = sample.scans.iter().map(String::as_str).collect();
            let inventory = sample_with(
                Some("models"),
                &scans,
                &df,
                || sample.cpu,
                || Ok(ram.next().expect("two separate RAM reads")),
            )
            .unwrap();
            assert!(ram.next().is_none());
            assert_eq!(serde_json::to_value(inventory).unwrap(), sample.expected);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn memavailable_overrides_sysinfo_free_ram_when_present() {
        let meminfo = "MemTotal:       65721196 kB\nMemFree:         1965044 kB\nMemAvailable:   48058292 kB\nBuffers:          211396 kB\n";
        assert_eq!(parse_proc_memavailable_kib(meminfo), Some(48_058_292));
        assert_eq!(
            parse_proc_memavailable_kib("MemTotal: 1024 kB\nMemFree: 512 kB\n"),
            None
        );

        let raw = SysinfoSample {
            totalram: 65_721_196 * 1024,
            freeram: 1_965_044 * 1024,
            bufferram: 211_396 * 1024,
            mem_unit: 1,
        };
        let adjusted = apply_memavailable_kib(raw, parse_proc_memavailable_kib(meminfo));
        let mem = sample_memory(|| Ok(adjusted)).unwrap();
        assert_eq!(mem.total_mb, 64_180);
        assert_eq!(mem.free_mb, 46_931);

        let fallback = apply_memavailable_kib(raw, None);
        let mem = sample_memory(|| Ok(fallback)).unwrap();
        assert_eq!(mem.free_mb, 2_125);
    }
}
