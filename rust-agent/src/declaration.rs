use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

const BASE_ENV: &[&str] = &[
    "PATH", "HOME", "USER", "LOGNAME", "LANG", "LC_ALL", "TZ", "TMPDIR",
];
const RESERVED: &[&str] = &["PORT", "CUDA_VISIBLE_DEVICES", "WITCHGRID_SHARED_SECRET"];
const MAX_BYTES: usize = 65_536;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    name: String,
    argv: Vec<String>,
    cwd: Option<String>,
    env: Option<BTreeMap<String, String>>,
    inherit_env: Option<Vec<String>>,
    port: u16,
    health_path: Option<String>,
    vram_mb: Option<u32>,
    startup_timeout_s: Option<u32>,
    description: Option<String>,
    #[serde(rename = "_comment")]
    _comment: Option<Value>,
}

#[derive(Debug)]
pub struct Declaration {
    pub name: String,
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub port: u16,
    env: BTreeMap<String, String>,
    inherit_env: Vec<String>,
    health_path: String,
    vram_mb: u32,
    startup_timeout_s: u32,
    description: String,
}

#[derive(Serialize)]
struct Public<'a> {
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

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn valid_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    name.len() <= 63
        && bytes.next().is_some_and(alnum)
        && bytes.all(|b| alnum(b) || b"._-".contains(&b))
}

fn valid_key(key: &str) -> bool {
    let mut bytes = key.bytes();
    let alpha = |b: u8| b.is_ascii_alphabetic() || b == b'_';
    key.len() <= 128
        && bytes.next().is_some_and(alpha)
        && bytes.all(|b| alpha(b) || b.is_ascii_digit())
        && !RESERVED.contains(&key)
}

fn clean(s: &str, limit: usize) -> bool {
    s.chars().count() <= limit && !s.contains(['\0', '\r', '\n'])
}

fn expand(s: &str, home: &Path) -> PathBuf {
    match s {
        "~" => home.to_path_buf(),
        _ => s.strip_prefix("~/").map_or_else(
            || PathBuf::from(s),
            |p| home.join(p.trim_start_matches('/')),
        ),
    }
}

fn trusted_dir(dir: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(dir)?;
    if !metadata.is_dir() || metadata.mode() & 0o022 != 0 {
        return Err(invalid(
            "declarations directory must be a directory and chmod go-w",
        ));
    }
    Ok(())
}

fn load_file(dir: &Path, home: &Path, name: &str) -> io::Result<Declaration> {
    if !valid_name(name) {
        return Err(invalid("invalid local service name"));
    }
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(format!("{name}.json")))?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.mode() & 0o022 != 0 {
        return Err(invalid("declaration must be a regular file and chmod go-w"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_BYTES {
        return Err(invalid("declaration exceeds 65536 bytes"));
    }
    let raw: Raw = serde_json::from_slice(&bytes)?;
    if raw.name != name {
        return Err(invalid("name must match file stem"));
    }
    if !(1..=64).contains(&raw.argv.len()) || raw.argv.iter().any(|arg| !clean(arg, 4096)) {
        return Err(invalid(
            "argv must contain 1–64 strings without NUL/CR/LF, at most 4096 characters each",
        ));
    }
    let program = expand(&raw.argv[0], home);
    let metadata = fs::metadata(&program)?;
    if !program.is_absolute() || !metadata.is_file() || metadata.mode() & 0o111 == 0 {
        return Err(invalid(
            "argv[0] must be an absolute path to an executable file",
        ));
    }
    let cwd = match raw.cwd {
        Some(cwd) if !cwd.is_empty() && clean(&cwd, usize::MAX) => expand(&cwd, home),
        Some(_) => return Err(invalid("cwd must be a path string")),
        None => program
            .parent()
            .ok_or_else(|| invalid("argv[0] has no parent"))?
            .to_path_buf(),
    };
    if !cwd.is_absolute() || !cwd.is_dir() {
        return Err(invalid(
            "cwd must be an absolute path to an existing directory",
        ));
    }
    let env = raw.env.unwrap_or_default();
    if env.len() > 128 || env.iter().any(|(k, v)| !valid_key(k) || !clean(v, 4096)) {
        return Err(invalid("invalid or reserved env key, or invalid env value"));
    }
    let inherit_env = raw.inherit_env.unwrap_or_default();
    if inherit_env.iter().any(|k| !valid_key(k)) {
        return Err(invalid("invalid or reserved inherit_env key"));
    }
    let health_path = raw.health_path.unwrap_or_else(|| "/health".to_owned());
    let vram_mb = raw.vram_mb.unwrap_or(0);
    let startup_timeout_s = raw.startup_timeout_s.unwrap_or(60);
    let description = raw.description.unwrap_or_default();
    if !health_path.starts_with('/') || health_path.contains(' ') || !clean(&health_path, 256) {
        return Err(invalid("health_path must be an absolute URL path"));
    }
    if raw.port < 1024
        || vram_mb > 1_048_576
        || !(1..=3600).contains(&startup_timeout_s)
        || description.chars().count() > 512
    {
        return Err(invalid(
            "port, vram_mb, startup_timeout_s or description out of range",
        ));
    }
    let mut argv = raw.argv;
    argv[0] = program
        .into_os_string()
        .into_string()
        .map_err(|_| invalid("argv[0] requires a UTF-8 path"))?;
    Ok(Declaration {
        name: raw.name,
        argv,
        cwd,
        port: raw.port,
        env,
        inherit_env,
        health_path,
        vram_mb,
        startup_timeout_s,
        description,
    })
}

pub fn load(dir: &Path, home: &Path, name: &str) -> io::Result<Declaration> {
    trusted_dir(dir)?;
    load_file(dir, home, name)
}

pub fn list(dir: &Path, home: &Path) -> Value {
    let (declarations, errors) = load_all(dir, home);
    let services: Vec<_> = declarations
        .iter()
        .map(|decl| serde_json::json!(decl.public()))
        .collect();
    serde_json::json!({ "dir": dir, "services": services, "errors": errors })
}

/// `GET /capabilities` `local`: public views keyed by name, members in
/// v0.9.7 declaration order (a `Value` map would sort them).
pub fn capabilities(dir: &Path, home: &Path) -> Box<serde_json::value::RawValue> {
    let (declarations, _) = load_all(dir, home);
    let local: BTreeMap<&str, Public<'_>> = declarations
        .iter()
        .map(|decl| (decl.name.as_str(), decl.public()))
        .collect();
    serde_json::value::to_raw_value(&local).expect("declarations serialize")
}

fn load_all(dir: &Path, home: &Path) -> (Vec<Declaration>, Vec<Value>) {
    let mut services = Vec::new();
    let mut errors = Vec::new();
    match trusted_dir(dir).and_then(|()| fs::read_dir(dir)) {
        Ok(entries) => {
            let mut names = Vec::new();
            for entry in entries {
                match entry {
                    Ok(entry) => {
                        if let Some(name) = entry
                            .file_name()
                            .to_str()
                            .and_then(|file| file.strip_suffix(".json"))
                        {
                            names.push(name.to_owned());
                        }
                    }
                    Err(error) => {
                        errors.push(serde_json::json!({ "file": dir, "error": error.to_string() }))
                    }
                }
            }
            names.sort_unstable();
            for name in names {
                match load_file(dir, home, &name) {
                    Ok(decl) => services.push(decl),
                    Err(error) => errors.push(serde_json::json!({ "file": format!("{name}.json"), "error": error.to_string() })),
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => errors.push(serde_json::json!({ "file": dir, "error": error.to_string() })),
    }
    (services, errors)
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
            env_keys: self.env.keys().map(String::as_str).collect(),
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
        for key in BASE_ENV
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
