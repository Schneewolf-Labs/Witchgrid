use crate::{Result, supervisor::Supervisor};
use axum::body::Body;
use axum::http::{HeaderValue, Request, header};
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use std::env;
use std::ffi::OsStr;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::time::timeout;

const BOOT_TIMEOUT: Duration = Duration::from_secs(2);

// Accept only literal loopback origins. Build the destination from the
// parsed address so the client never has to resolve a name or parse userinfo.
fn loopback(url: &str) -> Option<SocketAddr> {
    let addr: SocketAddr = url.strip_prefix("http://")?.parse().ok()?;
    (addr.ip().is_loopback() && addr.port() != 0 && !url.contains('%')).then_some(addr)
}

fn boot_request(agent: &Supervisor, cp_url: &OsStr) -> Result<Request<Body>> {
    let cp = cp_url.to_str().and_then(loopback).ok_or("invalid CP URL")?;
    let agent_url = env::var("WITCHGRID_AGENT_URL")?;
    loopback(&agent_url).ok_or("invalid agent URL")?;
    let hostname = env::var("HOSTNAME").unwrap_or_default();
    let hostname = match hostname.trim() {
        "" => "unknown",
        name => name,
    };
    let mut payload = agent.boot_registration(hostname, &agent_url)?;
    let mut request = Request::post(format!("http://{cp}/register"))
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(secret) = env::var_os("WITCHGRID_SHARED_SECRET").filter(|s| !s.is_empty()) {
        // An unrepresentable credential must never become an anonymous POST.
        let secret = secret.to_str().ok_or("invalid secret encoding")?;
        let mut bearer = HeaderValue::from_str(&format!("Bearer {secret}"))?;
        bearer.set_sensitive(true);
        request = request.header(header::AUTHORIZATION, bearer);
        payload["_auth_token"] = secret.into();
    }
    Ok(request.body(Body::from(serde_json::to_vec(&payload)?))?)
}

pub async fn register_with_cp(agent: &Supervisor) {
    let Some(cp_url) = env::var_os("WITCHGRID_CP_URL").filter(|s| !s.is_empty()) else {
        return; // Standalone offline mode.
    };
    let Ok(request) = boot_request(agent, &cp_url) else {
        eprintln!("[register] cannot build loopback registration, continuing");
        return;
    };

    // A direct, single HTTP request. Never follow a redirect with credentials
    // or read/log a CP response body (it could echo the token).
    let client = Client::builder(TokioExecutor::new())
        .retry_canceled_requests(false)
        .build_http();
    match timeout(BOOT_TIMEOUT, client.request(request)).await {
        Ok(Ok(response)) if response.status().is_success() => {}
        Ok(Ok(response)) => eprintln!("[register] CP returned {}", response.status().as_u16()),
        Ok(Err(_)) => eprintln!("[register] request failed, continuing"),
        Err(_) => eprintln!("[register] request timed out, continuing"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_literal_loopback_http_origins_with_ports_are_accepted() {
        for url in ["http://127.0.0.1:8765", "http://[::1]:8765"] {
            assert!(loopback(url).is_some());
        }
        for url in [
            "http://127.0.0.1",
            "http://127.0.0.1:0",
            "http://localhost:8765",
            "http://192.0.2.1:8765",
            "http://[2001:db8::1]:8765",
            "http://[::1%2]:8765",
            "http://127.0.0.1:8765@example.com:80",
            "http://user@127.0.0.1:8765",
            "http://127.0.0.1:8765/path",
            "http://127.0.0.1:8765?key=value",
            "http://127.0.0.1:8765#fragment",
            "https://127.0.0.1:8765",
        ] {
            assert!(loopback(url).is_none(), "{url}");
        }
    }
}
