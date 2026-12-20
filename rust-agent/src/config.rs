//! v0.9.7 `agent.hml` startup configuration: the same env names and
//! defaults, so a unit written for the release starts this agent unchanged.
//!
//! Resolution is pure (environment, CWD, home and the `/var/lib/witchgrid`
//! root are injected); creating directories and detecting the hostname are
//! side effects the caller performs after the process preflight.

use axum::http::Uri;
use std::ffi::OsString;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;
use witchgrid_rust_agent::inventory::linux::split_paths;

pub const DB_NAME: &str = "witchgrid-agent.db";
pub const VAR_LIB: &str = "/var/lib/witchgrid";

#[derive(Debug)]
pub struct Config {
    #[cfg_attr(not(test), allow(dead_code))]
    pub cp_url: String,
    /// `cp_url + "/register"`, the release's request target.
    pub register: Uri,
    pub agent_url: String,
    pub host: IpAddr,
    pub port: u16,
    node_id: Option<String>,
    /// The home directory as the release spells it; empty selects the
    /// `/var/lib/witchgrid` fallbacks (engine install roots included).
    pub home: PathBuf,
    pub data_dir: PathBuf,
    pub declarations: PathBuf,
    pub canonical: String,
    pub extra_dirs: Vec<String>,
    pub heartbeat: Duration,
    pub secret: Option<OsString>,
}

/// What resolution reads. Production passes the process environment.
pub struct Inputs<'a> {
    pub var: &'a dyn Fn(&str) -> Option<OsString>,
    /// The startup CWD. Relative paths resolve against it exactly once.
    pub cwd: &'a Path,
    /// HOME as set (even empty), else the passwd entry.
    pub home: Option<PathBuf>,
    pub var_lib: &'a Path,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ConfigError {
    /// v0.9.7 `require_env`: unset or empty. Exit 1, like the release.
    Missing(&'static str),
    Invalid(String),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing(name) => write!(f, "missing env: {name}"),
            Self::Invalid(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for ConfigError {}

impl Inputs<'_> {
    /// v0.9.7 `env_or`: unset and empty both select the default.
    fn get(&self, key: &str) -> Option<OsString> {
        (self.var)(key).filter(|value| !value.is_empty())
    }

    fn text(&self, key: &str) -> Result<Option<String>, ConfigError> {
        self.get(key)
            .map(|value| {
                value
                    .into_string()
                    .map_err(|_| ConfigError::Invalid(format!("{key} is not valid UTF-8")))
            })
            .transpose()
    }

    fn absolute(&self, path: impl Into<PathBuf>) -> PathBuf {
        let path = path.into();
        if path.is_absolute() {
            path
        } else {
            self.cwd.join(path)
        }
    }

    /// v0.9.7 `default_canonical_dir` / `local_services_dir` fallback.
    fn under_home(&self, home: &Path, name: &str) -> Result<String, ConfigError> {
        let home = home
            .to_str()
            .ok_or_else(|| ConfigError::Invalid("home directory is not valid UTF-8".into()))?;
        if home.is_empty() {
            let root = self
                .var_lib
                .to_str()
                .ok_or_else(|| ConfigError::Invalid("state root is not valid UTF-8".into()))?;
            return Ok(format!("{root}/{name}"));
        }
        Ok(format!("{home}/.witchgrid/{name}"))
    }
}

impl Config {
    pub fn resolve(inputs: &Inputs<'_>) -> Result<Self, ConfigError> {
        // v0.9.7 parses the heartbeat at module load, before anything else.
        let heartbeat = crate::registration::heartbeat_interval(
            &inputs
                .get("WITCHGRID_HEARTBEAT_SECONDS")
                .unwrap_or_default(),
        )
        .map_err(|error| ConfigError::Invalid(error.to_string()))?;
        let cp_url = inputs
            .text("WITCHGRID_CP_URL")?
            .ok_or(ConfigError::Missing("WITCHGRID_CP_URL"))?;
        let agent_url = inputs
            .text("WITCHGRID_AGENT_URL")?
            .ok_or(ConfigError::Missing("WITCHGRID_AGENT_URL"))?;
        let host = inputs
            .text("WITCHGRID_AGENT_HOST")?
            .unwrap_or_else(|| "0.0.0.0".into());
        // The release throws "Invalid IP address" only after opening the DB
        // and registering. Fail before any side effect instead.
        let host: IpAddr = host
            .parse()
            .map_err(|_| ConfigError::Invalid(format!("Invalid IP address: {host}")))?;
        let port = inputs
            .text("WITCHGRID_AGENT_PORT")?
            .unwrap_or_else(|| "8766".into());
        // The release parses an i32 and then binds it truncated to 16 bits.
        let port = port
            .parse::<i32>()
            .map_err(|_| ConfigError::Invalid(format!("Cannot parse '{port}' as integer")))?
            .try_into()
            .map_err(|_| {
                ConfigError::Invalid(format!("WITCHGRID_AGENT_PORT {port} is not 0-65535"))
            })?;
        let register = register_uri(&cp_url)?;
        let node_id = inputs.text("WITCHGRID_NODE_ID")?;

        let home = match inputs.home.as_deref() {
            Some(home) if home.as_os_str().is_empty() => PathBuf::new(),
            Some(home) => inputs.absolute(home),
            None => PathBuf::new(),
        };
        let data_dir = match inputs.text("WITCHGRID_DATA_DIR")? {
            // v0.9.7 `resolve_data_path` strips trailing slashes.
            Some(dir) => inputs.absolute(match dir.trim_end_matches('/') {
                "" => "/",
                trimmed => trimmed,
            }),
            None => inputs.cwd.to_owned(),
        };
        let declarations = match inputs.get("WITCHGRID_LOCAL_SERVICES") {
            Some(dir) => inputs.absolute(dir),
            None => inputs.absolute(inputs.under_home(&home, "local-services")?),
        };
        let canonical = match inputs.text("WITCHGRID_MODEL_DIR")? {
            Some(dir) => dir,
            None => inputs.under_home(&home, "models")?,
        };
        let canonical = path_text(inputs.absolute(canonical))?;
        let extra_dirs = split_paths(
            &inputs
                .text("WITCHGRID_MODEL_DIRS_EXTRA")?
                .unwrap_or_default(),
        )
        .into_iter()
        .map(|dir| path_text(inputs.absolute(dir)))
        .collect::<Result<_, _>>()?;
        Ok(Self {
            cp_url,
            register,
            agent_url,
            host,
            port,
            node_id,
            home,
            data_dir,
            declarations,
            canonical,
            extra_dirs,
            heartbeat,
            secret: inputs.get("WITCHGRID_SHARED_SECRET"),
        })
    }

    /// From the process environment, CWD and home directory.
    pub fn from_env() -> Result<Self, ConfigError> {
        let cwd = std::env::current_dir()
            .map_err(|error| ConfigError::Invalid(format!("cannot read the CWD: {error}")))?;
        Self::resolve(&Inputs {
            var: &|key| std::env::var_os(key),
            cwd: &cwd,
            // The release's homedir() returns HOME even when empty (then the
            // /var/lib fallbacks apply); std's home_dir() skips an empty HOME.
            home: std::env::var_os("HOME")
                .map(PathBuf::from)
                .or_else(std::env::home_dir),
            var_lib: Path::new(VAR_LIB),
        })
    }

    /// `WITCHGRID_NODE_ID`, else the detected hostname (v0.9.7 `main`).
    pub fn node_id(&self, hostname: &str) -> String {
        self.node_id.clone().unwrap_or_else(|| hostname.to_owned())
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join(DB_NAME)
    }
}

fn path_text(path: PathBuf) -> Result<String, ConfigError> {
    path.into_os_string()
        .into_string()
        .map_err(|_| ConfigError::Invalid("model directory is not valid UTF-8".into()))
}

/// `cp_url + "/register"` as an HTTP request target. The release also
/// speaks HTTPS through libwebsockets; this agent has no TLS client, so an
/// unusable CP URL fails at startup instead of never registering.
fn register_uri(cp_url: &str) -> Result<Uri, ConfigError> {
    let invalid = |why: &str| ConfigError::Invalid(format!("WITCHGRID_CP_URL {cp_url:?} {why}"));
    if cp_url.contains(['?', '#']) {
        return Err(invalid("must not carry a query or fragment"));
    }
    let uri: Uri = format!("{cp_url}/register")
        .parse()
        .map_err(|_| invalid("is not a URL"))?;
    if uri.scheme_str() != Some("http") {
        return Err(invalid(
            "must use http:// (no TLS client in the Rust agent)",
        ));
    }
    match uri.authority() {
        Some(authority) if !authority.as_str().contains('@') && !authority.host().is_empty() => {
            Ok(uri)
        }
        _ => Err(invalid("needs a host and no userinfo")),
    }
}

/// v0.9.7 `detect_hostname`: `hostname` from PATH, trimmed, when it exits
/// 0; otherwise "unknown".
pub fn detect_hostname() -> String {
    std::process::Command::new("hostname")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .unwrap_or_else(|| "unknown".into())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::HashMap;

    /// A resolved config with private fixture defaults plus `vars`.
    pub(crate) fn config(vars: &[(&str, &str)]) -> Config {
        resolve(vars)
    }

    const REQUIRED: [(&str, &str); 2] = [
        ("WITCHGRID_CP_URL", "http://10.0.0.10:8765"),
        ("WITCHGRID_AGENT_URL", "http://10.0.0.11:8766"),
    ];

    fn resolve_with(vars: &[(&str, &str)], home: Option<&str>) -> Result<Config, ConfigError> {
        let map: HashMap<String, OsString> = REQUIRED
            .iter()
            .chain(vars)
            .map(|(key, value)| ((*key).to_owned(), OsString::from(value)))
            .collect();
        Config::resolve(&Inputs {
            var: &|key| map.get(key).cloned(),
            cwd: Path::new("/start/cwd"),
            home: home.map(PathBuf::from),
            var_lib: Path::new("/injected/var-lib"),
        })
    }

    fn resolve(vars: &[(&str, &str)]) -> Config {
        resolve_with(vars, Some("/home/op")).unwrap()
    }

    #[test]
    fn defaults_match_the_release() {
        let config = resolve(&[]);
        assert_eq!(config.cp_url, "http://10.0.0.10:8765");
        assert_eq!(config.register, "http://10.0.0.10:8765/register");
        assert_eq!(config.agent_url, "http://10.0.0.11:8766");
        assert_eq!(config.host, IpAddr::from([0, 0, 0, 0]));
        assert_eq!(config.port, 8766);
        assert_eq!(config.node_id("box"), "box");
        assert_eq!(config.home, Path::new("/home/op"));
        assert_eq!(config.data_dir, Path::new("/start/cwd"));
        assert_eq!(config.db_path(), Path::new("/start/cwd/witchgrid-agent.db"));
        assert_eq!(
            config.declarations,
            Path::new("/home/op/.witchgrid/local-services")
        );
        assert_eq!(config.canonical, "/home/op/.witchgrid/models");
        assert!(config.extra_dirs.is_empty());
        assert_eq!(config.heartbeat, Duration::from_secs(30));
        assert_eq!(config.secret, None);
    }

    #[test]
    fn empty_values_select_the_defaults() {
        let keys = [
            "WITCHGRID_AGENT_HOST",
            "WITCHGRID_AGENT_PORT",
            "WITCHGRID_NODE_ID",
            "WITCHGRID_MODEL_DIR",
            "WITCHGRID_MODEL_DIRS_EXTRA",
            "WITCHGRID_DATA_DIR",
            "WITCHGRID_LOCAL_SERVICES",
            "WITCHGRID_HEARTBEAT_SECONDS",
            "WITCHGRID_SHARED_SECRET",
        ];
        let empty: Vec<_> = keys.iter().map(|key| (*key, "")).collect();
        let config = resolve(&empty);
        let default = resolve(&[]);
        assert_eq!(format!("{config:?}"), format!("{default:?}"));
    }

    #[test]
    fn required_urls_fail_unset_or_empty() {
        for key in ["WITCHGRID_CP_URL", "WITCHGRID_AGENT_URL"] {
            let map: HashMap<&str, &str> =
                REQUIRED.into_iter().filter(|(k, _)| *k != key).collect();
            for value in [None, Some("")] {
                let error = Config::resolve(&Inputs {
                    var: &|k| {
                        if k == key {
                            value.map(OsString::from)
                        } else {
                            map.get(k).map(OsString::from)
                        }
                    },
                    cwd: Path::new("/"),
                    home: Some("/h".into()),
                    var_lib: Path::new("/v"),
                })
                .unwrap_err();
                assert_eq!(error, ConfigError::Missing(key));
                assert_eq!(error.to_string(), format!("missing env: {key}"));
            }
        }
    }

    #[test]
    fn explicit_values_and_relative_paths_resolve_once_against_the_cwd() {
        let config = resolve(&[
            ("WITCHGRID_AGENT_HOST", "127.0.0.1"),
            ("WITCHGRID_AGENT_PORT", "0"),
            ("WITCHGRID_NODE_ID", "node-a"),
            ("WITCHGRID_DATA_DIR", "rel/data///"),
            ("WITCHGRID_LOCAL_SERVICES", "rel/ls"),
            ("WITCHGRID_MODEL_DIR", "rel/models"),
            ("WITCHGRID_MODEL_DIRS_EXTRA", " x : :/abs/y:\tz/w\n:"),
            ("WITCHGRID_HEARTBEAT_SECONDS", "7"),
            ("WITCHGRID_SHARED_SECRET", "s3cret"),
        ]);
        assert_eq!(config.host, IpAddr::from([127, 0, 0, 1]));
        assert_eq!(config.port, 0);
        assert_eq!(config.node_id("ignored"), "node-a");
        assert_eq!(config.data_dir, Path::new("/start/cwd/rel/data"));
        assert_eq!(config.declarations, Path::new("/start/cwd/rel/ls"));
        assert_eq!(config.canonical, "/start/cwd/rel/models");
        assert_eq!(
            config.extra_dirs,
            ["/start/cwd/x", "/abs/y", "/start/cwd/z/w"]
        );
        assert_eq!(config.heartbeat, Duration::from_secs(7));
        assert_eq!(config.secret.as_deref(), Some("s3cret".as_ref()));
        let config = resolve(&[
            ("WITCHGRID_DATA_DIR", "/abs/data/"),
            ("WITCHGRID_MODEL_DIR", " m "),
        ]);
        assert_eq!(config.data_dir, Path::new("/abs/data"));
        // The release does not trim the canonical dir.
        assert_eq!(config.canonical, "/start/cwd/ m ");
        assert_eq!(
            resolve(&[("WITCHGRID_DATA_DIR", "///")]).data_dir,
            Path::new("/")
        );
    }

    #[test]
    fn home_fallbacks_and_relative_home() {
        for home in [Some(""), None] {
            let config = resolve_with(&[], home).unwrap();
            assert_eq!(config.home, Path::new(""));
            assert_eq!(config.canonical, "/injected/var-lib/models");
            assert_eq!(
                config.declarations,
                Path::new("/injected/var-lib/local-services")
            );
        }
        let config = resolve_with(&[], Some("rel-home")).unwrap();
        assert_eq!(config.canonical, "/start/cwd/rel-home/.witchgrid/models");
        // The release concatenates, so a trailing slash survives.
        let config = resolve_with(&[], Some("/home/op/")).unwrap();
        assert_eq!(config.canonical, "/home/op//.witchgrid/models");
    }

    #[test]
    fn invalid_values_fail_before_side_effects() {
        for (key, value, message) in [
            (
                "WITCHGRID_AGENT_PORT",
                "abc",
                "Cannot parse 'abc' as integer",
            ),
            (
                "WITCHGRID_AGENT_PORT",
                "70000",
                "WITCHGRID_AGENT_PORT 70000 is not 0-65535",
            ),
            (
                "WITCHGRID_AGENT_PORT",
                "-1",
                "WITCHGRID_AGENT_PORT -1 is not 0-65535",
            ),
            (
                "WITCHGRID_AGENT_HOST",
                "localhost",
                "Invalid IP address: localhost",
            ),
            (
                "WITCHGRID_AGENT_HOST",
                "garbage",
                "Invalid IP address: garbage",
            ),
            (
                "WITCHGRID_HEARTBEAT_SECONDS",
                "abc",
                "WITCHGRID_HEARTBEAT_SECONDS must be a positive 32-bit integer",
            ),
            (
                "WITCHGRID_HEARTBEAT_SECONDS",
                "0",
                "WITCHGRID_HEARTBEAT_SECONDS must be a positive 32-bit integer",
            ),
            (
                "WITCHGRID_HEARTBEAT_SECONDS",
                "-3",
                "WITCHGRID_HEARTBEAT_SECONDS must be a positive 32-bit integer",
            ),
        ] {
            let error = resolve_with(&[(key, value)], Some("/h")).unwrap_err();
            assert_eq!(error, ConfigError::Invalid(message.into()), "{key}={value}");
        }
        assert!(
            resolve(&[("WITCHGRID_AGENT_HOST", "::1")])
                .host
                .is_loopback()
        );
    }

    #[test]
    fn non_utf8_values() {
        use std::os::unix::ffi::OsStringExt;
        let bad = || OsString::from_vec(vec![b'/', 0xff]);
        let resolve_raw = |key: &str| {
            let map: HashMap<String, OsString> = REQUIRED
                .iter()
                .map(|(k, v)| ((*k).to_owned(), OsString::from(v)))
                .chain([(key.to_owned(), bad())])
                .collect();
            Config::resolve(&Inputs {
                var: &|k| map.get(k).cloned(),
                cwd: Path::new("/start"),
                home: Some("/h".into()),
                var_lib: Path::new("/v"),
            })
        };
        // Values the agent reports or parses must be text.
        for key in [
            "WITCHGRID_CP_URL",
            "WITCHGRID_AGENT_URL",
            "WITCHGRID_AGENT_HOST",
            "WITCHGRID_AGENT_PORT",
            "WITCHGRID_NODE_ID",
            "WITCHGRID_DATA_DIR",
            "WITCHGRID_MODEL_DIR",
            "WITCHGRID_MODEL_DIRS_EXTRA",
            "WITCHGRID_HEARTBEAT_SECONDS",
        ] {
            assert!(
                matches!(resolve_raw(key), Err(ConfigError::Invalid(_))),
                "{key}"
            );
        }
        // Paths that are only opened, and the secret, stay raw bytes (an
        // unrepresentable secret then disables registration, as before).
        assert_eq!(
            resolve_raw("WITCHGRID_LOCAL_SERVICES")
                .unwrap()
                .declarations,
            PathBuf::from(bad())
        );
        assert_eq!(
            resolve_raw("WITCHGRID_SHARED_SECRET").unwrap().secret,
            Some(bad())
        );
    }

    #[test]
    fn cp_url_accepts_lan_hosts_and_rejects_what_cannot_be_reached() {
        for (url, register) in [
            ("http://10.0.0.10:8765", "http://10.0.0.10:8765/register"),
            ("http://cp.lan:8765", "http://cp.lan:8765/register"),
            ("http://cp.lan", "http://cp.lan/register"),
            (
                "http://127.0.0.1:8765/base",
                "http://127.0.0.1:8765/base/register",
            ),
            ("http://[::1]:8765", "http://[::1]:8765/register"),
        ] {
            let config = resolve(&[("WITCHGRID_CP_URL", url)]);
            assert_eq!(config.register, register, "{url}");
        }
        for url in [
            "https://cp.lan:8765",
            "cp.lan:8765",
            "not a url",
            "http://user@cp.lan:8765",
            "http://cp.lan:8765?x=1",
            "http://cp.lan:8765#f",
            "http://:8765",
        ] {
            let error = resolve_with(&[("WITCHGRID_CP_URL", url)], Some("/h")).unwrap_err();
            assert!(matches!(error, ConfigError::Invalid(_)), "{url}");
        }
    }
}
