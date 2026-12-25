use crate::profile::{legacy_object_field, storage_float, validate_legacy_json};
use axum::Json;
use axum::body::Bytes;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{json, value::RawValue};
use std::borrow::Cow;
use std::ffi::CString;
use std::net::{Ipv4Addr, SocketAddrV4};
use tokio::net::TcpSocket;

pub async fn check(body: Bytes) -> Response {
    match parse_port(&body) {
        Ok((port, echo)) => (
            [(header::CONTENT_TYPE, "application/json")],
            format!(r#"{{"port":{echo},"available":{}}}"#, port_is_free(port)),
        )
            .into_response(),
        Err((status, error)) => (status, Json(json!({ "error": error }))).into_response(),
    }
}

type PortError = (StatusCode, &'static str);
const BAD_JSON: PortError = (StatusCode::BAD_REQUEST, "bad json");
const REQUIRED: PortError = (StatusCode::BAD_REQUEST, "port required");
const INTERNAL: PortError = (StatusCode::INTERNAL_SERVER_ERROR, "internal");

fn parse_port(body: &[u8]) -> Result<(u16, String), PortError> {
    let body = json_body(body);
    let root: &RawValue = serde_json::from_slice(&body).map_err(|_| BAD_JSON)?;
    validate_legacy_json(root).map_err(|_| BAD_JSON)?;
    if root.get() == "null" {
        return Err(REQUIRED);
    }
    let port = legacy_object_field(root, "port")
        .map_err(|_| INTERNAL)?
        .filter(|value| value.get() != "null")
        .ok_or(REQUIRED)?
        .get();
    let (port, echo) = match port.as_bytes()[0] {
        b't' => (1, port.to_owned()),
        b'f' => (0, port.to_owned()),
        b'"' => {
            let text: String = serde_json::from_str(port).map_err(|_| BAD_JSON)?;
            let value = string_to_i32(&text).ok_or(INTERNAL)?;
            (value, serde_json::to_string(&text).map_err(|_| INTERNAL)?)
        }
        b'-' | b'0'..=b'9' => {
            if let Ok(integer) = port.parse::<i64>() {
                let value = i32::try_from(integer).map_err(|_| INTERNAL)?;
                (value, integer.to_string())
            } else {
                let float: f64 = port.parse().map_err(|_| INTERNAL)?;
                (float_to_i32(float).ok_or(INTERNAL)?, storage_float(float))
            }
        }
        _ => return Err(INTERNAL),
    };
    // The release converts to i32 first, then passes the low 16 bits to htons.
    Ok((port as u16, echo))
}

pub(crate) fn json_body(body: &[u8]) -> Cow<'_, [u8]> {
    // Hemlock parses a C string and permits literal non-NUL controls inside strings.
    let body = body.split(|&byte| byte == 0).next().unwrap_or_default();
    if !body.iter().any(|&byte| byte < b' ') {
        return Cow::Borrowed(body);
    }
    let hex = b"0123456789abcdef";
    let mut json = Vec::with_capacity(body.len());
    let mut in_string = false;
    let mut escaped = false;
    for &byte in body {
        match byte {
            _ if escaped => escaped = false,
            b'\\' if in_string => escaped = true,
            b'"' => in_string = !in_string,
            1..=31 if in_string => {
                json.extend_from_slice(b"\\u00");
                json.push(hex[(byte >> 4) as usize]);
                json.push(hex[(byte & 15) as usize]);
                continue;
            }
            _ => {}
        }
        json.push(byte);
    }
    Cow::Owned(json)
}

fn float_to_i32(value: f64) -> Option<i32> {
    let value = value.trunc();
    (f64::from(i32::MIN)..=f64::from(i32::MAX))
        .contains(&value)
        .then_some(value as i32)
}

fn string_to_i32(text: &str) -> Option<i32> {
    // Hemlock chooses a conversion based on the full string, then parses up
    // to its first NUL using the C numeric conversion functions.
    let has_decimal = text.contains(['.', 'e', 'E']);
    let prefix = text.split('\0').next()?;
    let c_text = CString::new(prefix).ok()?;
    let start = c_text.as_ptr();
    let mut end = std::ptr::null_mut();
    // SAFETY: start points into a live NUL-terminated CString, and end is
    // valid writable storage for the end pointer. Neither call retains them.
    let value = unsafe {
        if has_decimal {
            float_to_i32(libc::strtod(start, &mut end))
        } else {
            i32::try_from(libc::strtoll(start, &mut end, 0)).ok()
        }
    };
    if end == start.cast_mut().wrapping_add(prefix.len()) && end != start.cast_mut() {
        value
    } else {
        None
    }
}

fn port_is_free(port: u16) -> bool {
    let Ok(socket) = TcpSocket::new_v4() else {
        return true;
    };
    let _ = socket.set_reuseaddr(true);
    socket
        .bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port).into())
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_payload_conversion() {
        for (body, port, echo) in [
            (r#"{"port":-1}"#, 65535, "-1"),
            (r#"{"port":65536}"#, 0, "65536"),
            (r#"{"port":-0}"#, 0, "0"),
            (r#"{"port":65536.0}"#, 0, "65536"),
            (r#"{"port":-2147483648.9}"#, 0, "-2147483648.9"),
            (r#"{"port":"010"}"#, 8, r#""010""#),
            (r#"{"port":" 0x10"}"#, 16, r#"" 0x10""#),
            (r#"{"port":"1e1"}"#, 10, r#""1e1""#),
            (r#"{"port":3.9,"port":null}"#, 3, "3.9"),
            (r#"{"port\u0000suffix":false}"#, 0, "false"),
            (r#"{"port":true,"ignored":1e309}"#, 1, "true"),
            ("{\"port\":\"\t0\"}", 0, r#""\t0""#),
            ("{\"port\":0}\0trailing", 0, "0"),
        ] {
            assert_eq!(
                parse_port(body.as_bytes()),
                Ok((port, echo.into())),
                "{body}"
            );
        }
        for (body, error) in [
            ("", BAD_JSON),
            (r#"{"port":2,"ignored":"\ud800"}"#, BAD_JSON),
            (r#"{"port":null,"port":1}"#, REQUIRED),
            ("null", REQUIRED),
            ("[]", INTERNAL),
            (r#"{"port":2147483648}"#, INTERNAL),
            (r#"{"port":1e309}"#, INTERNAL),
            (r#"{"port":"1 "}"#, INTERNAL),
        ] {
            assert_eq!(parse_port(body.as_bytes()), Err(error), "{body}");
        }
    }
}
