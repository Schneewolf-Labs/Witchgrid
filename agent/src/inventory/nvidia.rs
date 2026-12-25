//! Parse the v0.9.7 NVIDIA inventory query's comma-separated stdout.

use std::num::IntErrorKind;

use serde::Serialize;

use super::trim_hemlock;

pub struct NvidiaOutput<'a> {
    pub exit_code: i32,
    pub stdout: &'a str,
}

#[derive(Debug, Serialize)]
pub struct NvidiaGpu<'a> {
    pub index: i32,
    pub name: &'a str,
    pub total_mb: i32,
    pub free_mb: i32,
    pub used_mb: i32,
    pub uuid: &'a str,
    pub power_draw_w: Option<f64>,
    pub power_limit_w: Option<f64>,
    pub temp_c: Option<i32>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct NvidiaParseError {
    /// One-based stdout line number, including skipped rows.
    pub line: usize,
    pub field: NvidiaField,
    pub kind: NvidiaParseErrorKind,
}

#[derive(Debug, PartialEq, Eq)]
pub enum NvidiaField {
    Index,
    TotalMb,
    FreeMb,
    UsedMb,
    PowerDrawW,
    PowerLimitW,
    TempC,
}

#[derive(Debug, PartialEq, Eq)]
pub enum NvidiaParseErrorKind {
    InvalidNumber,
    OutOfRange,
    UnsupportedNumberFormat,
}

/// Pass `None` when the command is unavailable. Nonzero exits yield an empty list.
/// Rows retain stdout order. Numeric errors in complete rows fail the entire batch.
/// Integer fields accept signed decimal i32 text. Power fields accept finite decimal
/// floats. Hemlock's base-auto integers and float-to-integer coercion are unsupported.
pub fn parse_nvidia_csv(
    output: Option<NvidiaOutput<'_>>,
) -> Result<Vec<NvidiaGpu<'_>>, NvidiaParseError> {
    let Some(output) = output.filter(|output| output.exit_code == 0) else {
        return Ok(Vec::new());
    };
    output
        .stdout
        .split('\n')
        .enumerate()
        .filter_map(|(index, row)| parse_row(index + 1, row).transpose())
        .collect()
}

fn parse_row(line: usize, row: &str) -> Result<Option<NvidiaGpu<'_>>, NvidiaParseError> {
    let mut columns = trim_hemlock(row).split(',').map(trim_hemlock);
    let [Some(index), Some(name), Some(total), Some(free), Some(uuid)] =
        std::array::from_fn(|_| columns.next())
    else {
        return Ok(None);
    };
    let error = |field, kind| NvidiaParseError { line, field, kind };
    let integer = |text, field| parse_integer(text).map_err(|kind| error(field, kind));
    let power = |text, field| {
        optional_sensor(text)
            .map(parse_power)
            .transpose()
            .map_err(|kind| error(field, kind))
    };

    // The source reads the power fields only when both columns are present.
    let (power_draw_w, power_limit_w) = match (columns.next(), columns.next()) {
        (Some(draw), Some(limit)) => (
            power(draw, NvidiaField::PowerDrawW)?,
            power(limit, NvidiaField::PowerLimitW)?,
        ),
        _ => (None, None),
    };
    let temp_c = columns
        .next()
        .and_then(optional_sensor)
        .map(|temp| integer(temp, NvidiaField::TempC))
        .transpose()?;
    let index = integer(index, NvidiaField::Index)?;
    let total_mb = integer(total, NvidiaField::TotalMb)?;
    let free_mb = integer(free, NvidiaField::FreeMb)?;
    let used_mb = total_mb
        .checked_sub(free_mb)
        .ok_or_else(|| error(NvidiaField::UsedMb, NvidiaParseErrorKind::OutOfRange))?;
    Ok(Some(NvidiaGpu {
        index,
        name,
        total_mb,
        free_mb,
        used_mb,
        uuid,
        power_draw_w,
        power_limit_w,
        temp_c,
    }))
}

fn optional_sensor(text: &str) -> Option<&str> {
    (!matches!(text, "" | "[N/A]")).then_some(text)
}

fn parse_integer(text: &str) -> Result<i32, NvidiaParseErrorKind> {
    use NvidiaParseErrorKind::*;

    if has_radix_prefix(text) || (text.contains(['.', 'e', 'E']) && text.parse::<f64>().is_ok()) {
        return Err(UnsupportedNumberFormat);
    }
    text.parse::<i32>().map_err(|error| match error.kind() {
        IntErrorKind::PosOverflow | IntErrorKind::NegOverflow => OutOfRange,
        _ => InvalidNumber,
    })
}

fn parse_power(text: &str) -> Result<f64, NvidiaParseErrorKind> {
    use NvidiaParseErrorKind::*;

    if !text.contains(['.', 'e', 'E']) && has_radix_prefix(text) {
        return Err(UnsupportedNumberFormat);
    }
    let value = text.parse::<f64>().map_err(|_| InvalidNumber)?;
    if !value.is_finite() {
        return Err(OutOfRange);
    }
    Ok(value)
}

fn has_radix_prefix(text: &str) -> bool {
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    unsigned.strip_prefix('0').is_some_and(|rest| {
        rest.starts_with(['x', 'X']) || rest.starts_with(|ch: char| ch.is_ascii_digit())
    })
}
