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

#[derive(Clone)]
pub struct Auth(Option<[u8; 32]>);

impl Auth {
    pub fn new(secret: Option<&OsStr>) -> Self {
        Self(
            secret
                .filter(|s| !s.is_empty())
                .map(|s| Sha256::digest(s.as_encoded_bytes()).into()),
        )
    }

    async fn authorize(&self, req: Request) -> Option<Request> {
        let Some(expected) = &self.0 else {
            return Some(req);
        };
        let matches = |token: &[u8]| bool::from(expected.ct_eq(&Sha256::digest(token)));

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

pub async fn check(State(auth): State<Auth>, req: Request, next: Next) -> Response {
    match auth.authorize(req).await {
        Some(req) => next.run(req).await,
        None => (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, r#"Bearer realm="witchgrid""#)],
            Json(json!({"error": "unauthorized"})),
        )
            .into_response(),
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

    #[tokio::test]
    async fn only_unset_and_empty_disable_auth() {
        for disabled in [Auth::new(None), auth("")] {
            assert!(disabled.authorize(request(None, "{")).await.is_some());
        }
        assert!(auth(" ").authorize(request(None, "")).await.is_none());
        let mut req = request(None, "");
        *req.uri_mut() = "/settings?token=test&_auth_token=test".parse().unwrap();
        assert!(auth("test").authorize(req).await.is_none());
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
            assert!(auth.authorize(request(Some(bad), "")).await.is_none());
        }
        let mut req = request(Some("Bearer test"), "invalid");
        req.headers_mut()
            .append(header::AUTHORIZATION, "Bearer wrong".parse().unwrap());
        assert!(auth.authorize(req).await.is_none());
        let mut req = request(Some("Bearer wrong"), vec![0xff; MAX_BODY_BYTES + 1]);
        req.headers_mut()
            .append(header::AUTHORIZATION, "Bearer test".parse().unwrap());
        assert!(auth.authorize(req).await.is_some());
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
            assert!(auth.authorize(request(None, denied)).await.is_none());
        }
        for accepted in [
            r#"{"_auth_tok\u0065n":"t\u0065st"}"#,
            r#"{"_auth_token\u0000suffix":"test"}"#,
            r#"{"_auth_token":"test","_auth_token":"wrong"}"#,
        ] {
            assert!(
                auth.authorize(request(Some("Bearer wrong"), accepted))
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
            assert!(auth(secret).authorize(request(None, json)).await.is_some());
        }
        assert!(
            auth("null")
                .authorize(request(None, r#"{"_auth_token":null}"#))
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
                    auth.authorize(request(None, body)).await.is_some(),
                    length < TOKEN_BODY_LIMIT
                );
            }
        }
        assert!(
            auth.authorize(request(None, vec![b' '; MAX_BODY_BYTES + 1]))
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn fallback_replays_exact_bytes_for_write_json() {
        let raw = br#"  {"_auth_token":"test","auto_restart":false,"ignored":[-0.0,1e-07,{"x":1,"\u0078":2}]}  "#;
        let req = auth("test")
            .authorize(request(None, &raw[..]))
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
