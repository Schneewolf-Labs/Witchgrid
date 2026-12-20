//! Standalone parsers and collection helpers for v0.9.7 hardware fields.

pub mod amd;
pub mod app_claims;
pub mod attributed_compose;
pub mod binary_compose;
pub mod binary_lingering;
pub mod cmdline;
pub mod compute_apps;
pub mod gpu_accum;
pub mod gpu_compose;
pub mod gpu_projection;
pub mod gpu_residual;
pub mod lingering;
pub mod lingering_compose;
/// Native inventory collection. The name is historical: on macOS it hosts
/// the same bounded command adapters (whose `/proc`/`ss`/`stat` probes
/// come back empty exactly as v0.9.7's do there) plus the macOS memory and
/// Metal adapters; Linux-only syscalls inside are gated.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod linux;
pub mod listing_storage;
pub mod main_sql;
pub mod measured_compose;
pub mod measurement;
pub mod member_capacity;
pub mod members;
pub mod membership_compose;
pub mod nvidia;
pub mod ports;
pub mod projection_compose;
pub mod row_binary;
pub mod row_projection;
pub mod service_pids;
pub mod shared_member;
pub mod shared_server;
pub mod unmanaged;
pub mod vram_storage;
pub mod vram_total;

use std::num::IntErrorKind;

use serde::Serialize;

const MIB: i64 = 1_048_576;

#[derive(Serialize)]
pub struct Inventory<'a> {
    pub cpu_cores: i32,
    pub cpu_temp_c: Option<i32>,
    pub ram_total_mb: i32,
    pub ram_free_mb: i32,
    pub disks: Vec<Disk<'a>>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Memory {
    pub total_mb: i32,
    pub free_mb: i32,
}

#[derive(Debug, Serialize)]
pub struct Disk<'a> {
    path: &'a str,
    role: DiskRole,
    total_mb: i32,
    free_mb: i32,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum DiskRole {
    Canonical,
    Scan,
}

pub struct DiskInput<'a> {
    pub path: &'a str,
    /// Successful `df -B1` stdout. Missing paths and failed commands supply None.
    pub output: Option<&'a str>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct DiskParseError<'a> {
    pub path: &'a str,
    pub field: DiskField,
    pub kind: DiskParseErrorKind,
}

#[derive(Debug, PartialEq, Eq)]
pub enum DiskField {
    Total,
    Free,
}

#[derive(Debug, PartialEq, Eq)]
pub enum DiskParseErrorKind {
    InvalidNumber,
    OutOfRange,
}

/// Decimal online logical CPU count, as supplied by a sysconf-equivalent caller.
pub fn parse_cpu_count(output: Option<&str>) -> i32 {
    output
        .and_then(|text| text.trim().parse().ok())
        .filter(|&count| count > 0)
        .unwrap_or(1)
}

/// Linux sensor name and milli-°C pairs in the shape emitted by hardware.hml.
pub fn parse_cpu_temp(output: &str) -> Option<i32> {
    output
        .lines()
        .filter_map(|line| {
            let (sensor, value) = line.trim().split_once(' ')?;
            let celsius = value.trim().parse::<i32>().ok()? / 1000;
            let cpu_sensor = matches!(
                sensor,
                "coretemp" | "k10temp" | "zenpower" | "cpu_thermal" | "x86_pkg_temp"
            );
            (20..=120)
                .contains(&celsius)
                .then_some((cpu_sensor, celsius))
        })
        .max()
        .map(|(_, celsius)| celsius)
}

/// Synthetic /proc/meminfo fixture mapping. Native collection uses sysinfo.
pub fn parse_linux_memory(meminfo: &str) -> Option<Memory> {
    let kib = |key| {
        let mut fields = label_value(meminfo, key)?.split_whitespace();
        let value = nonnegative(fields.next()?)?;
        (fields.next() == Some("kB") && fields.next().is_none()).then_some(value)
    };
    // Hemlock uses freeram + bufferram. Add before truncating to MiB.
    Some(Memory {
        total_mb: i32::try_from(kib("MemTotal")? / 1024).ok()?,
        free_mb: i32::try_from(kib("MemFree")?.checked_add(kib("Buffers")?)? / 1024).ok()?,
    })
}

/// macOS hw.memsize bytes and vm_stat text. None represents an unavailable VM sample.
pub fn parse_macos_memory(memsize: &str, vm_stat: Option<&str>) -> Option<Memory> {
    let total = nonnegative(memsize.trim())?;
    let free = if let Some(stats) = vm_stat {
        let header = stats.lines().next()?;
        let (_, size) = header.split_once("page size of ")?;
        let page_size = nonnegative(size.strip_suffix(" bytes):")?)?;
        if page_size == 0 {
            return None;
        }
        let pages = |key| nonnegative(label_value(stats, key)?.trim().strip_suffix('.')?);
        pages("Pages free")?
            .checked_add(pages("Pages inactive")?)?
            .checked_mul(page_size)?
    } else {
        total / 10
    };
    Some(Memory {
        total_mb: bytes_to_mib(total)?,
        free_mb: bytes_to_mib(free)?,
    })
}

/// Keep canonical first and scan directories in their supplied order, including duplicates.
/// Skip unavailable samples and return the first invalid numeric sample as an error.
pub fn parse_disks<'a>(
    canonical: Option<DiskInput<'a>>,
    extras: &[DiskInput<'a>],
) -> Result<Vec<Disk<'a>>, DiskParseError<'a>> {
    canonical
        .iter()
        .map(|input| (input, DiskRole::Canonical))
        .chain(extras.iter().map(|input| (input, DiskRole::Scan)))
        .filter_map(|(input, role)| parse_disk(input.path, input.output, role).transpose())
        .collect()
}

fn parse_disk<'a>(
    path: &'a str,
    output: Option<&str>,
    role: DiskRole,
) -> Result<Option<Disk<'a>>, DiskParseError<'a>> {
    let Some(output) = output.filter(|output| output.contains('\n')) else {
        return Ok(None);
    };
    let Some(data) = output
        .rsplit('\n')
        .map(trim_hemlock)
        .find(|line| !line.is_empty() && !line.starts_with("Filesystem"))
    else {
        return Ok(None);
    };
    let mut fields = data
        .split(' ')
        .map(trim_hemlock)
        .filter(|field| !field.is_empty());
    let [Some(_), Some(total), Some(_), Some(free), Some(_)] =
        std::array::from_fn(|_| fields.next())
    else {
        return Ok(None);
    };
    let error = |field, kind| DiskParseError { path, field, kind };
    let parse_bytes = |token: &str, field| {
        token.parse::<i64>().map_err(|err| {
            let kind = match err.kind() {
                IntErrorKind::PosOverflow | IntErrorKind::NegOverflow => {
                    DiskParseErrorKind::OutOfRange
                }
                _ => DiskParseErrorKind::InvalidNumber,
            };
            error(field, kind)
        })
    };
    let total = parse_bytes(total, DiskField::Total)?;
    let free = parse_bytes(free, DiskField::Free)?;
    let to_mib = |bytes, field| {
        bytes_to_mib(bytes).ok_or_else(|| error(field, DiskParseErrorKind::OutOfRange))
    };
    Ok(Some(Disk {
        path,
        role,
        total_mb: to_mib(total, DiskField::Total)?,
        free_mb: to_mib(free, DiskField::Free)?,
    }))
}

fn trim_hemlock(text: &str) -> &str {
    text.trim_matches([' ', '\t', '\n', '\r'])
}

fn label_value<'a>(text: &'a str, label: &str) -> Option<&'a str> {
    text.lines()
        .filter_map(|line| line.split_once(':'))
        .find_map(|(key, value)| (key == label).then_some(value))
}

fn nonnegative(text: &str) -> Option<i64> {
    text.parse().ok().filter(|&value| value >= 0)
}

fn bytes_to_mib(bytes: i64) -> Option<i32> {
    i32::try_from(bytes / MIB).ok()
}
