//! The packaged v0.9.7 runtime's JSON reader (Hemlock 2.16.0
//! `runtime/src/builtins_serialization.c::hml_deserialize`) and its
//! string conversions, for agent-owned files whose refusal text is part
//! of the wire (local service declarations).
//!
//! Ported exactly: grammar, error texts, raw control bytes in strings,
//! integer/float split (strtoll range, else f64), depth limit 1000 and
//! duplicate object keys (all kept; lookups take the first).
//!
//! Decided differences: a raw NUL byte ends the C input, so v0.9.7
//! ignores anything after it; Rust refuses such input as trailing data.
//! Invalid UTF-8 in a string (and in the unexpected-character text) is
//! replaced with U+FFFD, since Rust strings and JSON output are UTF-8.

const MAX_DEPTH: usize = 1000;

#[derive(Clone, Debug, PartialEq)]
pub enum HValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Arr(Vec<HValue>),
    Obj(Vec<(String, HValue)>),
}

impl HValue {
    /// Hemlock `obj.key` / `obj[key]`: the first field with that name.
    pub fn get(&self, key: &str) -> Option<&HValue> {
        match self {
            HValue::Obj(fields) => fields.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// `raw?.key`, with Hemlock's `null` and absent treated alike.
    pub fn field(&self, key: &str) -> Option<&HValue> {
        self.get(key).filter(|value| **value != HValue::Null)
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            HValue::Str(text) => Some(text),
            _ => None,
        }
    }

    /// `"" + value` (`hml_to_string_concat`): scalars as `hml_to_string`,
    /// arrays and objects JSON-serialized.
    pub fn concat_text(&self) -> String {
        match self {
            HValue::Null => "null".into(),
            HValue::Bool(value) => value.to_string(),
            HValue::Int(value) => value.to_string(),
            HValue::Float(value) => concat_float(*value),
            HValue::Str(text) => text.clone(),
            HValue::Arr(_) | HValue::Obj(_) => {
                let mut out = String::new();
                self.serialize_into(&mut out);
                out
            }
        }
    }

    fn serialize_into(&self, out: &mut String) {
        match self {
            HValue::Null => out.push_str("null"),
            HValue::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
            HValue::Int(value) => out.push_str(&value.to_string()),
            HValue::Float(value) => out.push_str(&serialize_float(*value)),
            HValue::Str(text) => escape_into(text, out),
            HValue::Arr(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.serialize_into(out);
                }
                out.push(']');
            }
            HValue::Obj(fields) => {
                out.push('{');
                for (i, (key, value)) in fields.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    // The C serializer writes names with strlen().
                    escape_into(key.split('\0').next().unwrap_or_default(), out);
                    out.push(':');
                    value.serialize_into(out);
                }
                out.push('}');
            }
        }
    }
}

fn escape_into(text: &str, out: &mut String) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

fn c_format_g(precision: i32, value: f64) -> String {
    let mut buf = [0u8; 64];
    // SAFETY: the buffer and its length are valid, the format string is a
    // NUL-terminated literal and its conversions match the arguments.
    let len = unsafe {
        libc::snprintf(
            buf.as_mut_ptr().cast(),
            buf.len(),
            c"%.*g".as_ptr(),
            precision,
            value,
        )
    };
    let len = usize::try_from(len).unwrap_or(0).min(buf.len() - 1);
    String::from_utf8_lossy(&buf[..len]).into_owned()
}

/// `hml_format_float_for_string` for f64: `%.15g`, plus `.0` for an
/// integral value printed without a point or exponent.
pub fn concat_float(value: f64) -> String {
    let mut text = c_format_g(15, value);
    if value.is_finite() && value.floor() == value && !text.contains(['.', 'e', 'E']) {
        text.push_str(".0");
    }
    text
}

/// `json_format_float` for f64: the shortest `%.15g`..`%.17g` that reads back.
pub(crate) fn serialize_float(value: f64) -> String {
    let mut text = String::new();
    for precision in 15..=17 {
        text = c_format_g(precision, value);
        if text.parse::<f64>().ok() == Some(value) {
            break;
        }
    }
    text
}

struct Parser<'a> {
    input: &'a [u8],
    pos: usize,
    depth: usize,
}

type Parsed<T> = Result<T, String>;

impl Parser<'_> {
    /// The C reader stops at the first NUL, so past-the-end reads as NUL.
    fn at(&self, pos: usize) -> u8 {
        self.input.get(pos).copied().unwrap_or(0)
    }

    fn cur(&self) -> u8 {
        self.at(self.pos)
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.cur(), b' ' | b'\t' | b'\n' | b'\r') {
            self.pos += 1;
        }
    }

    fn value(&mut self) -> Parsed<HValue> {
        if self.depth >= MAX_DEPTH {
            return Err(format!("JSON nesting too deep (max {MAX_DEPTH})"));
        }
        self.depth += 1;
        let value = self.value_inner();
        self.depth -= 1;
        value
    }

    fn literal(&mut self, word: &[u8]) -> bool {
        let found = word
            .iter()
            .enumerate()
            .all(|(i, &b)| self.at(self.pos + i) == b);
        if found {
            self.pos += word.len();
        }
        found
    }

    fn value_inner(&mut self) -> Parsed<HValue> {
        self.skip_whitespace();
        let c = self.cur();
        match c {
            b'"' => return self.string().map(HValue::Str),
            b'{' => return self.object(),
            b'[' => return self.array(),
            b't' if self.literal(b"true") => return Ok(HValue::Bool(true)),
            b'f' if self.literal(b"false") => return Ok(HValue::Bool(false)),
            b'n' if self.literal(b"null") => return Ok(HValue::Null),
            b'-' | b'0'..=b'9' => return self.number(),
            _ => {}
        }
        Err(match c {
            // `%c` of NUL ends the C message there.
            0 => "Unexpected character '".to_owned(),
            c if c.is_ascii() => format!("Unexpected character '{}' in JSON", c as char),
            _ => "Unexpected character '\u{fffd}' in JSON".to_owned(),
        })
    }

    fn string(&mut self) -> Parsed<String> {
        if self.cur() != b'"' {
            return Err("Expected '\"' in JSON".into());
        }
        self.pos += 1;
        let start = self.pos;
        let mut s = start;
        while self.at(s) != b'"' && self.at(s) != 0 {
            if self.at(s) == b'\\' {
                s += 1;
                if self.at(s) != 0 {
                    s += 1;
                }
            } else {
                s += 1;
            }
        }
        if self.at(s) != b'"' {
            return Err("Unterminated string in JSON".into());
        }
        let end = s;
        let mut out = Vec::with_capacity(end - start);
        let mut s = start;
        while s < end {
            let byte = self.input[s];
            if byte != b'\\' {
                out.push(byte);
                s += 1;
                continue;
            }
            s += 1;
            match self.input[s] {
                b'n' => out.push(b'\n'),
                b'r' => out.push(b'\r'),
                b't' => out.push(b'\t'),
                b'b' => out.push(8),
                b'f' => out.push(12),
                b'"' => out.push(b'"'),
                b'\\' => out.push(b'\\'),
                b'/' => out.push(b'/'),
                b'u' => {
                    let hex_start = s + 1;
                    let mut codepoint = hex4(&self.input[hex_start..end])
                        .ok_or("Invalid Unicode escape in JSON string")?;
                    let pair_error = "Invalid Unicode surrogate pair in JSON string";
                    if (0xD800..=0xDBFF).contains(&codepoint) {
                        let pair = hex_start + 4;
                        let rest = &self.input[pair..end];
                        let low = (rest.len() >= 6 && rest.starts_with(b"\\u"))
                            .then(|| hex4(&rest[2..]))
                            .flatten()
                            .filter(|low| (0xDC00..=0xDFFF).contains(low))
                            .ok_or(pair_error)?;
                        codepoint = 0x10000 + ((codepoint - 0xD800) << 10) + (low - 0xDC00);
                        s = pair + 5;
                    } else {
                        if (0xDC00..=0xDFFF).contains(&codepoint) {
                            return Err(pair_error.into());
                        }
                        s = hex_start + 3;
                    }
                    let c = char::from_u32(codepoint).expect("surrogates were excluded");
                    out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                }
                _ => return Err("Invalid escape sequence in JSON string".into()),
            }
            s += 1;
        }
        self.pos = end + 1;
        Ok(String::from_utf8(out)
            .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned()))
    }

    fn number(&mut self) -> Parsed<HValue> {
        let invalid = || "Invalid number in JSON".to_owned();
        let start = self.pos;
        let mut p = start;
        let mut float = false;
        if self.at(p) == b'-' {
            p += 1;
        }
        match self.at(p) {
            b'0' => p += 1,
            b'1'..=b'9' => {
                while self.at(p).is_ascii_digit() {
                    p += 1;
                }
            }
            _ => return Err(invalid()),
        }
        if self.at(p) == b'.' {
            p += 1;
            if !self.at(p).is_ascii_digit() {
                return Err(invalid());
            }
            while self.at(p).is_ascii_digit() {
                p += 1;
            }
            float = true;
        }
        if matches!(self.at(p), b'e' | b'E') {
            p += 1;
            if matches!(self.at(p), b'+' | b'-') {
                p += 1;
            }
            if !self.at(p).is_ascii_digit() {
                return Err(invalid());
            }
            while self.at(p).is_ascii_digit() {
                p += 1;
            }
            float = true;
        }
        let text = std::str::from_utf8(&self.input[start..p]).map_err(|_| invalid())?;
        self.pos = p;
        if !float && let Ok(value) = text.parse::<i64>() {
            return Ok(HValue::Int(value));
        }
        text.parse::<f64>()
            .map(HValue::Float)
            .map_err(|_| invalid())
    }

    fn object(&mut self) -> Parsed<HValue> {
        if self.cur() != b'{' {
            return Err("Expected '{' in JSON".into());
        }
        self.pos += 1;
        let mut fields = Vec::new();
        self.skip_whitespace();
        if self.cur() == b'}' {
            self.pos += 1;
            return Ok(HValue::Obj(fields));
        }
        while self.cur() != b'}' && self.cur() != 0 {
            self.skip_whitespace();
            let name = self.string()?;
            self.skip_whitespace();
            if self.cur() != b':' {
                return Err("Expected ':' in JSON object".into());
            }
            self.pos += 1;
            self.skip_whitespace();
            let value = self.value()?;
            fields.push((name, value));
            self.skip_whitespace();
            if self.cur() == b',' {
                self.pos += 1;
                self.skip_whitespace();
                if self.cur() == b'}' {
                    return Err("Trailing comma in JSON object".into());
                }
            } else if self.cur() != b'}' {
                return Err("Expected ',' or '}' in JSON object".into());
            }
        }
        if self.cur() != b'}' {
            return Err("Unterminated object in JSON".into());
        }
        self.pos += 1;
        Ok(HValue::Obj(fields))
    }

    fn array(&mut self) -> Parsed<HValue> {
        if self.cur() != b'[' {
            return Err("Expected '[' in JSON".into());
        }
        self.pos += 1;
        let mut items = Vec::new();
        self.skip_whitespace();
        if self.cur() == b']' {
            self.pos += 1;
            return Ok(HValue::Arr(items));
        }
        while self.cur() != b']' && self.cur() != 0 {
            self.skip_whitespace();
            items.push(self.value()?);
            self.skip_whitespace();
            if self.cur() == b',' {
                self.pos += 1;
                self.skip_whitespace();
                if self.cur() == b']' {
                    return Err("Trailing comma in JSON array".into());
                }
            } else if self.cur() != b']' {
                return Err("Expected ',' or ']' in JSON array".into());
            }
        }
        if self.cur() != b']' {
            return Err("Unterminated array in JSON".into());
        }
        self.pos += 1;
        Ok(HValue::Arr(items))
    }
}

fn hex4(bytes: &[u8]) -> Option<u32> {
    let digits = bytes.get(..4)?;
    digits.iter().try_fold(0u32, |value, &b| {
        Some(value << 4 | char::from(b).to_digit(16)?)
    })
}

/// `json_str.deserialize()`: one value, surrounded only by whitespace.
pub fn parse(input: &[u8]) -> Result<HValue, String> {
    let mut parser = Parser {
        input,
        pos: 0,
        depth: 0,
    };
    let value = parser.value()?;
    parser.skip_whitespace();
    // `parser.pos < input.len()` here means a raw NUL, which v0.9.7
    // treats as the end of the file. Refuse what would follow it.
    if parser.cur() != 0 || parser.pos < input.len() {
        return Err("Unexpected trailing characters in JSON".into());
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(text: &str) -> String {
        parse(text.as_bytes()).unwrap_err()
    }

    #[test]
    fn errors_match_the_packaged_reader() {
        for (text, expected) in [
            ("", "Unexpected character '"),
            ("{\"name\":", "Unexpected character '"),
            ("{\"a\":1} x", "Unexpected trailing characters in JSON"),
            ("{\"name\" 1}", "Expected ':' in JSON object"),
            ("{\"name\":1,}", "Trailing comma in JSON object"),
            ("[1,]", "Trailing comma in JSON array"),
            ("{\"name\":\"x\"", "Expected ',' or '}' in JSON object"),
            ("{\"a\":tru}", "Unexpected character 't' in JSON"),
            ("{\"a\":01}", "Expected ',' or '}' in JSON object"),
            ("{\"a\":\"\\x\"}", "Invalid escape sequence in JSON string"),
            (
                "{\"a\":\"\\ud800\"}",
                "Invalid Unicode surrogate pair in JSON string",
            ),
            (
                "{\"a\":\"\\uDC00\"}",
                "Invalid Unicode surrogate pair in JSON string",
            ),
            ("{\"a\":\"\\u12\"}", "Invalid Unicode escape in JSON string"),
            ("{\"a\":\"abc", "Unterminated string in JSON"),
            ("[1 2]", "Expected ',' or ']' in JSON array"),
            ("{a:1}", "Expected '\"' in JSON"),
            ("{\"a\":-}", "Invalid number in JSON"),
            ("{\"a\":1.}", "Invalid number in JSON"),
            ("{\"a\":1e}", "Invalid number in JSON"),
            ("{\"a\":[}", "Unexpected character '}' in JSON"),
            ("{\"a\":{", "Unterminated object in JSON"),
            ("{\"a\":Infinity}", "Unexpected character 'I' in JSON"),
            ("\u{feff}{}", "Unexpected character '\u{fffd}' in JSON"),
            ("{\"a\":1}\0", "Unexpected trailing characters in JSON"),
        ] {
            assert_eq!(error(text), expected, "{text:?}");
        }
        let deep = format!("{}{}", "[".repeat(1001), "]".repeat(1001));
        assert_eq!(error(&deep), "JSON nesting too deep (max 1000)");
        let fine = format!("{}{}", "[".repeat(1000), "]".repeat(1000));
        assert!(parse(fine.as_bytes()).is_ok());
    }

    #[test]
    fn values_duplicates_and_text() {
        let value =
            parse(br#" {"p":1,"p":2,"f":19300.0,"big":99999999999999999999,"s":"a	b\u0000"} "#)
                .unwrap();
        assert_eq!(value.get("p"), Some(&HValue::Int(1)));
        assert_eq!(value.get("f"), Some(&HValue::Float(19300.0)));
        assert_eq!(value.get("big"), Some(&HValue::Float(1e20)));
        assert_eq!(value.get("s"), Some(&HValue::Str("a\tb\0".into())));
        for (value, text) in [
            (HValue::Float(1.5), "1.5"),
            (HValue::Float(-0.0), "-0.0"),
            (HValue::Float(1e20), "1e+20"),
            (HValue::Float(1e-7), "1e-07"),
            (HValue::Float(123456789.125), "123456789.125"),
            (HValue::Int(3_000_000_000), "3000000000"),
            (HValue::Null, "null"),
            (HValue::Bool(true), "true"),
            (HValue::Arr(vec![]), "[]"),
            (HValue::Obj(vec![]), "{}"),
        ] {
            assert_eq!(value.concat_text(), text);
        }
        let nested = parse(br#"[1,"a",{"b":"x\"y","c":[null,0.1]}]"#).unwrap();
        assert_eq!(
            nested.concat_text(),
            r#"[1,"a",{"b":"x\"y","c":[null,0.1]}]"#
        );
    }
}
