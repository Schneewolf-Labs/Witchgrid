//! Parse the supplied output of v0.9.7 hardware.hml::probe_compute_apps.

use std::collections::HashMap;

use serde::Serialize;

use super::{nvidia::NvidiaOutput, trim_hemlock};

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct ComputeApp {
    pub pid: i32,
    pub gpu_index: i32,
    pub used_mb: i32,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ComputeAppParseError {
    /// One-based stdout line number, including skipped rows.
    pub line: usize,
    pub kind: ComputeAppErrorKind,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ComputeAppErrorKind {
    InvalidOctal(ComputeAppField),
    OutOfRange(ComputeAppField),
    ShadowedHas,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ComputeAppField {
    Pid,
    UsedMb,
}

/// Supply one `Some((uuid, index))` per GPU, keeping a `None` slot for each
/// missing UUID. An empty slice represents an empty or null GPU list.
/// Missing or failed commands yield no rows. Conversion errors fail the batch.
pub fn parse_compute_apps(
    gpus: &[Option<(&str, i32)>],
    output: Option<NvidiaOutput<'_>>,
) -> Result<Vec<ComputeApp>, ComputeAppParseError> {
    let Some(output) = output.filter(|r| r.exit_code == 0 && !r.stdout.is_empty()) else {
        return Ok(Vec::new());
    };
    if gpus.is_empty() {
        return Ok(Vec::new());
    }
    let mut indices = HashMap::new();
    for &(uuid, index) in gpus.iter().flatten() {
        indices.insert(uuid, index);
    }
    // A key named "has" hides the Hemlock object's lookup method. This
    // matters only once a row passes both digit checks and attempts lookup.
    let shadowed_has = indices.contains_key("has");
    let mut apps = Vec::new();
    for (offset, row) in output.stdout.split('\n').enumerate() {
        let mut parts = row.split(',').map(trim_hemlock);
        let (Some(pid), Some(mb), Some(uuid)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if !is_digits(pid) || !is_digits(mb) {
            continue;
        }
        let line = offset + 1;
        if shadowed_has {
            return Err(ComputeAppParseError {
                line,
                kind: ComputeAppErrorKind::ShadowedHas,
            });
        }
        apps.push(ComputeApp {
            pid: number(pid, line, ComputeAppField::Pid)?,
            gpu_index: indices.get(uuid).copied().unwrap_or(-1),
            used_mb: number(mb, line, ComputeAppField::UsedMb)?,
        });
    }
    Ok(apps)
}

fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

fn number(text: &str, line: usize, field: ComputeAppField) -> Result<i32, ComputeAppParseError> {
    // Hemlock's i32 uses base zero. It checks for unconsumed digits before
    // range errors, even when the octal prefix alone would overflow.
    let radix = if text.starts_with('0') { 8 } else { 10 };
    if radix == 8 && text.contains(['8', '9']) {
        return Err(ComputeAppParseError {
            line,
            kind: ComputeAppErrorKind::InvalidOctal(field),
        });
    }
    i32::from_str_radix(text, radix).map_err(|_| ComputeAppParseError {
        line,
        kind: ComputeAppErrorKind::OutOfRange(field),
    })
}
