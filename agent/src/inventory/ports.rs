//! Parse supplied command results as in v0.9.7 hardware.hml::listening_ports_by_pid.

use std::collections::HashMap;

use super::trim_hemlock;

pub struct SsOutput<'a> {
    pub exit_code: i32,
    pub stdout: &'a str,
}

#[derive(Debug, PartialEq, Eq)]
pub struct PortParseError {
    /// One-based stdout line number, including skipped rows.
    pub line: usize,
    pub kind: PortErrorKind,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PortErrorKind {
    InvalidOctal,
    OutOfRange,
}

/// Missing or failed commands yield an empty map. PID spellings are literal,
/// and each PID's distinct ports stay in first-seen order.
pub fn parse_listening_ports_by_pid(
    output: Option<SsOutput<'_>>,
) -> Result<HashMap<String, Vec<i32>>, PortParseError> {
    let mut out: HashMap<String, Vec<i32>> = HashMap::new();
    let Some(output) = output.filter(|r| r.exit_code == 0 && !r.stdout.is_empty()) else {
        return Ok(out);
    };
    for (offset, line) in output.stdout.split('\n').enumerate() {
        if !line.contains("LISTEN") {
            continue;
        }
        let local = line
            .split(' ')
            .map(trim_hemlock)
            .filter(|s| !s.is_empty())
            .nth(3);
        let Some((_, digits)) = local.and_then(|s| s.rsplit_once(':')) else {
            continue;
        };
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        // Hemlock converts before looking for a PID, even on a redacted row.
        let error = |kind| PortParseError {
            line: offset + 1,
            kind,
        };
        let radix = if digits.starts_with('0') { 8 } else { 10 };
        if radix == 8 && digits.contains(['8', '9']) {
            return Err(error(PortErrorKind::InvalidOctal));
        }
        let port =
            i32::from_str_radix(digits, radix).map_err(|_| error(PortErrorKind::OutOfRange))?;

        for tail in line.split("pid=").skip(1) {
            let len = tail.bytes().take_while(u8::is_ascii_digit).count();
            if len > 0 {
                let ports = out.entry(tail[..len].to_owned()).or_default();
                if !ports.contains(&port) {
                    ports.push(port);
                }
            }
        }
    }
    Ok(out)
}
