//! Local service declarations: v0.9.7 `agent/local_services.hml`
//! (`validate_declaration`, `load_file`, `load_declarations`,
//! `find_declaration`, `public_view`, `build_argv`, `build_env`).
//!
//! Field rules, check order, refusal texts, listing order (directory
//! order) and view key order match the release. Decided differences, each
//! asserted by `LocalDeclarationRelease`:
//! - a declaration that is a symlink is refused as "not a regular file"
//!   (v0.9.7 follows it, so trust escapes the checked directory);
//! - spawning re-checks the directory (v0.9.7 checks it only when listing,
//!   so a world-writable directory can still launch what it holds);
//! - an unreadable directory or file is reported (v0.9.7 crashes);
//! - JSON input follows `hjson` (NUL and invalid UTF-8 differences).

use crate::hjson::{self, HValue};
use serde::Serialize;
use serde::ser::{SerializeMap, Serializer};
use serde_json::Value;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File, Metadata};
use std::io::{self, Read};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

const BASE_INHERIT: &[&str] = &[
    "PATH", "HOME", "USER", "LOGNAME", "LANG", "LC_ALL", "TZ", "TMPDIR",
];
const AGENT_OWNED_ENV: &[&str] = &["PORT", "CUDA_VISIBLE_DEVICES"];
const ALLOWED_KEYS: &[&str] = &[
    "name",
    "description",
    "argv",
    "cwd",
    "env",
    "inherit_env",
    "port",
    "health_path",
    "vram_mb",
    "startup_timeout_s",
    "_comment",
];
const MAX_DECL_BYTES: u64 = 65_536;
const MAX_ARGV: usize = 64;
const MAX_ARG_LEN: usize = 4096;
const MAX_ENV: usize = 128;
const WRITABLE_FILE: &str = "file is group- or world-writable; chmod go-w it";
const WRITABLE_DIR: &str =
    "directory is group- or world-writable; chmod go-w it (all declarations ignored)";

#[derive(Debug)]
pub struct Declaration {
    pub name: String,
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub port: u16,
    env: Vec<(String, String)>,
    inherit_env: Vec<String>,
    health_path: String,
    vram_mb: u32,
    startup_timeout_s: u32,
    description: String,
}

/// `public_view`, in the release's key order.
#[derive(Serialize)]
pub struct Public<'a> {
    name: &'a str,
    description: &'a str,
    program: &'a str,
    cwd: &'a Path,
    env_keys: Vec<&'a str>,
    port: u16,
    health_path: &'a str,
    vram_mb: u32,
    startup_timeout_s: u32,
}

#[derive(Serialize)]
pub struct FileError {
    file: String,
    error: String,
}

/// `load_declarations`: declarations and refusals in directory order.
pub struct Loaded {
    dir: String,
    services: Vec<Declaration>,
    errors: Vec<FileError>,
}

/// `GET /local-services` body: `{dir, services, errors}`.
impl Serialize for Loaded {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(3))?;
        map.serialize_entry("dir", &self.dir)?;
        map.serialize_entry("services", &self.public_list())?;
        map.serialize_entry("errors", &self.errors)?;
        map.end()
    }
}

/// `GET /capabilities` `local`: name → public view, in directory order.
struct ByName<'a>(&'a [Declaration]);

impl Serialize for ByName<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for decl in self.0 {
            map.serialize_entry(&decl.name, &decl.public())?;
        }
        map.end()
    }
}

impl Loaded {
    pub fn public_list(&self) -> Vec<Public<'_>> {
        self.services.iter().map(Declaration::public).collect()
    }
}

fn is_lower_alnum(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit()
}

/// `valid_service_name`, counting code points as the release does.
pub fn valid_service_name(name: &str) -> bool {
    let mut chars = name.chars();
    name.chars().count() <= 63
        && chars.next().is_some_and(is_lower_alnum)
        && chars.all(|c| is_lower_alnum(c) || matches!(c, '-' | '_' | '.'))
}

fn valid_env_key(key: &str) -> bool {
    let count = key.chars().count();
    (1..=128).contains(&count)
        && key
            .chars()
            .enumerate()
            .all(|(i, c)| c.is_ascii_alphabetic() || c == '_' || (c.is_ascii_digit() && i > 0))
}

fn has_control_char(text: &str) -> bool {
    text.contains(['\0', '\n', '\r'])
}

fn length(text: &str) -> usize {
    text.chars().count()
}

/// `expand_home`: only a bare `~` or a leading `~/`, by concatenation.
fn expand_home(path: &str, home: &str) -> String {
    if path == "~" {
        return home.to_owned();
    }
    match path.strip_prefix('~') {
        Some(rest) if rest.starts_with('/') && !home.is_empty() => format!("{home}{rest}"),
        _ => path.to_owned(),
    }
}

/// The release's `dirname`: up to the last `/`, or `/`.
fn dirname(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) | None => "/",
        Some(index) => &path[..index],
    }
}

fn is_int(value: Option<&HValue>) -> Option<i64> {
    match value {
        Some(HValue::Int(value)) => Some(*value),
        _ => None,
    }
}

/// `io::Error`'s text without Rust's " (os error N)" suffix.
fn strerror(error: &io::Error) -> String {
    let text = error.to_string();
    match text.rfind(" (os error ") {
        Some(index) => text[..index].to_owned(),
        None => text,
    }
}

/// `validate_declaration(raw, stem, true)`.
fn validate(raw: &HValue, stem: &str, home: &str) -> Result<Declaration, String> {
    let HValue::Obj(fields) = raw else {
        return Err("declaration must be a JSON object".into());
    };
    if let Some((key, _)) = fields
        .iter()
        .find(|(key, _)| !ALLOWED_KEYS.contains(&key.as_str()))
    {
        return Err(format!(
            "unknown field '{key}' (allowed: {})",
            ALLOWED_KEYS.join(", ")
        ));
    }

    let name = match raw.field("name").and_then(HValue::as_str) {
        Some(name) if valid_service_name(name) => name,
        _ => return Err("name must match [a-z0-9][a-z0-9._-]{0,62}".into()),
    };
    if name != stem {
        return Err(format!(
            "name '{name}' must match its file name ({stem}.json)"
        ));
    }

    let argv_in = match raw.field("argv") {
        Some(HValue::Arr(items)) if !items.is_empty() => items,
        _ => return Err("argv must be a non-empty array of strings".into()),
    };
    if argv_in.len() > MAX_ARGV {
        return Err(format!(
            "argv has {} elements (max {MAX_ARGV})",
            argv_in.len()
        ));
    }
    let mut argv = Vec::with_capacity(argv_in.len());
    for arg in argv_in {
        let arg = arg.as_str().ok_or("argv elements must be strings")?;
        if length(arg) > MAX_ARG_LEN {
            return Err(format!("argv element longer than {MAX_ARG_LEN}"));
        }
        if has_control_char(arg) {
            return Err("argv elements must not contain NUL/CR/LF".into());
        }
        argv.push(arg.to_owned());
    }
    argv[0] = expand_home(&argv[0], home);
    if !argv[0].starts_with('/') {
        return Err(format!(
            "argv[0] must be an absolute path (or ~/...): {}",
            argv[0]
        ));
    }

    let cwd = match raw.field("cwd") {
        None => dirname(&argv[0]).to_owned(),
        Some(HValue::Str(cwd)) if !cwd.is_empty() && !has_control_char(cwd) => {
            expand_home(cwd, home)
        }
        Some(_) => return Err("cwd must be a path string".into()),
    };
    if !cwd.starts_with('/') {
        return Err(format!("cwd must be an absolute path (or ~/...): {cwd}"));
    }

    let mut env: Vec<(String, String)> = Vec::new();
    if let Some(raw_env) = raw.field("env") {
        let HValue::Obj(entries) = raw_env else {
            return Err("env must be an object of strings".into());
        };
        if entries.len() > MAX_ENV {
            return Err(format!("env has more than {MAX_ENV} entries"));
        }
        for (key, _) in entries {
            if !valid_env_key(key) {
                return Err(format!("env key '{key}' is not a valid variable name"));
            }
            if AGENT_OWNED_ENV.contains(&key.as_str()) {
                return Err(format!(
                    "env may not set {key} (the agent sets it from placement)"
                ));
            }
            // A duplicate key reads the first value, as the release does.
            let Some(HValue::Str(value)) = raw_env.get(key) else {
                return Err(format!("env value for {key} must be a string"));
            };
            if length(value) > MAX_ARG_LEN || has_control_char(value) {
                return Err(format!("env value for {key} is too long or has NUL/CR/LF"));
            }
            if !env.iter().any(|(existing, _)| existing == key) {
                env.push((key.clone(), value.clone()));
            }
        }
    }

    let mut inherit_env = Vec::new();
    if let Some(raw_inherit) = raw.field("inherit_env") {
        let HValue::Arr(entries) = raw_inherit else {
            return Err("inherit_env must be an array of names".into());
        };
        for entry in entries {
            let key = match entry.as_str() {
                Some(key) if valid_env_key(key) => key,
                _ => {
                    return Err(format!(
                        "inherit_env entry '{}' is not a valid variable name",
                        entry.concat_text()
                    ));
                }
            };
            if AGENT_OWNED_ENV.contains(&key) {
                return Err(format!(
                    "inherit_env may not include {key} (the agent sets it)"
                ));
            }
            if key == "WITCHGRID_SHARED_SECRET" {
                return Err("inherit_env may not include WITCHGRID_SHARED_SECRET".into());
            }
            inherit_env.push(key.to_owned());
        }
    }

    let port = is_int(raw.get("port"))
        .filter(|port| (1024..=65535).contains(port))
        .ok_or("port must be an integer 1024-65535")?;

    let health_path = match raw.field("health_path") {
        None => "/health",
        Some(HValue::Str(path))
            if !path.is_empty()
                && length(path) <= 256
                && path.starts_with('/')
                && !path.contains(' ')
                && !has_control_char(path) =>
        {
            path
        }
        Some(_) => return Err("health_path must be an absolute URL path like /health".into()),
    };

    let vram_mb = match raw.field("vram_mb") {
        None => Some(0),
        value => is_int(value).filter(|vram| (0..=1_048_576).contains(vram)),
    }
    .ok_or("vram_mb must be an integer 0-1048576")?;

    let startup_timeout_s = match raw.field("startup_timeout_s") {
        None => Some(60),
        value => is_int(value).filter(|timeout| (1..=3600).contains(timeout)),
    }
    .ok_or("startup_timeout_s must be an integer 1-3600")?;

    let description = match raw.field("description") {
        None => "",
        Some(HValue::Str(text)) if length(text) <= 512 => text,
        Some(_) => return Err("description must be a string (max 512 chars)".into()),
    };

    let program = &argv[0];
    let metadata = fs::metadata(program)
        .ok()
        .filter(Metadata::is_file)
        .ok_or_else(|| format!("argv[0] does not exist or is not a file: {program}"))?;
    if metadata.mode() & 0o111 == 0 {
        return Err(format!("argv[0] is not executable: {program}"));
    }
    if !fs::metadata(&cwd).is_ok_and(|metadata| metadata.is_dir()) {
        return Err(format!("cwd does not exist or is not a directory: {cwd}"));
    }

    let int = |value: i64| u32::try_from(value).expect("range checked");
    Ok(Declaration {
        name: name.to_owned(),
        argv,
        cwd: PathBuf::from(cwd),
        port: u16::try_from(port).expect("range checked"),
        env,
        inherit_env,
        health_path: health_path.to_owned(),
        vram_mb: int(vram_mb),
        startup_timeout_s: int(startup_timeout_s),
        description: description.to_owned(),
    })
}

/// v0.9.7 checks a declaration with `stat`, which follows symlinks.
fn file_checks(metadata: &Metadata) -> Result<(), String> {
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err("not a regular file".into());
    }
    if metadata.size() > MAX_DECL_BYTES {
        return Err(format!("file larger than {MAX_DECL_BYTES} bytes"));
    }
    if metadata.mode() & 0o022 != 0 {
        return Err(WRITABLE_FILE.into());
    }
    Ok(())
}

/// `load_file(path, stem)`.
fn load_file(path: &Path, shown: &str, stem: &str, home: &str) -> Result<Declaration, String> {
    let before = fs::symlink_metadata(path)
        .map_err(|error| format!("Failed to stat '{shown}': {}", strerror(&error)))?;
    file_checks(&before)?;
    // Read what was checked: no symlink, no FIFO block, same inode.
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|error| {
            format!(
                "invalid JSON: Failed to open '{shown}': {}",
                strerror(&error)
            )
        })?;
    let opened = file
        .metadata()
        .map_err(|error| format!("Failed to stat '{shown}': {}", strerror(&error)))?;
    if (opened.dev(), opened.ino()) != (before.dev(), before.ino()) || opened.file_type().is_fifo()
    {
        return Err("not a regular file".into());
    }
    file_checks(&opened)?;
    let mut bytes = Vec::new();
    file.take(MAX_DECL_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            format!(
                "invalid JSON: Failed to read '{shown}': {}",
                strerror(&error)
            )
        })?;
    if bytes.len() as u64 > MAX_DECL_BYTES {
        return Err(format!("file larger than {MAX_DECL_BYTES} bytes"));
    }
    let raw = hjson::parse(&bytes).map_err(|error| format!("invalid JSON: {error}"))?;
    validate(&raw, stem, home)
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// The directory checks of `load_declarations` (`stat` follows a
/// symlinked directory). `Ok(None)` is a missing directory.
fn dir_checks(dir: &Path) -> Result<Option<()>, String> {
    let Ok(metadata) = fs::metadata(dir) else {
        return Ok(None);
    };
    if !metadata.is_dir() {
        return Err("not a directory".into());
    }
    if metadata.mode() & 0o022 != 0 {
        return Err(WRITABLE_DIR.into());
    }
    Ok(Some(()))
}

/// `load_declarations(dir)`: never fails; refusals land in `errors`.
pub fn load_all(dir: &Path, home: &Path) -> Loaded {
    let home = text(home);
    let mut out = Loaded {
        dir: text(dir),
        services: Vec::new(),
        errors: Vec::new(),
    };
    let dir_error = |error: String| FileError {
        file: text(dir),
        error,
    };
    match dir_checks(dir) {
        Ok(Some(())) => {}
        Ok(None) => return out,
        Err(error) => {
            out.errors.push(dir_error(error));
            return out;
        }
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            // v0.9.7 crashes the agent here.
            out.errors.push(dir_error(format!(
                "cannot list: Failed to open directory '{}': {}",
                text(dir),
                strerror(&error)
            )));
            return out;
        }
    };
    let names: Vec<OsString> = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name())
        .collect();
    for file in names {
        let shown = file.to_string_lossy().into_owned();
        let Some(stem) = shown.strip_suffix(".json") else {
            continue;
        };
        if length(&shown) <= 5 {
            continue;
        }
        let path = dir.join(&file);
        let display = format!("{}/{shown}", text(dir));
        match load_file(&path, &display, stem, &home) {
            Ok(decl) => out.services.push(decl),
            Err(error) => out.errors.push(FileError { file: shown, error }),
        }
    }
    out
}

/// `GET /local-services`.
pub fn list(dir: &Path, home: &Path) -> Loaded {
    load_all(dir, home)
}

/// `GET /capabilities` `local`: public views keyed by name, in the
/// release's directory order.
pub fn capabilities(dir: &Path, home: &Path) -> Box<serde_json::value::RawValue> {
    let loaded = load_all(dir, home);
    serde_json::value::to_raw_value(&ByName(&loaded.services)).expect("declarations serialize")
}

/// `"" + value` of a JSON value from a request (`find_declaration`'s
/// invalid-name text).
fn concat_text(value: &Value) -> String {
    fn convert(value: &Value) -> HValue {
        match value {
            Value::Null => HValue::Null,
            Value::Bool(value) => HValue::Bool(*value),
            Value::Number(number) => number
                .as_i64()
                .map(HValue::Int)
                .unwrap_or_else(|| HValue::Float(number.as_f64().unwrap_or_default())),
            Value::String(text) => HValue::Str(text.clone()),
            Value::Array(items) => HValue::Arr(items.iter().map(convert).collect()),
            Value::Object(fields) => HValue::Obj(
                fields
                    .iter()
                    .map(|(key, value)| (key.clone(), convert(value)))
                    .collect(),
            ),
        }
    }
    convert(value).concat_text()
}

/// `find_declaration(dir, name)`: the declaration a spawn names, or the
/// release's refusal text (it always contains "not declared").
pub fn find(dir: &Path, home: &Path, name: &Value) -> Result<Declaration, String> {
    let name = match name.as_str() {
        Some(name) if valid_service_name(name) => name,
        _ => {
            return Err(format!(
                "local service name '{}' is not declared (invalid name)",
                concat_text(name)
            ));
        }
    };
    let path = dir.join(format!("{name}.json"));
    let shown = format!("{}/{name}.json", text(dir));
    if fs::metadata(&path).is_err() {
        return Err(format!(
            "local service '{name}' is not declared on this agent (no {shown})"
        ));
    }
    let refused =
        |error: String| format!("local service '{name}' is not declared: {shown}: {error}");
    // Decided: the listing's directory trust also gates a spawn.
    match dir_checks(dir) {
        Ok(Some(())) => {}
        Ok(None) => return Err(refused("not a directory".into())),
        Err(error) => return Err(refused(error)),
    }
    load_file(&path, &shown, name, &text(home)).map_err(refused)
}

impl Declaration {
    pub fn hides_gpus(&self) -> bool {
        self.vram_mb == 0
    }

    fn public(&self) -> Public<'_> {
        Public {
            name: &self.name,
            description: &self.description,
            program: &self.argv[0],
            cwd: &self.cwd,
            env_keys: self.env.iter().map(|(key, _)| key.as_str()).collect(),
            port: self.port,
            health_path: &self.health_path,
            vram_mb: self.vram_mb,
            startup_timeout_s: self.startup_timeout_s,
        }
    }

    pub fn command(&self, port: u16, gpus: &[u32], cpu: bool) -> (Command, Vec<String>) {
        let port = port.to_string();
        let argv: Vec<_> = self
            .argv
            .iter()
            .map(|arg| arg.replace("{port}", &port))
            .collect();
        let mut command = Command::new(&argv[0]);
        command.args(&argv[1..]).current_dir(&self.cwd).env_clear();
        let mut env = BTreeMap::<&str, OsString>::new();
        for key in BASE_INHERIT
            .iter()
            .copied()
            .chain(self.inherit_env.iter().map(String::as_str))
        {
            if let Some(value) = std::env::var_os(key) {
                env.insert(key, value);
            }
        }
        env.entry("PATH")
            .or_insert_with(|| "/usr/local/bin:/usr/bin:/bin".into());
        env.extend(
            self.env
                .iter()
                .map(|(key, value)| (key.as_str(), value.into())),
        );
        env.insert("PORT", port.into());
        if !gpus.is_empty() {
            env.insert("CUDA_VISIBLE_DEVICES", gpu_csv(gpus).into());
        } else if cpu || self.hides_gpus() {
            env.insert("CUDA_VISIBLE_DEVICES", OsString::new());
        } else if let Some(value) = std::env::var_os("CUDA_VISIBLE_DEVICES") {
            env.insert("CUDA_VISIBLE_DEVICES", value);
        }
        command.envs(env);
        (command, argv)
    }
}

pub fn gpu_csv(gpus: &[u32]) -> String {
    gpus.iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",")
}
