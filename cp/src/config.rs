//! CP startup configuration, read from the same environment variables as
//! v0.9.7 `cp/cp.hml` (`main`, `resolve_data_path`, module-level `let`s).

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// The crate's real version (C30 reversed, issue #72): the one source for
/// every version this CP reports (`/healthz`, `/api/config`, MCP
/// `serverInfo`, `witchgrid_build_info`, the startup log, `--version`).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// What `/ui/nodes` compares each node's `agent_version` with for its
/// "version drift" badge: the v0.9.7 release string, deliberately not this
/// CP's `VERSION` (Oxana's call, 2026-12-23; a redesign is a follow-up to #72).
/// v0.9.7 compares with its own `WITCHGRID_VERSION` (`cp/dashboard.hml`
/// render_nodes). Fleets are mixed during the swap: with `VERSION` here
/// every v0.9.7 agent would get a false drift badge, and the
/// `fleet_interop.py` contract (drift badges == Rust agents, on both CPs)
/// would break. So Hemlock agents keep the release's reference; Rust agents
/// are compared with `VERSION` (C88, #70, [`AGENT_PREFIX`]).
pub const DRIFT_REFERENCE_VERSION: &str = "0.9.7";

/// The `agent_version` prefix an agent reports before its crate version
/// (`witchgrid-agent/<version>`). `/ui/nodes` compares such an agent with
/// this CP's `VERSION`, not with [`DRIFT_REFERENCE_VERSION`].
pub const AGENT_PREFIX: &str = "witchgrid-agent/";

/// Legacy prefix reported by early Rust agent builds before crate promotion
/// (`witchgrid-rust-agent/<version>`). Recognized alongside [`AGENT_PREFIX`]
/// so running nodes upgrade without false version-drift badges.
pub const LEGACY_RUST_AGENT_PREFIX: &str = "witchgrid-rust-agent/";

/// `--version` output: `witchgrid-cp <VERSION>`, newline-terminated.
pub fn version_line() -> String {
    format!("{} {VERSION}\n", env!("CARGO_PKG_NAME"))
}

/// Whether argv asks for `--version` (exactly one argument, `--version`).
pub fn wants_version<S: AsRef<std::ffi::OsStr>>(args: &[S]) -> bool {
    args.len() == 2 && args[1].as_ref() == "--version"
}

pub const DB_NAME: &str = "witchgrid.db";
/// v0.9.7 `curl_auth_cfg_path`: the 0600 curl config (`header =
/// "Authorization: Bearer …"`) the release rewrites in the data directory
/// at every boot with a secret (and removes without one), so its `curl`
/// fan-outs (`cp_get_fast`) pass the bearer with `-K` instead of argv.
pub const CURL_AUTH_CFG: &str = "curl_auth.cfg";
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
        self.data_path(DB_NAME)
    }

    /// v0.9.7 `resolve_data_path`: `name` inside `WITCHGRID_DATA_DIR`, or
    /// relative to the working directory.
    pub fn data_path(&self, name: &str) -> PathBuf {
        match &self.data_dir {
            Some(dir) => dir.join(name),
            None => PathBuf::from(name),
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

/// Startup handling of [`CURL_AUTH_CFG`]. The Rust CP makes every agent
/// call in-process (the bearer never reaches an argv), so it has no use
/// for the file and never writes the secret to disk. Safer deviation from
/// v0.9.7, which keeps the file (0600) for as long as a secret is set: any
/// copy left by an earlier v0.9.7 run (possibly holding an old secret) is
/// removed, with or without a secret; v0.9.7 itself removes it without one
/// and rewrites it at its next boot with one, so rollback is unaffected.
/// A directory of that name is left alone. Returns the line to log.
pub fn retire_curl_auth_cfg(path: &Path) -> Option<String> {
    let shown = path.display();
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => Some(format!("[auth] could not inspect {shown}: {error}")),
        Ok(meta) if meta.is_dir() => {
            Some(format!("[auth] left {shown} in place: it is a directory"))
        }
        Ok(_) => Some(match std::fs::remove_file(path) {
            Ok(()) => format!(
                "[auth] removed {shown}: the v0.9.7 curl auth config is not used by the Rust CP, \
                 which passes the bearer in-process"
            ),
            Err(error) => format!("[auth] could not remove {shown}: {error}"),
        }),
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

    #[test]
    fn curl_auth_cfg_is_resolved_like_the_db_and_retired() {
        let c = config(&[("WITCHGRID_DATA_DIR", "/srv/wg/")]).unwrap();
        assert_eq!(
            c.data_path(CURL_AUTH_CFG),
            PathBuf::from("/srv/wg/curl_auth.cfg")
        );
        assert_eq!(
            config(&[]).unwrap().data_path(CURL_AUTH_CFG),
            PathBuf::from("curl_auth.cfg")
        );

        let dir =
            std::env::temp_dir().join(format!("witchgrid-cp-curl-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(CURL_AUTH_CFG);
        // Absent: nothing to do, nothing logged.
        assert_eq!(retire_curl_auth_cfg(&path), None);
        // A v0.9.7 copy (0600, the bearer inside): removed.
        std::fs::write(&path, "header = \"Authorization: Bearer old\"\n").unwrap();
        let line = retire_curl_auth_cfg(&path).unwrap();
        assert!(line.starts_with("[auth] removed "), "{line}");
        assert!(!path.exists());
        // A dangling symlink is removed, not followed.
        std::os::unix::fs::symlink(dir.join("elsewhere"), &path).unwrap();
        assert!(
            retire_curl_auth_cfg(&path)
                .unwrap()
                .starts_with("[auth] removed ")
        );
        assert!(std::fs::symlink_metadata(&path).is_err());
        // A directory is left alone.
        std::fs::create_dir(&path).unwrap();
        assert!(retire_curl_auth_cfg(&path).unwrap().contains("directory"));
        assert!(path.is_dir());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
