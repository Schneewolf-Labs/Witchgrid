//! Parse supplied NVIDIA rows and PID metadata as in v0.9.7 probe_unmanaged_procs.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use super::{nvidia::NvidiaOutput, trim_hemlock};

/// One snapshot per PID. Ports and cmdline are already decoded by the caller.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ProcessMetadata {
    pub ports: Vec<i32>,
    pub cmdline: String,
    pub owner: Option<OwnerOutput>,
}

/// Supplied result of the source's "%U %u" owner query.
#[derive(Debug, Deserialize)]
pub struct OwnerOutput {
    pub exit_code: i32,
    pub output: String,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct UnmanagedProc<'a> {
    pub pid: i32,
    pub process_name: &'a str,
    pub vram_mb: i32,
    pub gpu_index: i32,
    pub owner_name: &'a str,
    pub owner_uid: i32,
    pub ports: Vec<i32>,
    pub cmdline: &'a str,
}

#[derive(Debug, PartialEq, Eq)]
pub struct UnmanagedParseError {
    /// One-based stdout line number, including skipped rows.
    pub line: usize,
    pub field: UnmanagedField,
    pub kind: UnmanagedErrorKind,
}

#[derive(Debug, PartialEq, Eq)]
pub enum UnmanagedField {
    Pid,
    VramMb,
    GpuIndex,
    CommandPort,
}

#[derive(Debug, PartialEq, Eq)]
pub enum UnmanagedErrorKind {
    InvalidNumber,
    OutOfRange,
    ShadowedHas,
}

/// Supply one optional (UUID, index) pair per GPU, using None for a missing UUID.
/// Metadata is keyed by the converted PID and stays fixed across repeated rows.
/// Missing or failed queries yield no rows. An uncaught conversion or lookup
/// failure discards the whole batch, including any preceding valid rows.
pub fn parse_unmanaged_procs<'a>(
    gpus: &[Option<(&str, i32)>],
    known_pids: &[i32],
    output: Option<NvidiaOutput<'a>>,
    metadata: &'a HashMap<i32, ProcessMetadata>,
) -> Result<Vec<UnmanagedProc<'a>>, UnmanagedParseError> {
    let Some(output) = output.filter(|r| r.exit_code == 0 && !r.stdout.is_empty()) else {
        return Ok(Vec::new());
    };
    if gpus.is_empty() {
        return Ok(Vec::new());
    }
    let indices: HashMap<_, _> = gpus.iter().flatten().copied().collect();
    // A UUID named "has" hides the source dictionary method at lookup time.
    let shadowed_has = indices.contains_key("has");
    let known: HashSet<_> = known_pids.iter().copied().collect();
    let mut procs = Vec::new();
    for (offset, row) in output.stdout.split('\n').enumerate() {
        let mut parts = row.split(',').map(trim_hemlock);
        let [Some(pid), Some(process_name), Some(vram), Some(uuid)] =
            std::array::from_fn(|_| parts.next())
        else {
            continue;
        };
        let error = |field, kind| UnmanagedParseError {
            line: offset + 1,
            field,
            kind,
        };
        // This query converts directly to i32, without the compute-app digit guard.
        let pid = number(pid).map_err(|kind| error(UnmanagedField::Pid, kind))?;
        if known.contains(&pid) {
            continue;
        }
        let vram_mb = number(vram).map_err(|kind| error(UnmanagedField::VramMb, kind))?;
        if shadowed_has {
            return Err(error(
                UnmanagedField::GpuIndex,
                UnmanagedErrorKind::ShadowedHas,
            ));
        }
        let gpu_index = indices.get(uuid).copied().unwrap_or(-1);
        let meta = metadata.get(&pid);
        let cmdline = meta.map_or("", |m| m.cmdline.as_str());
        let mut ports = meta.map_or_else(Vec::new, |m| m.ports.clone());
        if let Some(port) =
            command_port(cmdline).map_err(|kind| error(UnmanagedField::CommandPort, kind))?
            && port > 0
            && !ports.contains(&port)
        {
            ports.push(port);
        }
        let (owner_name, owner_uid) = owner(meta.and_then(|m| m.owner.as_ref()));
        procs.push(UnmanagedProc {
            pid,
            process_name,
            vram_mb,
            gpu_index,
            owner_name,
            owner_uid,
            ports,
            cmdline,
        });
    }
    Ok(procs)
}

fn command_port(cmdline: &str) -> Result<Option<i32>, UnmanagedErrorKind> {
    let mut tokens = cmdline.split(' ').peekable();
    while let Some(token) = tokens.next() {
        let value = if token == "--port" {
            tokens.peek().copied()
        } else {
            token.strip_prefix("--port=")
        };
        if let Some(value) = value
            && !value.is_empty()
            && value.bytes().all(|b| b.is_ascii_digit())
        {
            return number(value).map(Some);
        }
    }
    Ok(None)
}

fn owner(result: Option<&OwnerOutput>) -> (&str, i32) {
    if let Some(result) = result.filter(|r| r.exit_code == 0) {
        let mut parts = trim_hemlock(&result.output).split(' ');
        if let (Some(name), Some(uid)) = (parts.next(), parts.next()) {
            // The source assigns the name before the caught UID conversion.
            return (name, number(uid).unwrap_or(-1));
        }
    }
    ("", -1)
}

/// Hemlock's `i32(string)`: signed base-zero integers, leading whitespace,
/// truncated decimal floats; None where the conversion throws.
pub fn hemlock_i32(text: &str) -> Option<i32> {
    number(text).ok()
}

// Hemlock's i32 accepts signed base-zero integers and truncates decimal floats.
fn number(text: &str) -> Result<i32, UnmanagedErrorKind> {
    use UnmanagedErrorKind::{InvalidNumber, OutOfRange};

    let text = text.trim_start_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c']);
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let (digits, radix) = if let Some(hex) = unsigned
        .strip_prefix("0x")
        .or_else(|| unsigned.strip_prefix("0X"))
    {
        (hex, 16)
    } else if text.contains(['.', 'e', 'E']) {
        let value = text.parse::<f64>().map_err(|_| InvalidNumber)?.trunc();
        return (f64::from(i32::MIN)..=f64::from(i32::MAX))
            .contains(&value)
            .then_some(value as i32)
            .ok_or(OutOfRange);
    } else if unsigned.starts_with('0') {
        (unsigned, 8)
    } else {
        (unsigned, 10)
    };
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
        return Err(InvalidNumber);
    }
    let magnitude = i64::from_str_radix(digits, radix).map_err(|_| OutOfRange)?;
    let value = if text.starts_with('-') {
        -magnitude
    } else {
        magnitude
    };
    i32::try_from(value).map_err(|_| OutOfRange)
}
