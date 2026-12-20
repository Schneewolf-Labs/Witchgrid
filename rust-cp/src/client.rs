//! Minimal outbound HTTP/1.1 client for CP→agent RPC and workload probes.
//!
//! The release uses curl (`cp_get_fast`: 3 s connect, 6 s total) for the
//! `/services` fan-out and libwebsockets (`cp_post_json`, 60 s; `get`, 5 s)
//! for stop and readiness. Requests here are `Connection: close`, carry a
//! Content-Length body, accept Content-Length, chunked or close-delimited
//! responses, and never follow redirects. Only `http://` URLs are
//! supported; the release topology uses plain HTTP on the LAN.

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

/// Upper bound on a buffered response. Agent listings are small.
const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub body: String,
}

#[derive(Debug, Clone, Copy)]
pub struct Timeouts {
    pub connect: Duration,
    pub total: Duration,
}

/// `cp_get_fast`: dashboard and `/services` fan-out budget.
pub const FAST: Timeouts = Timeouts {
    connect: Duration::from_secs(3),
    total: Duration::from_secs(6),
};
/// `CP_AGENT_TIMEOUT_MS` (60 s) for agent RPC.
pub const AGENT_RPC: Timeouts = Timeouts {
    connect: Duration::from_secs(60),
    total: Duration::from_secs(60),
};
/// Hemlock `@stdlib/http.get` default (5 s) used by one-shot readiness.
pub const PROBE: Timeouts = Timeouts {
    connect: Duration::from_secs(5),
    total: Duration::from_secs(5),
};

struct Target {
    host: String,
    port: u16,
    authority: String,
    path: String,
}

fn parse_url(url: &str) -> Result<Target, String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| "Invalid URL format".to_owned())?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    let mut path = rest[end..].split('#').next().unwrap_or("").to_owned();
    if path.is_empty() {
        path = "/".to_owned();
    } else if path.starts_with('?') {
        path.insert(0, '/');
    }
    let hostport = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let (host, port) = if let Some(bracketed) = hostport.strip_prefix('[') {
        let (host, after) = bracketed
            .split_once(']')
            .ok_or_else(|| "Invalid URL format".to_owned())?;
        let port = match after.strip_prefix(':') {
            Some(p) => p.parse().map_err(|_| "Invalid URL format".to_owned())?,
            None if after.is_empty() => 80,
            None => return Err("Invalid URL format".to_owned()),
        };
        (host.to_owned(), port)
    } else {
        match hostport.rsplit_once(':') {
            Some((host, p)) => (
                host.to_owned(),
                p.parse().map_err(|_| "Invalid URL format".to_owned())?,
            ),
            None => (hostport.to_owned(), 80),
        }
    };
    if host.is_empty() || path.bytes().any(|b| b <= b' ' || b == 0x7f) {
        return Err("Invalid URL format".to_owned());
    }
    Ok(Target {
        host,
        port,
        authority: hostport.to_owned(),
        path,
    })
}

pub async fn request(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
    timeouts: Timeouts,
) -> Result<Response, String> {
    let target = parse_url(url)?;
    timeout(timeouts.total, async {
        let stream = timeout(
            timeouts.connect,
            TcpStream::connect((target.host.as_str(), target.port)),
        )
        .await
        .map_err(|_| "connect timed out".to_owned())?
        .map_err(|e| format!("connect failed: {e}"))?;
        exchange(stream, method, &target, headers, body).await
    })
    .await
    .map_err(|_| "request timed out".to_owned())?
}

async fn exchange(
    mut stream: TcpStream,
    method: &str,
    target: &Target,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> Result<Response, String> {
    let mut head = format!(
        "{method} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nAccept: */*\r\n",
        target.path, target.authority
    );
    for (name, value) in headers {
        if name.contains(['\r', '\n']) || value.contains(['\r', '\n']) {
            return Err("invalid header".to_owned());
        }
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(body) = body {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    stream
        .write_all(head.as_bytes())
        .await
        .map_err(|e| format!("write failed: {e}"))?;
    if let Some(body) = body {
        stream
            .write_all(body.as_bytes())
            .await
            .map_err(|e| format!("write failed: {e}"))?;
    }
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        if let Some(response) = parse_response(&buffer, method, false)? {
            return Ok(response);
        }
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|e| format!("read failed: {e}"))?;
        if n == 0 {
            return parse_response(&buffer, method, true)?
                .ok_or_else(|| "connection closed before a complete response".to_owned());
        }
        if buffer.len() + n > MAX_RESPONSE_BYTES {
            return Err("response too large".to_owned());
        }
        buffer.extend_from_slice(&chunk[..n]);
    }
}

/// Parse a buffered response. Returns `None` while more bytes are needed.
fn parse_response(buffer: &[u8], method: &str, eof: bool) -> Result<Option<Response>, String> {
    let Some(header_end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") else {
        return if eof {
            Err("malformed response".to_owned())
        } else {
            Ok(None)
        };
    };
    let head = std::str::from_utf8(&buffer[..header_end]).map_err(|_| "malformed response")?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let mut parts = status_line.split(' ');
    if !parts.next().unwrap_or("").starts_with("HTTP/") {
        return Err("malformed status line".to_owned());
    }
    let status: u16 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| "malformed status line".to_owned())?;
    let mut length = None;
    let mut chunked = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            length = Some(value.parse::<usize>().map_err(|_| "bad content-length")?);
        } else if name.eq_ignore_ascii_case("transfer-encoding")
            && value.to_ascii_lowercase().contains("chunked")
        {
            chunked = true;
        }
    }
    let rest = &buffer[header_end + 4..];
    let no_body =
        method == "HEAD" || status == 204 || status == 304 || (100..200).contains(&status);
    let body: Vec<u8> = if no_body {
        Vec::new()
    } else if chunked {
        match decode_chunked(rest)? {
            Some(body) => body,
            None if eof => return Err("truncated chunked body".to_owned()),
            None => return Ok(None),
        }
    } else if let Some(length) = length {
        if rest.len() < length {
            return if eof {
                Err("truncated body".to_owned())
            } else {
                Ok(None)
            };
        }
        rest[..length].to_vec()
    } else if eof {
        rest.to_vec()
    } else {
        return Ok(None);
    };
    Ok(Some(Response {
        status,
        body: String::from_utf8_lossy(&body).into_owned(),
    }))
}

fn decode_chunked(mut data: &[u8]) -> Result<Option<Vec<u8>>, String> {
    let mut out = Vec::new();
    loop {
        let Some(line_end) = data.windows(2).position(|w| w == b"\r\n") else {
            return Ok(None);
        };
        let size_text = std::str::from_utf8(&data[..line_end]).map_err(|_| "bad chunk size")?;
        let size_text = size_text.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16).map_err(|_| "bad chunk size")?;
        data = &data[line_end + 2..];
        if size == 0 {
            return Ok(Some(out));
        }
        if data.len() < size + 2 {
            return Ok(None);
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size + 2..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_parsing() {
        let t = parse_url("http://10.0.0.5:8766/services").unwrap();
        assert_eq!(
            (t.host.as_str(), t.port, t.path.as_str()),
            ("10.0.0.5", 8766, "/services")
        );
        let t = parse_url("http://node//services").unwrap();
        assert_eq!(
            (t.host.as_str(), t.port, t.path.as_str()),
            ("node", 80, "//services")
        );
        let t = parse_url("http://[::1]:9/x?y").unwrap();
        assert_eq!(
            (t.host.as_str(), t.port, t.path.as_str()),
            ("::1", 9, "/x?y")
        );
        assert!(parse_url("/services").is_err());
        assert!(parse_url("https://h/services").is_err());
        assert!(parse_url("http://h:notaport/").is_err());
    }

    #[test]
    fn response_framing() {
        let full = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n[]";
        assert_eq!(
            parse_response(full, "GET", false).unwrap(),
            Some(Response {
                status: 200,
                body: "[]".into()
            })
        );
        assert_eq!(
            parse_response(&full[..full.len() - 1], "GET", false).unwrap(),
            None
        );
        let chunked =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n[1\r\n1\r\n]\r\n0\r\n\r\n";
        assert_eq!(
            parse_response(chunked, "GET", false).unwrap().unwrap().body,
            "[1]"
        );
        let close = b"HTTP/1.0 503 X\r\n\r\nbusy";
        assert_eq!(parse_response(close, "GET", false).unwrap(), None);
        assert_eq!(
            parse_response(close, "GET", true).unwrap().unwrap().status,
            503
        );
        let empty = b"HTTP/1.1 204 No Content\r\n\r\n";
        assert_eq!(
            parse_response(empty, "POST", false).unwrap().unwrap().body,
            ""
        );
    }
}
