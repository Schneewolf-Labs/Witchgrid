//! CP startup configuration, read from the same environment variables as
//! v0.9.7 `cp/cp.hml` (`main`, `resolve_data_path`, module-level `let`s).

use std::path::PathBuf;

/// Wire version reported by `/healthz`. The Rust CP targets the v0.9.7
/// contract, so it reports the version whose behavior it reproduces.
pub const WITCHGRID_VERSION: &str = "0.9.7";

pub const DB_NAME: &str = "witchgrid.db";
pub const DEFAULT_HOST: &str = "0.0.0.0";
pub const DEFAULT_PORT: u16 = 8765;
pub const DEFAULT_STALE_NODE_SECONDS: i64 = 90;
pub const DEFAULT_MEASURE_MIN_UPTIME_S: i64 = 45;

#[derive(Clone, Debug)]
pub struct Config {
    pub host: String,
    pub port: u16,
    /// `WITCHGRID_DATA_DIR` with trailing slashes removed, or `None` for the
    /// historical CWD-relative `witchgrid.db`.
    pub data_dir: Option<PathBuf>,
    pub stale_node_seconds: i64,
    pub measure_min_uptime_s: i64,
    pub auth: AuthConfig,
    /// `PATH` used to find `curl` for the HuggingFace routes. `None` (the
    /// only value the binary uses) inherits the CP's own `PATH`, as the
    /// release's `exec_argv` does; tests point it at a fake `curl`.
    pub curl_search_path: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct AuthConfig {
    /// Empty disables auth (legacy LAN mode).
    pub shared_secret: String,
    pub protect_read: bool,
    pub protect_inference: bool,
}

impl Config {
    /// Path of the sqlite database: `$WITCHGRID_DATA_DIR/witchgrid.db`, or
    /// `witchgrid.db` relative to the working directory.
    pub fn db_path(&self) -> PathBuf {
        match &self.data_dir {
            Some(dir) => dir.join(DB_NAME),
            None => PathBuf::from(DB_NAME),
        }
    }

    /// Read configuration through `lookup` (normally `std::env::var`).
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let nonempty = |name: &str| lookup(name).filter(|value| !value.is_empty());
        let port = match nonempty("WITCHGRID_CP_PORT") {
            None => DEFAULT_PORT,
            Some(raw) => raw
                .trim()
                .parse()
                .map_err(|_| format!("WITCHGRID_CP_PORT is not a valid port: {raw:?}"))?,
        };
        let int = |name: &str, default: i64| -> Result<i64, String> {
            match nonempty(name) {
                None => Ok(default),
                Some(raw) => raw
                    .trim()
                    .parse()
                    .map_err(|_| format!("{name} is not an integer: {raw:?}")),
            }
        };
        let data_dir = nonempty("WITCHGRID_DATA_DIR").map(|dir| {
            let mut trimmed = dir.as_str();
            while trimmed.len() > 1 && trimmed.ends_with('/') {
                trimmed = &trimmed[..trimmed.len() - 1];
            }
            PathBuf::from(trimmed)
        });
        let truthy = |name: &str| {
            lookup(name).is_some_and(|value| {
                matches!(
                    value.trim().to_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
        };
        Ok(Config {
            host: nonempty("WITCHGRID_CP_HOST").unwrap_or_else(|| DEFAULT_HOST.to_owned()),
            port,
            data_dir,
            stale_node_seconds: int("WITCHGRID_STALE_NODE_SECONDS", DEFAULT_STALE_NODE_SECONDS)?,
            measure_min_uptime_s: int(
                "WITCHGRID_MEASURE_MIN_UPTIME_S",
                DEFAULT_MEASURE_MIN_UPTIME_S,
            )?,
            auth: AuthConfig {
                shared_secret: lookup("WITCHGRID_SHARED_SECRET").unwrap_or_default(),
                protect_read: truthy("WITCHGRID_AUTH_PROTECT_READ"),
                protect_inference: truthy("WITCHGRID_AUTH_PROTECT_INFERENCE"),
            },
            curl_search_path: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn config(pairs: &[(&str, &str)]) -> Result<Config, String> {
        let env: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Config::from_lookup(|name| env.get(name).cloned())
    }

    #[test]
    fn defaults_match_release() {
        let c = config(&[]).unwrap();
        assert_eq!((c.host.as_str(), c.port), ("0.0.0.0", 8765));
        assert_eq!(c.db_path(), PathBuf::from("witchgrid.db"));
        assert_eq!(c.stale_node_seconds, 90);
        assert_eq!(c.measure_min_uptime_s, 45);
        assert!(c.auth.shared_secret.is_empty());
        assert!(!c.auth.protect_read && !c.auth.protect_inference);
    }

    #[test]
    fn overrides_and_trailing_slashes() {
        let c = config(&[
            ("WITCHGRID_CP_HOST", "127.0.0.1"),
            ("WITCHGRID_CP_PORT", "9000"),
            ("WITCHGRID_DATA_DIR", "/srv/wg///"),
            ("WITCHGRID_STALE_NODE_SECONDS", "5"),
            ("WITCHGRID_SHARED_SECRET", "s"),
            ("WITCHGRID_AUTH_PROTECT_READ", " YES "),
            ("WITCHGRID_AUTH_PROTECT_INFERENCE", "0"),
        ])
        .unwrap();
        assert_eq!((c.host.as_str(), c.port), ("127.0.0.1", 9000));
        assert_eq!(c.db_path(), PathBuf::from("/srv/wg/witchgrid.db"));
        assert_eq!(c.stale_node_seconds, 5);
        assert!(c.auth.protect_read && !c.auth.protect_inference);
        // Empty values fall back to defaults, as in the release.
        let c = config(&[("WITCHGRID_CP_HOST", ""), ("WITCHGRID_CP_PORT", "")]).unwrap();
        assert_eq!((c.host.as_str(), c.port), ("0.0.0.0", 8765));
        assert!(config(&[("WITCHGRID_CP_PORT", "http")]).is_err());
    }
}
