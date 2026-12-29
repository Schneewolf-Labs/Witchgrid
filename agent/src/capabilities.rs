//! Engine capability introspection (v0.9.7 `agent/capabilities.hml`
//! `introspect`/`probe_version`, and `agent.hml` `do_rescan_caps*`).
//!
//! Rust cannot launch these engines yet. It advertises exactly what the
//! release would for the same binaries, so the CP's view does not change
//! across a handoff.

use crate::command::{self, Limits};
use serde::{Serialize, Serializer, ser::SerializeMap};
use serde_json::{Value, json};
use std::{ffi::OsStr, time::Duration};

/// Rust-only bounds on each `--help`/`--version` probe.
pub const PROBE_LIMITS: Limits = Limits {
    bytes: 4 * 1024 * 1024,
    timeout: Duration::from_secs(10),
};

const TRIM: [char; 4] = [' ', '\t', '\n', '\r'];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Flag {
    pub short: Option<String>,
    pub longs: Vec<String>,
    pub value: Option<String>,
    pub description: String,
}

/// Flags keyed by first long name, in first-seen order. A repeated key
/// replaces the value in place, like a Hemlock object.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Flags(Vec<(String, Flag)>);

impl Flags {
    fn insert(&mut self, key: String, flag: Flag) {
        match self.0.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => slot.1 = flag,
            None => self.0.push((key, flag)),
        }
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn get(&self, key: &str) -> Option<&Flag> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, flag)| flag)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &Flag)> {
        self.0.iter().map(|(k, flag)| (k.as_str(), flag))
    }
}

impl Serialize for Flags {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, flag) in &self.0 {
            map.serialize_entry(key, flag)?;
        }
        map.end()
    }
}

fn is_flag_token(tok: &str) -> bool {
    let mut chars = tok.chars();
    match (chars.next(), chars.next()) {
        (Some('-'), Some('-')) => tok.chars().count() >= 3,
        (Some('-'), Some(c)) => c.is_ascii_alphabetic(),
        _ => false,
    }
}

fn is_value_shape(tok: &str) -> bool {
    if tok.starts_with(['<', '[']) {
        return true;
    }
    if !tok.is_empty()
        && tok
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
    {
        return true;
    }
    // Hyphenated lowercase such as "lo-hi": a '-' after the first character.
    tok.chars().skip(1).any(|c| c == '-')
        && !tok.starts_with('-')
        && tok.chars().all(|c| c == '-' || c.is_ascii_lowercase())
}

fn parse_flag_line(line: &str) -> Option<Flag> {
    let trimmed = line.trim_matches(TRIM);
    let tokens: Vec<&str> = trimmed
        .split([' ', '\t'])
        .filter(|tok| !tok.is_empty())
        .collect();
    let mut short = None;
    let mut longs = Vec::new();
    let mut value = None;
    let mut desc_start = tokens.len();
    for (index, tok) in tokens.iter().enumerate() {
        let bare = tok.strip_suffix(',').unwrap_or(tok);
        if bare.starts_with("--") {
            longs.push(bare.to_owned());
        } else if is_flag_token(bare) {
            short.get_or_insert_with(|| bare.to_owned());
        } else if is_value_shape(tok) {
            value = Some((*tok).to_owned());
            desc_start = index + 1;
            break;
        } else {
            desc_start = index;
            break;
        }
    }
    if longs.is_empty() {
        return None;
    }
    Some(Flag {
        short,
        longs,
        value,
        description: tokens[desc_start.min(tokens.len())..].join(" "),
    })
}

/// Parse `--help` text into flags keyed by the first long name.
pub fn parse_help(output: &str) -> Flags {
    let mut flags = Flags::default();
    for line in output.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let trimmed = line.trim_matches(TRIM);
        if trimmed.starts_with("-----") || !trimmed.starts_with('-') {
            continue;
        }
        if let Some(flag) = parse_flag_line(line) {
            let key = flag.longs[0].chars().skip(2).collect();
            flags.insert(key, flag);
        }
    }
    flags
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Version {
    pub binary: String,
    pub version: String,
    pub build_hash: Option<String>,
    pub built: Option<String>,
}

fn substr_from(text: &str, start: usize) -> String {
    text.chars().skip(start).collect()
}

/// Parse `--version` text. `binary` is echoed into the result.
pub fn parse_version(binary: &str, output: &str) -> Option<Version> {
    let mut version = None;
    let mut build_hash = None;
    let mut built = None;
    for line in output.split('\n') {
        let line = line.trim_matches(TRIM);
        if line.starts_with("version:") {
            let rest = substr_from(line, 8);
            let rest = rest.trim_matches(TRIM);
            let chars: Vec<char> = rest.chars().collect();
            match chars.iter().position(|&c| c == '(') {
                Some(paren) if paren > 0 => {
                    let head: String = chars[..paren].iter().collect();
                    version = Some(head.trim_matches(TRIM).to_owned());
                    let start = paren + 1;
                    if let Some(close) = chars.iter().position(|&c| c == ')')
                        && close > start
                    {
                        build_hash = Some(chars[start..close].iter().collect());
                    }
                }
                _ => version = Some(rest.to_owned()),
            }
        } else if line.starts_with("built with") {
            built = Some(substr_from(line, 11).trim_matches(TRIM).to_owned());
        }
    }
    Some(Version {
        binary: binary.to_owned(),
        version: version?,
        build_hash,
        built,
    })
}

/// Combined stdout + "\n" + stderr (when stderr is nonempty), or None when the
/// probe hit a Rust bound. A program that cannot start yields empty text.
fn probe(binary: &str, flag: &str) -> Option<String> {
    match command::capture(OsStr::new(binary), &[OsStr::new(flag)], PROBE_LIMITS) {
        Ok(output) => {
            let mut text = command::c_text(&output.stdout);
            let stderr = command::c_text(&output.stderr);
            if !stderr.is_empty() {
                text.push('\n');
                text.push_str(&stderr);
            }
            Some(text)
        }
        Err(command::CaptureError::Spawn) => Some(String::new()),
        Err(err) => {
            eprintln!("[agent] {binary} {flag} probe failed: {err:?}");
            None
        }
    }
}

pub fn introspect(binary: &str) -> Flags {
    probe(binary, "--help")
        .map(|text| parse_help(&text))
        .unwrap_or_default()
}

pub fn probe_version(binary: &str) -> Option<Version> {
    parse_version(binary, &probe(binary, "--version")?)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    Llama,
    Sd,
    Whisper,
    Piper,
    Sabrewing,
}

impl Engine {
    pub fn name(self) -> &'static str {
        match self {
            Self::Llama => "llama-server",
            Self::Sd => "sd-server",
            Self::Whisper => "whisper-server",
            Self::Piper => "piper",
            Self::Sabrewing => "sabrewing",
        }
    }

    /// Binary candidates inside an install dir (engine `BIN_CANDIDATES`).
    pub fn candidates(self) -> &'static [&'static str] {
        match self {
            Self::Llama => &["llama-server", "build/bin/llama-server"],
            Self::Sd => &["sd-server", "bin/sd-server", "build/bin/sd-server"],
            Self::Whisper => &[
                "whisper-server",
                "server",
                "bin/whisper-server",
                "bin/server",
                "build/bin/whisper-server",
                "build/bin/server",
            ],
            Self::Piper => &[
                "piper",
                "bin/piper",
                "build/piper",
                "build/bin/piper",
                "build/Release/piper",
            ],
            Self::Sabrewing => &["openai_server.py", "c/openai_server.py"],
        }
    }

    /// `<home>/.witchgrid/<engine>/current/...` when an install is active,
    /// else the bare name for a PATH lookup (engine_common `resolve_current`).
    pub fn current_binary_path(self, home: &str) -> String {
        crate::engine_install::resolve_current(
            &self.install_root(home),
            self.candidates(),
            self.name(),
        )
    }

    /// engine_common `install_root_for(<engine>)`.
    pub fn install_root(self, home: &str) -> String {
        crate::engine_install::install_root_for(home, self.name())
    }
}

struct Engines<'a> {
    caps: &'a Capabilities,
    local: Option<&'a serde_json::value::RawValue>,
}

impl Serialize for Engines<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let caps = self.caps;
        let wire = self.local.is_some();
        let mut map = serializer.serialize_map(None)?;
        let name = |wire_name, field| if wire { wire_name } else { field };
        map.serialize_entry(name("llama-server", "llama_server"), &caps.llama_server)?;
        map.serialize_entry(name("sd-server", "sd_server"), &caps.sd_server)?;
        map.serialize_entry(
            name("whisper-server", "whisper_server"),
            &Capabilities::presence(caps.whisper_installed),
        )?;
        map.serialize_entry("piper", &Capabilities::presence(caps.piper_installed))?;
        if caps.sabrewing_installed {
            map.serialize_entry(
                "sabrewing",
                &json!({
                    "installed": true,
                    "engines": caps.sabrewing_engines,
                }),
            )?;
        }
        if let Some(local) = self.local {
            map.serialize_entry("local", local)?;
        }
        map.end()
    }
}

/// The capabilities and runtime the release advertises at boot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub llama_server: Flags,
    pub sd_server: Flags,
    pub whisper_installed: bool,
    pub piper_installed: bool,
    pub sabrewing_installed: bool,
    pub sabrewing_engines: Vec<String>,
    pub llama_version: Option<Version>,
}

impl Capabilities {
    /// Same probes, in the same order, as v0.9.7 boot, plus Sabrewing when installed.
    pub fn probe(home: &str) -> Self {
        let llama = Engine::Llama.current_binary_path(home);
        let llama_server = introspect(&llama);
        let llama_version = probe_version(&llama);
        let sd_server = introspect(&Engine::Sd.current_binary_path(home));
        let installed = |engine: Engine| engine.current_binary_path(home) != engine.name();
        let sabrewing_server = crate::catalog::sabrewing::resolve_server_path(home);
        let sabrewing_installed = sabrewing_server.is_some();
        let sabrewing_engines = sabrewing_server
            .as_deref()
            .map(crate::catalog::sabrewing::installed_engines)
            .unwrap_or_default();
        Self {
            llama_server,
            sd_server,
            whisper_installed: installed(Engine::Whisper),
            piper_installed: installed(Engine::Piper),
            sabrewing_installed,
            sabrewing_engines,
            llama_version,
        }
    }

    fn presence(installed: bool) -> Value {
        if installed {
            json!({ "installed": true })
        } else {
            json!({})
        }
    }

    /// Engine maps in release order, keyed by wire name (`GET /capabilities`,
    /// followed by `local`) or by the release's `caps_ref` field names
    /// (`live:caps`, when `local` is None).
    pub fn engines<'a>(
        &'a self,
        local: Option<&'a serde_json::value::RawValue>,
    ) -> impl Serialize + 'a {
        Engines { caps: self, local }
    }
    /// The registration `runtime` field, in release member order.
    pub fn runtime(&self) -> impl Serialize + '_ {
        #[derive(Serialize)]
        struct Runtime<'a> {
            #[serde(skip_serializing_if = "Option::is_none")]
            llama_server: Option<&'a Version>,
        }
        Runtime {
            llama_server: self.llama_version.as_ref(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn flag(short: Option<&str>, longs: &[&str], value: Option<&str>, desc: &str) -> Flag {
        Flag {
            short: short.map(str::to_owned),
            longs: longs.iter().map(|s| (*s).to_owned()).collect(),
            value: value.map(str::to_owned),
            description: desc.to_owned(),
        }
    }

    #[test]
    fn help_lines_match_release_classification() {
        let help = "noise before flags\n----- common params -----\n\
            -h,    --help, --usage                  print usage and exit\n\
            -fa,   --flash-attn [on|off|auto]       set Flash Attention use\r\n\
            -t,    --threads N                      number of threads\n\
            --cpu-strict <0|1>                      strict\n\
            --lo-hi lo-hi                           range\n\
            -x                                      short only\n\
            -1, --numeric  value                    numeric short\n\
            \t--tabbed\tTAB\tdesc\twith tabs\n\
            --trailing-space   \n   continuation\n-- \n---\n\
            -ab,-cd, --multi, --multi-alias VAL   multi\n\
            --mixed Lo-hi desc\n--weird -5 desc\n--x, -y, --z desc\n\
            --comma-val N, desc\n--Ünï <ä> ünïcode\n--threads M override\n";
        let flags = parse_help(help);
        let expected = [
            (
                "help",
                flag(
                    Some("-h"),
                    &["--help", "--usage"],
                    None,
                    "print usage and exit",
                ),
            ),
            (
                "flash-attn",
                flag(
                    Some("-fa"),
                    &["--flash-attn"],
                    Some("[on|off|auto]"),
                    "set Flash Attention use",
                ),
            ),
            ("threads", flag(None, &["--threads"], Some("M"), "override")),
            (
                "cpu-strict",
                flag(None, &["--cpu-strict"], Some("<0|1>"), "strict"),
            ),
            ("lo-hi", flag(None, &["--lo-hi"], Some("lo-hi"), "range")),
            (
                "tabbed",
                flag(None, &["--tabbed"], Some("TAB"), "desc with tabs"),
            ),
            (
                "trailing-space",
                flag(None, &["--trailing-space"], None, ""),
            ),
            ("", flag(None, &["--"], None, "")),
            ("-", flag(None, &["---"], None, "")),
            (
                "multi",
                flag(
                    Some("-ab,-cd"),
                    &["--multi", "--multi-alias"],
                    Some("VAL"),
                    "multi",
                ),
            ),
            ("mixed", flag(None, &["--mixed"], None, "Lo-hi desc")),
            ("weird", flag(None, &["--weird"], None, "-5 desc")),
            ("x", flag(Some("-y"), &["--x", "--z"], None, "desc")),
            ("comma-val", flag(None, &["--comma-val"], None, "N, desc")),
            ("Ünï", flag(None, &["--Ünï"], Some("<ä>"), "ünïcode")),
        ];
        assert_eq!(flags.len(), expected.len());
        for (key, value) in expected {
            assert_eq!(flags.get(key), Some(&value), "{key}");
        }
        // Replacement keeps first-seen order.
        let keys: Vec<&str> = flags.0.iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!(&keys[..4], ["help", "flash-attn", "threads", "cpu-strict"]);
        assert!(parse_help("").is_empty());
        assert!(parse_help("exec_argv() failed to execute 'x': No such file").is_empty());
    }

    #[test]
    fn version_lines_follow_release_slicing() {
        let full = "noise\nversion: 8635 (e15efe007)\nbuilt with GNU 11.4.0 for Linux x86_64\n";
        assert_eq!(
            parse_version("llama-server", full),
            Some(Version {
                binary: "llama-server".into(),
                version: "8635".into(),
                build_hash: Some("e15efe007".into()),
                built: Some("GNU 11.4.0 for Linux x86_64".into()),
            })
        );
        // Later lines win, a missing ')' keeps the earlier hash, and
        // "built with" exactly yields an empty build string.
        let odd = "  version:   b1   \nbuilt with\nversion: 2 (x\nversion: 3 x) (h)\n";
        let parsed = parse_version("b", odd).unwrap();
        assert_eq!(
            (
                parsed.version.as_str(),
                parsed.build_hash,
                parsed.built.as_deref()
            ),
            ("3 x)", None, Some(""))
        );
        let parsed = parse_version("b", "version: 1 (a)\nversion: 2 (b\n").unwrap();
        assert_eq!(
            (parsed.version.as_str(), parsed.build_hash.as_deref()),
            ("2", Some("a"))
        );
        assert_eq!(
            parse_version("b", "version: (abc)").unwrap().version,
            "(abc)"
        );
        assert_eq!(parse_version("b", "version:").unwrap().version, "");
        assert_eq!(
            parse_version("b", "built withX\nversion: 1")
                .unwrap()
                .built
                .as_deref(),
            Some("")
        );
        assert_eq!(parse_version("b", "no version here"), None);
    }

    #[test]
    fn missing_or_unbounded_binaries_advertise_nothing() {
        assert!(introspect("/nonexistent/witchgrid-engine").is_empty());
        assert_eq!(probe_version("/nonexistent/witchgrid-engine"), None);
    }

    #[test]
    fn install_layout_resolution_and_presence() {
        let home = std::env::temp_dir().join(format!("witchgrid-caps-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        let home_str = home.to_str().unwrap();
        assert_eq!(Engine::Llama.current_binary_path(home_str), "llama-server");
        let root = home.join(".witchgrid/whisper-server/v1/build/bin");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("whisper-server"), "").unwrap();
        std::os::unix::fs::symlink(
            home.join(".witchgrid/whisper-server/v1"),
            home.join(".witchgrid/whisper-server/current"),
        )
        .unwrap();
        assert_eq!(
            Engine::Whisper.current_binary_path(home_str),
            format!("{home_str}/.witchgrid/whisper-server/current/build/bin/whisper-server")
        );
        // Directories count as present, one child level deep.
        let piper = home.join(".witchgrid/piper/current/sub/bin/piper");
        fs::create_dir_all(&piper).unwrap();
        assert_eq!(
            Engine::Piper.current_binary_path(home_str),
            format!("{home_str}/.witchgrid/piper/current/sub/bin/piper")
        );
        // An active install without a binary falls back to the bare name.
        fs::create_dir_all(home.join(".witchgrid/sd-server/current")).unwrap();
        assert_eq!(Engine::Sd.current_binary_path(home_str), "sd-server");
        let caps = Capabilities {
            whisper_installed: true,
            ..Default::default()
        };
        let local = serde_json::value::to_raw_value(&json!({"svc": {"port": 1}})).unwrap();
        assert_eq!(
            serde_json::to_string(&caps.engines(Some(&local))).unwrap(),
            r#"{"llama-server":{},"sd-server":{},"whisper-server":{"installed":true},"piper":{},"local":{"svc":{"port":1}}}"#
        );
        assert_eq!(
            serde_json::to_string(&caps.engines(None)).unwrap(),
            r#"{"llama_server":{},"sd_server":{},"whisper_server":{"installed":true},"piper":{}}"#
        );
        assert_eq!(serde_json::to_string(&caps.runtime()).unwrap(), "{}");
        let caps = Capabilities {
            llama_version: parse_version("llama-server", "version: 1 (h)"),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_string(&caps.runtime()).unwrap(),
            r#"{"llama_server":{"binary":"llama-server","version":"1","build_hash":"h","built":null}}"#
        );
        fs::remove_dir_all(&home).unwrap();
    }
}
