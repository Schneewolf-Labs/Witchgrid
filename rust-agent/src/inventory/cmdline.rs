//! Parse supplied command-line bytes as in v0.9.7 hardware.hml::read_cmdline.

use std::string::FromUtf8Error;

#[derive(Debug, PartialEq, Eq)]
pub enum CmdlineTextError {
    /// Hemlock can preserve these bytes, but Rust cannot represent them as text.
    UnsupportedUtf8(FromUtf8Error),
}

/// Convert the byte parser or reader result for use as ProcessMetadata.cmdline.
/// Preserve valid UTF-8 exactly, including whitespace. A failed conversion
/// retains the original bytes in the error for the caller to handle.
pub fn decode_cmdline(bytes: Vec<u8>) -> Result<String, CmdlineTextError> {
    String::from_utf8(bytes).map_err(CmdlineTextError::UnsupportedUtf8)
}

/// None represents an unavailable read. Only NUL-terminated segments are used.
/// Return bytes because Hemlock strings can contain invalid UTF-8.
pub fn parse_cmdline(input: Option<&[u8]>) -> Vec<u8> {
    let mut out = Vec::new();
    let mut has_characters = false;
    for segment in input.unwrap_or_default().split_inclusive(|&byte| byte == 0) {
        let Some(segment) = segment.strip_suffix(&[0]) else {
            break;
        };
        if has_characters {
            out.push(b' ');
        }
        out.extend_from_slice(segment);
        // Hemlock's string length counts bytes other than UTF-8 continuation
        // bytes, even when the string contains malformed UTF-8.
        has_characters |= segment.iter().any(|&byte| byte & 0xc0 != 0x80);
    }

    let whitespace = |byte: &u8| matches!(byte, b' ' | b'\t' | b'\n' | b'\r');
    let start = out.iter().position(|byte| !whitespace(byte));
    let end = out.iter().rposition(|byte| !whitespace(byte));
    match (start, end) {
        (Some(start), Some(end)) => out[start..=end].to_vec(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::parse_cmdline;

    #[test]
    fn terminated_segments_and_whitespace() {
        assert_eq!(parse_cmdline(None), b"");
        assert_eq!(parse_cmdline(Some(b"")), b"");
        assert_eq!(parse_cmdline(Some(b"\0\0a\0\0b\0partial")), b"a  b");
        assert_eq!(parse_cmdline(Some(b" \t\0a\nb\0\r \0")), b"a\nb");
        assert_eq!(parse_cmdline(Some(b"unterminated")), b"");
    }

    #[test]
    fn malformed_utf8_and_separator_length() {
        assert_eq!(
            parse_cmdline(Some(b"\x80\0\x81\0a\0\xff\0")),
            b"\x80\x81a \xff"
        );
        assert_eq!(parse_cmdline(Some(b"a\0\xe2\x82\0")), b"a \xe2\x82");
    }
}
