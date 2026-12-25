use crate::profile;
use axum::Json;
use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use subtle::ConstantTimeEq;

// Hemlock tests string.length (Unicode code points), not Content-Length.
// Cap collection even for chunked bodies before checking the decoded length.
const TOKEN_BODY_LIMIT: usize = 1_048_576;
const MAX_BODY_BYTES: usize = 4 * (TOKEN_BODY_LIMIT - 1);

/// The derived download credential v0.9.7 accepts as `?token=` on the
/// blob route: lowercase hex SHA-256 of the shared secret.
pub fn peer_token(secret: &[u8]) -> String {
    Sha256::digest(secret)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[derive(Clone)]
pub struct Auth(Option<[u8; 32]>, Option<[u8; 32]>);

impl Auth {
    pub fn new(secret: Option<&OsStr>) -> Self {
        let secret = secret.filter(|s| !s.is_empty());
        Self(
            secret.map(|s| Sha256::digest(s.as_encoded_bytes()).into()),
            secret.map(|s| Sha256::digest(peer_token(s.as_encoded_bytes())).into()),
        )
    }

    /// `query`: also accept v0.9.7's `token=<sha256 hex>` query member. Only
    /// the `/models/` blob prefix route sets it.
    pub(crate) async fn authorize(&self, req: Request, query: bool) -> Option<Request> {
        let Some(expected) = &self.0 else {
            return Some(req);
        };
        let matches = |token: &[u8]| bool::from(expected.ct_eq(&Sha256::digest(token)));
        // v0.9.7 splits the raw query on '&' and compares each `token=` value
        // verbatim (no percent-decoding).
        if query
            && let (Some(derived), Some(qs)) = (&self.1, req.uri().query())
            && qs.split('&').any(|kv| {
                kv.strip_prefix("token=").is_some_and(|tok| {
                    !tok.is_empty() && bool::from(derived.ct_eq(&Sha256::digest(tok.as_bytes())))
                })
            })
        {
            return Some(req);
        }

        // The reference parser trims HTTP whitespace and keeps the last header.
        if req
            .headers()
            .get_all(header::AUTHORIZATION)
            .iter()
            .next_back()
            .and_then(|value| value.as_bytes().trim_ascii().strip_prefix(b"Bearer "))
            .is_some_and(matches)
        {
            return Some(req);
        }

        let (parts, body) = req.into_parts();
        let bytes = to_bytes(body, MAX_BODY_BYTES).await.ok()?;
        let json = std::str::from_utf8(&bytes).ok()?;
        if json.is_empty() || json.chars().count() >= TOKEN_BODY_LIMIT {
            return None;
        }
        let token = profile::legacy_field_text(json, "_auth_token")?;
        // Replay the original bytes, including duplicate keys and number spellings.
        matches(token.as_bytes()).then(|| Request::from_parts(parts, Body::from(bytes)))
    }
}

/// The 401 answer. hyper writes the canonical status line `401 Unauthorized`;
/// v0.9.7's `status_text` has no 401 entry and writes `401 OK`. No v0.9.7
/// client reads the reason phrase (the CP and the peer pulls read the code).
pub fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, r#"Bearer realm="witchgrid""#)],
        Json(json!({"error": "unauthorized"})),
    )
        .into_response()
}

pub async fn check(State(auth): State<Auth>, req: Request, next: Next) -> Response {
    match auth.authorize(req, false).await {
        Some(req) => next.run(req).await,
        None => unauthorized(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Settings, WriteJson};
    use axum::extract::FromRequest;

    fn auth(secret: &str) -> Auth {
        Auth::new(Some(OsStr::new(secret)))
    }

    fn request(header: Option<&str>, body: impl Into<Body>) -> Request {
        let mut builder = Request::builder().header("content-type", "application/json");
        if let Some(value) = header {
            builder = builder.header("authorization", value);
        }
        builder.body(body.into()).unwrap()
    }

    #[test]
    fn unauthorized_uses_the_canonical_reason_phrase() {
        let response = unauthorized();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(response.status().canonical_reason(), Some("Unauthorized"));
        // No override: hyper writes the canonical phrase, not v0.9.7's "OK".
        assert!(
            response
                .extensions()
                .get::<hyper::ext::ReasonPhrase>()
                .is_none()
        );
        assert_eq!(
            response.headers()[header::WWW_AUTHENTICATE],
            r#"Bearer realm="witchgrid""#
        );
    }

    #[tokio::test]
    async fn only_unset_and_empty_disable_auth() {
        for disabled in [Auth::new(None), auth("")] {
            assert!(
                disabled
                    .authorize(request(None, "{"), false)
                    .await
                    .is_some()
            );
        }
        assert!(
            auth(" ")
                .authorize(request(None, ""), false)
                .await
                .is_none()
        );
        let mut req = request(None, "");
        *req.uri_mut() = "/settings?token=test&_auth_token=test".parse().unwrap();
        assert!(auth("test").authorize(req, false).await.is_none());
    }

    #[tokio::test]
    async fn query_token_is_the_derived_digest_and_only_when_enabled() {
        let digest = peer_token(b"test");
        assert_eq!(
            digest,
            "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
        );
        let target = |q: &str| {
            let mut req = request(None, "");
            *req.uri_mut() = format!("/models/m/blob?{q}").parse().unwrap();
            req
        };
        let auth = auth("test");
        for ok in [
            format!("token={digest}"),
            format!("a=1&token={digest}"),
            format!("token=x&token={digest}"),
        ] {
            assert!(auth.authorize(target(&ok), true).await.is_some(), "{ok}");
            assert!(auth.authorize(target(&ok), false).await.is_none(), "{ok}");
        }
        for bad in [
            "token=test".to_owned(),
            "token=".to_owned(),
            format!("token={}", digest.to_uppercase()),
            format!("xtoken={digest}"),
            format!("token={digest}x"),
            format!("token=%39{}", &digest[1..]),
        ] {
            assert!(auth.authorize(target(&bad), true).await.is_none(), "{bad}");
        }
        let mut req = target("a=1");
        *req.uri_mut() = "/models/m/blob".parse().unwrap();
        assert!(auth.authorize(req, true).await.is_none());
        assert!(Auth::new(None).authorize(target(""), true).await.is_some());
    }

    #[tokio::test]
    async fn exact_bearer_bypasses_body_checks() {
        let auth = auth("test");
        for bad in [
            "test",
            "bearer test",
            "Bearer",
            "Bearer ",
            "Bearer  test",
            "Bearer\ttest",
            "Bearer Test",
            "Bearer testx",
            "Basic test",
        ] {
            assert!(
                auth.authorize(request(Some(bad), ""), false)
                    .await
                    .is_none()
            );
        }
        let mut req = request(Some("Bearer test"), "invalid");
        req.headers_mut()
            .append(header::AUTHORIZATION, "Bearer wrong".parse().unwrap());
        assert!(auth.authorize(req, false).await.is_none());
        let mut req = request(Some("Bearer wrong"), vec![0xff; MAX_BODY_BYTES + 1]);
        req.headers_mut()
            .append(header::AUTHORIZATION, "Bearer test".parse().unwrap());
        assert!(auth.authorize(req, false).await.is_some());
    }

    #[tokio::test]
    async fn fallback_requires_a_complete_object_with_a_matching_top_level_member() {
        let auth = auth("test");
        for denied in [
            "",
            "null",
            "{}",
            r#"["test"]"#,
            r#"{"nested":{"_auth_token":"test"}}"#,
            r#"{"_auth_token":null}"#,
            r#"{"_auth_token":"wrong"}"#,
            r#"{"_auth_token":"wrong","_auth_token":"test"}"#,
            r#"{"_auth_token":"test""#,
            r#"{"_auth_token":"test"}x"#,
        ] {
            assert!(auth.authorize(request(None, denied), false).await.is_none());
        }
        for accepted in [
            r#"{"_auth_tok\u0065n":"t\u0065st"}"#,
            r#"{"_auth_token\u0000suffix":"test"}"#,
            r#"{"_auth_token":"test","_auth_token":"wrong"}"#,
        ] {
            assert!(
                auth.authorize(request(Some("Bearer wrong"), accepted), false)
                    .await
                    .is_some()
            );
        }
    }

    #[tokio::test]
    async fn fallback_follows_hemlock_token_concatenation() {
        for (secret, value) in [
            ("42", "42"),
            ("true", "true"),
            ("1.0", "1e0"),
            ("[1,2]", "[1, 2]"),
            (r#"{"a":1}"#, r#"{ "a": 1 }"#),
        ] {
            let json = format!(r#"{{"_auth_token":{value}}}"#);
            assert!(
                auth(secret)
                    .authorize(request(None, json), false)
                    .await
                    .is_some()
            );
        }
        assert!(
            auth("null")
                .authorize(request(None, r#"{"_auth_token":null}"#), false)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn fallback_limit_counts_unicode_code_points() {
        let auth = auth("test");
        let prefix = r#"{"_auth_token":"test","pad":""#;
        let suffix = r#""}"#;
        for pad in ['x', 'é', '😀'] {
            for length in [TOKEN_BODY_LIMIT - 1, TOKEN_BODY_LIMIT, TOKEN_BODY_LIMIT + 1] {
                let padding = pad.to_string().repeat(length - prefix.len() - suffix.len());
                let body = format!("{prefix}{padding}{suffix}");
                assert_eq!(body.chars().count(), length);
                assert_eq!(
                    auth.authorize(request(None, body), false).await.is_some(),
                    length < TOKEN_BODY_LIMIT
                );
            }
        }
        assert!(
            auth.authorize(request(None, vec![b' '; MAX_BODY_BYTES + 1]), false)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn fallback_replays_exact_bytes_for_write_json() {
        let raw = br#"  {"_auth_token":"test","auto_restart":false,"ignored":[-0.0,1e-07,{"x":1,"\u0078":2}]}  "#;
        let req = auth("test")
            .authorize(request(None, &raw[..]), false)
            .await
            .unwrap();
        let (parts, body) = req.into_parts();
        let bytes = to_bytes(body, raw.len()).await.unwrap();
        assert_eq!(&bytes[..], raw);
        let req = Request::from_parts(parts, Body::from(bytes));
        let error = WriteJson::<Settings>::from_request(req, &())
            .await
            .err()
            .unwrap();
        assert_eq!(error.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            to_bytes(error.into_body(), 100).await.unwrap(),
            "duplicate JSON object key"
        );
    }
}
