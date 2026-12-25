//! Shared-bearer auth, matching v0.9.7 `cp/cp.hml::cp_auth_check`.

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::config::AuthConfig;
use crate::http::Reply;

/// Route auth tier (`public: true`, `scope: "read"`, `scope: "inference"`,
/// or unflagged control surface).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
    Public,
    Read,
    Inference,
    Control,
}

/// Release limit for the `_auth_token` body fallback (`< 1048576`
/// characters). Bodies at or above it are not parsed for a token.
pub const BODY_TOKEN_LIMIT: usize = 1_048_576;

/// The body member that carries the bearer secret (release `_auth_token`).
/// The inference proxy removes it before forwarding (C73).
pub const BODY_TOKEN_KEY: &str = "_auth_token";

/// `auth_match`: `provided` must be exactly `Bearer <secret>`. Comparison
/// goes through SHA-256 so timing depends only on fixed-length digests.
pub fn auth_match(secret: &str, provided: &str) -> bool {
    if secret.is_empty() {
        return true;
    }
    let Some(raw) = provided.strip_prefix("Bearer ") else {
        return false;
    };
    Sha256::digest(raw.as_bytes()) == Sha256::digest(secret.as_bytes())
}

/// `None` when the request may proceed, `Some(401)` otherwise.
pub fn check(
    auth: &AuthConfig,
    tier: Tier,
    authorization: Option<&str>,
    body: &str,
) -> Option<Reply> {
    if auth.shared_secret.is_empty() {
        return None;
    }
    match tier {
        Tier::Public => return None,
        Tier::Read if !auth.protect_read => return None,
        Tier::Inference if !auth.protect_inference => return None,
        _ => {}
    }
    if auth_match(&auth.shared_secret, authorization.unwrap_or("")) {
        return None;
    }
    // Body fallback for Hemlock-originated POSTs (`_auth_token`).
    if !body.is_empty()
        && body.chars().count() < BODY_TOKEN_LIMIT
        && let Ok(Value::Object(payload)) = serde_json::from_str::<Value>(body)
        && let Some(token) = payload.get(BODY_TOKEN_KEY).filter(|v| !v.is_null())
    {
        let token = crate::hval::concat(token);
        if auth_match(&auth.shared_secret, &format!("Bearer {token}")) {
            return None;
        }
    }
    Some(unauthorized())
}

pub fn unauthorized() -> Reply {
    Reply::json(401, r#"{"error":"unauthorized"}"#)
        .header("www-authenticate", r#"Bearer realm="witchgrid""#)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth(read: bool) -> AuthConfig {
        AuthConfig {
            shared_secret: "s3cret".into(),
            protect_read: read,
            protect_inference: false,
        }
    }

    #[test]
    fn tiers_and_token_locations() {
        let open = AuthConfig::default();
        assert!(check(&open, Tier::Control, None, "").is_none());
        let a = auth(false);
        assert!(check(&a, Tier::Public, None, "").is_none());
        assert!(check(&a, Tier::Read, None, "").is_none());
        assert!(check(&a, Tier::Inference, None, "").is_none());
        assert!(check(&auth(true), Tier::Read, None, "").is_some());
        assert!(check(&a, Tier::Control, None, "").is_some());
        assert!(check(&a, Tier::Control, Some("Bearer s3cret"), "").is_none());
        assert!(check(&a, Tier::Control, Some("bearer s3cret"), "").is_some());
        assert!(check(&a, Tier::Control, Some("Bearer s3cret "), "").is_some());
        assert!(check(&a, Tier::Control, None, r#"{"_auth_token":"s3cret"}"#).is_none());
        assert!(check(&a, Tier::Control, None, r#"{"_auth_token":"nope"}"#).is_some());
        assert!(check(&a, Tier::Control, None, r#"[{"_auth_token":"s3cret"}]"#).is_some());
        let denied = check(&a, Tier::Control, None, "").unwrap();
        assert_eq!(denied.status, 401);
        assert_eq!(denied.body, r#"{"error":"unauthorized"}"#);
        assert!(
            denied
                .headers
                .iter()
                .any(|(k, v)| k == "www-authenticate" && v == r#"Bearer realm="witchgrid""#)
        );
    }
}
