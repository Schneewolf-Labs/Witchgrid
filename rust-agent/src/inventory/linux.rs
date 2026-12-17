//! Standalone Linux inventory collection and bounded command execution.

mod amd;
mod cpu_temp;
mod df;
mod gpu_command;
mod gpus;
mod nvidia;

pub use amd::{AmdCommandOutput, run_rocm_smi};
pub use cpu_temp::read_cpu_temp;
pub use df::run_df;
pub use gpus::{Gpu, GpuCommandOutput, GpuParseError, run_gpu_commands};
pub use nvidia::{NvidiaCommandOutput, run_nvidia_smi};

use std::{fs, io, mem::MaybeUninit, os::fd::AsRawFd};

use super::{DiskParseError, DiskRole, Inventory, bytes_to_mib, parse_cpu_temp, parse_disk};

fn nonblocking_stdout_pipe() -> io::Result<(io::PipeReader, io::PipeWriter)> {
    let (reader, writer) = io::pipe()?;
    // SAFETY: reader owns the fresh descriptor. Only the read end becomes nonblocking.
    if unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok((reader, writer))
}

/// The Linux sysinfo counters used by the Hemlock runtime.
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
        |path| fs::metadata(path).is_ok(),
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
    mut sysinfo: impl FnMut() -> io::Result<SysinfoSample>,
    mut exists: impl FnMut(&str) -> bool,
    mut run_df: impl FnMut([&str; 4]) -> Option<String>,
    cpu_temp_output: Option<&str>,
) -> Result<Inventory<'a>, InventoryError<'a>> {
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
        if let Some(disk) =
            parse_disk(path, output.as_deref(), role).map_err(InventoryError::Disk)?
        {
            disks.push(disk);
        }
    }

    Ok(Inventory {
        cpu_cores: online_cpus().max(1) as i32,
        cpu_temp_c: cpu_temp_output.and_then(parse_cpu_temp),
        ram_total_mb,
        ram_free_mb,
        disks,
    })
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

fn read_sysinfo() -> io::Result<SysinfoSample> {
    let mut info = MaybeUninit::<libc::sysinfo>::zeroed();
    // SAFETY: info provides aligned, writable storage for a libc::sysinfo.
    if unsafe { libc::sysinfo(info.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: sysinfo succeeded, so the kernel populated the fields we read.
    let info = unsafe { info.assume_init() };
    Ok(SysinfoSample {
        totalram: info.totalram,
        freeram: info.freeram,
        bufferram: info.bufferram,
        mem_unit: info.mem_unit,
    })
}
