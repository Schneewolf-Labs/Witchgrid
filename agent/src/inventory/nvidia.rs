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
    parse_nvidia_csv_with_unified_ram(output, None)
}

/// Like [`parse_nvidia_csv`], but on unified-memory NVIDIA GPUs (e.g. Grace
/// Blackwell GB10 / DGX Spark) where `nvidia-smi` reports `[N/A]` for both
/// `memory.total` and `memory.free`, substitute `unified_ram` `(total_mb, free_mb)`
/// when provided and `total_mb > 0`.
pub fn parse_nvidia_csv_with_unified_ram(
    output: Option<NvidiaOutput<'_>>,
    unified_ram: Option<(i32, i32)>,
) -> Result<Vec<NvidiaGpu<'_>>, NvidiaParseError> {
    let Some(output) = output.filter(|output| output.exit_code == 0) else {
        return Ok(Vec::new());
    };
    output
        .stdout
        .split('\n')
        .enumerate()
        .filter_map(|(index, row)| parse_row(index + 1, row, unified_ram).transpose())
        .collect()
}

fn parse_row(
    line: usize,
    row: &str,
    unified_ram: Option<(i32, i32)>,
) -> Result<Option<NvidiaGpu<'_>>, NvidiaParseError> {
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
    let (total_mb, free_mb, used_mb) = match (total, free, unified_ram) {
        ("[N/A]", "[N/A]", Some((ram_total, ram_free))) if ram_total > 0 => {
            let free_mb = ram_free.clamp(0, ram_total);
            (ram_total, free_mb, ram_total - free_mb)
        }
        _ => {
            let total_mb = integer(total, NvidiaField::TotalMb)?;
            let free_mb = integer(free, NvidiaField::FreeMb)?;
            let used_mb = total_mb
                .checked_sub(free_mb)
                .ok_or_else(|| error(NvidiaField::UsedMb, NvidiaParseErrorKind::OutOfRange))?;
            (total_mb, free_mb, used_mb)
        }
    };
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unified_memory_nvidia_gpu_uses_system_ram_when_vram_is_na() {
        let out = Some(NvidiaOutput {
            exit_code: 0,
            stdout: "0, NVIDIA GB10, [N/A], [N/A], GPU-a2cbf866-c145-7fc5-6619-46ef1348c089, 51.48, [N/A], 69\n",
        });
        // Without unified_ram, [N/A] remains an error (preserves strict parse_nvidia_csv).
        assert!(
            parse_nvidia_csv(out.as_ref().map(|o| NvidiaOutput {
                exit_code: o.exit_code,
                stdout: o.stdout,
            }))
            .is_err()
        );

        let gpus = parse_nvidia_csv_with_unified_ram(out, Some((123_904, 49_152))).unwrap();
        assert_eq!(gpus.len(), 1);
        assert_eq!(gpus[0].index, 0);
        assert_eq!(gpus[0].name, "NVIDIA GB10");
        assert_eq!(gpus[0].total_mb, 123_904);
        assert_eq!(gpus[0].free_mb, 49_152);
        assert_eq!(gpus[0].used_mb, 123_904 - 49_152);
        assert_eq!(gpus[0].power_draw_w, Some(51.48));
        assert_eq!(gpus[0].power_limit_w, None);
        assert_eq!(gpus[0].temp_c, Some(69));
    }
}
