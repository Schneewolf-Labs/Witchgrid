//! CP→agent RPC helpers matching v0.9.7 `cp/cp.hml`:
//! `cp_post_json` (POST, `json_tree` copy plus `_auth_token`, 60 s),
//! `cp_put_json` (PUT, same body rule, 60 s), `cp_get` (GET, 60 s) and
//! `cp_get_fast` (GET, 3 s connect / 6 s total). GETs carry only the
//! bearer header; writes carry the bearer and `_auth_token`, except
//! [`send_raw`] (the llama_cpp proxy's non-object bodies, C79 #29), which
//! sends its body untouched with the bearer alone.

use crate::App;
use crate::client::{self, Timeouts};
use crate::hjson::HValue;

fn bearer(app: &App) -> Option<String> {
    let secret = &app.config.auth.shared_secret;
    (!secret.is_empty()).then(|| format!("Bearer {secret}"))
}

/// `cp_post_body`: rebuild the value key by key, then add `_auth_token`
/// when a secret is set. Assigning into a non-object throws, which the
/// release callers turn into `502 agent unreachable`.
pub fn post_body(app: &App, data: &HValue) -> Result<String, String> {
    let mut payload = data.json_tree();
    let secret = &app.config.auth.shared_secret;
    if !secret.is_empty() && payload != HValue::Null {
        payload.set("_auth_token", HValue::Str(secret.clone()))?;
    }
    Ok(payload.stringify())
}

/// `cp_post_json` / `cp_put_json` with any method: the [`post_body`] of
/// `data`, the bearer, 60 s.
pub async fn send_json(
    app: &App,
    method: &str,
    url: &str,
    data: &HValue,
) -> Result<client::Response, String> {
    let body = post_body(app, data)?;
    send_raw(app, method, url, Some(&body)).await
}

/// `method` with `body` sent as it is (JSON content type when there is
/// one) and the bearer, 60 s: never an `_auth_token` in the body (C79,
/// #29). Agents check the bearer header before any body token.
pub async fn send_raw(
    app: &App,
    method: &str,
    url: &str,
    body: Option<&str>,
) -> Result<client::Response, String> {
    let auth = bearer(app);
    let mut headers = Vec::new();
    if body.is_some() {
        headers.push(("Content-Type", "application/json"));
    }
    if let Some(auth) = auth.as_deref() {
        headers.push(("Authorization", auth));
    }
    client::request(
        method,
        url,
        &headers,
        body,
        client::AGENT_RPC,
        client::Reach::Lan,
    )
    .await
}

/// `cp_post_json`.
pub async fn post_json(app: &App, url: &str, data: &HValue) -> Result<client::Response, String> {
    send_json(app, "POST", url, data).await
}

/// `cp_put_json`.
pub async fn put_json(app: &App, url: &str, data: &HValue) -> Result<client::Response, String> {
    send_json(app, "PUT", url, data).await
}

/// `GET` with the bearer within `timeouts`.
pub async fn get_with(
    app: &App,
    url: &str,
    timeouts: Timeouts,
) -> Result<client::Response, String> {
    let auth = bearer(app);
    let headers: Vec<(&str, &str)> = auth
        .as_deref()
        .map(|v| vec![("Authorization", v)])
        .unwrap_or_default();
    client::request("GET", url, &headers, None, timeouts, client::Reach::Lan).await
}

/// `cp_get` (60 s budget).
pub async fn get(app: &App, url: &str) -> Result<client::Response, String> {
    get_with(app, url, client::AGENT_RPC).await
}

/// `cp_get_fast` (3 s connect, 6 s total).
pub async fn get_fast(app: &App, url: &str) -> Result<client::Response, String> {
    get_with(app, url, client::FAST).await
}

pub fn is_2xx(response: &client::Response) -> bool {
    (200..300).contains(&response.status)
}
