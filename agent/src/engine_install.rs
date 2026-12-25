//! Engine install and activate (v0.9.7 `agent/engine_common.hml` plus the
//! per-engine `llama_cpp`, `sd_cpp`, `whisper_cpp` and `piper_cpp` modules).
//!
//! Everything here is independent of HTTP: install layout, `current`
//! resolution and flipping, the `*_installs` schema and row updates, and
//! the install jobs themselves. External tools (curl, tar, unzip, git,
//! cmake, chmod, nvidia-smi, nproc, which) run by bare name through PATH
//! with the same argv as the release, via an injectable [`Tools`].

use crate::capabilities::Engine;
use crate::command::{self, CaptureError, Limits};
use rusqlite::Connection;
use serde::Serialize;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, symlink};
use std::path::{Path, PathBuf};
use std::time::Duration;

const TRIM: [char; 4] = [' ', '\t', '\n', '\r'];

/// Rust-only bounds on each install tool run. v0.9.7 waits without a
/// deadline and captures without a size limit.
pub const TOOL_LIMITS: Limits = Limits {
    bytes: 64 * 1024 * 1024,
    timeout: Duration::from_secs(6 * 3600),
};

// ─── per-engine tables ───────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Llama,
    Sd,
    Whisper,
    Piper,
}

impl Kind {
    pub const ALL: [Kind; 4] = [Kind::Llama, Kind::Sd, Kind::Whisper, Kind::Piper];

    pub fn engine(self) -> Engine {
        match self {
            Self::Llama => Engine::Llama,
            Self::Sd => Engine::Sd,
            Self::Whisper => Engine::Whisper,
            Self::Piper => Engine::Piper,
        }
    }

    /// Route prefix and log tag (`/llama_cpp/...`).
    pub fn prefix(self) -> &'static str {
        match self {
            Self::Llama => "llama_cpp",
            Self::Sd => "sd_cpp",
            Self::Whisper => "whisper_cpp",
            Self::Piper => "piper_cpp",
        }
    }

    pub fn from_prefix(prefix: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.prefix() == prefix)
    }

    pub fn table(self) -> &'static str {
        match self {
            Self::Llama => "llama_cpp_installs",
            Self::Sd => "sd_cpp_installs",
            Self::Whisper => "whisper_cpp_installs",
            Self::Piper => "piper_cpp_installs",
        }
    }

    pub fn repo(self) -> &'static str {
        match self {
            Self::Llama => "https://github.com/ggerganov/llama.cpp",
            Self::Sd => "https://github.com/leejet/stable-diffusion.cpp",
            Self::Whisper => "https://github.com/ggml-org/whisper.cpp",
            Self::Piper => "https://github.com/rhasspy/piper",
        }
    }

    pub fn tag_required(self) -> &'static str {
        match self {
            Self::Llama => "tag required (e.g. b9124)",
            Self::Sd => "tag required (e.g. master-602-0665a7f)",
            Self::Whisper => "tag required (e.g. v1.7.4, or 'head')",
            Self::Piper => "tag required (e.g. 2023.11.14-2, or 'head')",
        }
    }

    pub fn flavor_required(self) -> &'static str {
        match self {
            Self::Llama => {
                "flavor required (source, or a prebuilt: ubuntu-vulkan-x64|ubuntu-x64|macos-arm64)"
            }
            Self::Sd => "flavor required (source|vulkan|rocm|cpu|macos-arm64)",
            Self::Whisper => "flavor required (source|cuda|vulkan|cpu|macos-arm64)",
            Self::Piper => "flavor required (source|cpu|macos-arm64)",
        }
    }

    /// llama/sd install prebuilts unless flavor is "source"; whisper and
    /// piper always build from source with the flavor as given.
    pub fn has_prebuilt(self) -> bool {
        matches!(self, Self::Llama | Self::Sd)
    }

    /// The release's recent-jobs listing query for this engine.
    pub fn recent_jobs_sql(self) -> String {
        let active = if self.has_prebuilt() {
            "'queued','downloading','extracting','cloning','building'"
        } else {
            "'queued','cloning','building'"
        };
        format!(
            "select id, tag, flavor, status, bytes_total, error, started_at, completed_at \
             from {} \
             where status in ({active}) \
                or started_at > datetime('now','-1 hour') \
             order by started_at desc",
            self.table()
        )
    }

    /// `detect_flavor(role)` for a host platform and arch spelled as
    /// Hemlock's `platform()`/`arch()` do ([`host_platform`]).
    ///
    /// Decided: v0.9.7 tests `platform() == "darwin"`, but the pinned
    /// Hemlock 2.16.0 runtime spells Apple hosts `"macos"`, so the release
    /// never auto-detects `macos-arm64` (it answers null on a Mac). Rust
    /// treats both spellings as Apple, which is what the release intends.
    pub fn detect_flavor_for(self, platform: &str, arch: &str, role: &str) -> Option<&'static str> {
        if matches!(platform, "macos" | "darwin") && arch == "arm64" {
            return Some("macos-arm64");
        }
        if platform != "linux" || arch != "x86_64" {
            return None;
        }
        let gpu = role == "gpu";
        Some(match self {
            Self::Llama if gpu => "ubuntu-vulkan-x64",
            Self::Llama => "ubuntu-x64",
            Self::Sd if gpu => "vulkan",
            Self::Whisper if gpu => "cuda",
            Self::Sd | Self::Whisper | Self::Piper => "cpu",
        })
    }

    pub fn detect_flavor(self, role: &str) -> Option<&'static str> {
        let (platform, arch) = host_platform(std::env::consts::OS, std::env::consts::ARCH);
        self.detect_flavor_for(platform, arch, role)
    }

    fn checkout_hint(self) -> &'static str {
        match self {
            Self::Llama => "use a release tag like b9124, or 'head' for the default branch",
            Self::Sd => {
                "use a release tag like master-602-0665a7f, or 'head' to build the default branch"
            }
            Self::Whisper => "use a release tag like v1.7.4, or 'head' to build the default branch",
            Self::Piper => "use a release tag like 2023.11.14-2, or 'head' for the default branch",
        }
    }

    fn no_build_binary(self, target: &str) -> String {
        match self {
            Self::Llama => format!(
                "build completed but no llama-server binary found under {target} (expected build/bin/llama-server)"
            ),
            Self::Sd => format!(
                "build completed but no sd-server binary found under {target} (expected build/bin/sd-server)"
            ),
            Self::Whisper => format!(
                "build completed but no whisper-server binary found under {target} (expected build/bin/whisper-server). Older whisper.cpp versions build it as 'server' — check the build output for the actual target name."
            ),
            Self::Piper => format!(
                "build completed but no piper binary found under {target} (expected build/piper). If piper's cmake split into multi-config, check build/Release/piper instead."
            ),
        }
    }

    /// `cmake_flags_for(backend)`; Err is the release's mark_error text.
    pub fn cmake_flags(
        self,
        backend: &str,
        host: &Host,
        tools: &mut dyn Tools,
    ) -> Result<Vec<String>, String> {
        let (cuda, vulkan) = match self {
            Self::Llama => ("-DGGML_CUDA=ON", "-DGGML_VULKAN=ON"),
            Self::Sd => ("-DSD_CUDA=ON", "-DSD_VULKAN=ON"),
            Self::Whisper => ("-DGGML_CUDA=1", "-DGGML_VULKAN=1"),
            Self::Piper => return Ok(Vec::new()),
        };
        match backend {
            "cuda" => {
                let Some(nvcc) = detect_nvcc(host, tools) else {
                    return Err(if self == Self::Whisper {
                        "flavor=cuda but nvcc not found on PATH or /usr/local/cuda/bin (install CUDA toolkit, or use flavor=cpu/vulkan/source)"
                    } else {
                        "backend=cuda but nvcc not found on PATH or /usr/local/cuda/bin (install CUDA toolkit, or pick a different flavor)"
                    }
                    .to_owned());
                };
                Ok(vec![
                    cuda.to_owned(),
                    format!("-DCMAKE_CUDA_COMPILER={nvcc}"),
                    format!("-DCMAKE_CUDA_ARCHITECTURES={}", detect_cuda_arch(tools)),
                ])
            }
            "vulkan" => Ok(vec![vulkan.to_owned()]),
            "metal" if self == Self::Whisper => {
                Ok(vec!["-DGGML_METAL=1".into(), "-DWHISPER_COREML=1".into()])
            }
            _ => Ok(Vec::new()),
        }
    }

    fn configure_argv(self, target: &str, build: &str) -> Vec<String> {
        let mut argv: Vec<String> = [
            "cmake",
            "-S",
            target,
            "-B",
            build,
            "-DCMAKE_BUILD_TYPE=Release",
        ]
        .map(str::to_owned)
        .into();
        match self {
            Self::Llama => argv.push("-DLLAMA_BUILD_SERVER=ON".into()),
            Self::Whisper => {
                argv.push("-DWHISPER_BUILD_SERVER=ON".into());
                argv.push("-DWHISPER_BUILD_EXAMPLES=ON".into());
            }
            Self::Sd | Self::Piper => {}
        }
        argv
    }

    fn clone_argv(self, target: &str) -> Vec<String> {
        if self == Self::Llama {
            // llama.cpp vendors ggml in-tree; no --recursive.
            return ["git", "clone", self.repo(), target]
                .map(str::to_owned)
                .into();
        }
        ["git", "clone", "--recursive", self.repo(), target]
            .map(str::to_owned)
            .into()
    }
}

/// The host as Hemlock 2.16.0 spells it: `platform()` is `"linux"` or
/// `"macos"`, and `arch()` is `uname -m` (`"arm64"` on Apple Silicon,
/// `"aarch64"` on 64-bit Arm Linux). Takes Rust's `consts::{OS, ARCH}` so
/// it is testable for any target on any host.
pub fn host_platform(os: &'static str, arch: &'static str) -> (&'static str, &'static str) {
    match (os, arch) {
        ("macos", "aarch64") => ("macos", "arm64"),
        other => other,
    }
}

/// llama.cpp's templated release asset URL.
pub fn llama_asset_url(tag: &str, flavor: &str) -> String {
    format!(
        "https://github.com/ggerganov/llama.cpp/releases/download/{tag}/llama-{tag}-bin-{flavor}.tar.gz"
    )
}

/// sd.cpp `asset_matches`.
pub fn sd_asset_matches(name: &str, flavor: &str) -> bool {
    if !name.contains(".zip") {
        return false;
    }
    if flavor == "macos-arm64" {
        return name.contains("Darwin") && name.contains("arm64");
    }
    if !name.contains("Linux") || !name.contains("x86_64") {
        return false;
    }
    match flavor {
        "vulkan" => name.contains("vulkan"),
        "rocm" => name.contains("rocm"),
        "cpu" => {
            !name.contains("vulkan")
                && !name.contains("rocm")
                && !name.contains("cuda")
                && !name.contains("cu12")
        }
        _ => false,
    }
}

pub fn sd_release_api(tag: &str) -> String {
    format!("https://api.github.com/repos/leejet/stable-diffusion.cpp/releases/tags/{tag}")
}

/// sd.cpp `resolve_asset_url`: one curl to the GitHub releases API.
pub fn sd_resolve_asset_url(
    tag: &str,
    flavor: &str,
    tools: &mut dyn Tools,
) -> Result<String, String> {
    let api = sd_release_api(tag);
    let ran = tools.run(&[
        "curl",
        "-fsSL",
        "-H",
        "Accept: application/vnd.github+json",
        &api,
    ]);
    if ran.exit_code != 0 {
        return Err(format!(
            "GitHub API GET {api} failed (exit {}): tag may not exist. {}",
            ran.exit_code, ran.stderr
        ));
    }
    let release: serde_json::Value = serde_json::from_str(&ran.stdout)
        .map_err(|_| format!("could not parse GitHub API response for tag {tag}"))?;
    let assets = release
        .get("assets")
        .and_then(serde_json::Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    for asset in assets {
        let name = asset.get("name").and_then(|n| n.as_str()).unwrap_or("");
        if sd_asset_matches(name, flavor)
            && let Some(url) = asset.get("browser_download_url").and_then(|u| u.as_str())
        {
            return Ok(url.to_owned());
        }
    }
    Err(format!(
        "no '{flavor}' asset found in release {tag} (assets exist but none matched; check flavor or tag)"
    ))
}

// ─── install layout ──────────────────────────────────────────────────────

/// `install_root_for`: `<home>/.witchgrid/<engine>`, or under
/// /var/lib/witchgrid when the home directory is empty.
pub fn install_root_for(home: &str, engine: &str) -> String {
    if home.is_empty() {
        return format!("/var/lib/witchgrid/{engine}");
    }
    format!("{home}/.witchgrid/{engine}")
}

fn exists(path: &str) -> bool {
    Path::new(path).exists()
}

fn entry_names(dir: &str) -> Option<Vec<String>> {
    let entries = fs::read_dir(dir).ok()?;
    Some(
        entries
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect(),
    )
}

/// `probe_binary`: every candidate under `dir`, then every candidate under
/// each child entry in directory order; the first path that exists.
pub fn probe_binary(dir: &str, candidates: &[&str]) -> Option<String> {
    let mut paths: Vec<String> = candidates
        .iter()
        .map(|rel| format!("{dir}/{rel}"))
        .collect();
    for name in entry_names(dir).unwrap_or_default() {
        paths.extend(candidates.iter().map(|rel| format!("{dir}/{name}/{rel}")));
    }
    paths.into_iter().find(|path| exists(path))
}

/// `resolve_current`: the binary under `<root>/current`, else the bare name.
pub fn resolve_current(root: &str, candidates: &[&str], fallback: &str) -> String {
    let current = format!("{root}/current");
    if !exists(&current) {
        return fallback.to_owned();
    }
    probe_binary(&current, candidates).unwrap_or_else(|| fallback.to_owned())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Install {
    pub tag: String,
    pub path: String,
    pub binary: Option<String>,
    pub is_current: bool,
    pub has_binary: bool,
}

/// `list_installs_at`: each directory under `root` except `current`.
pub fn list_installs_at(root: &str, candidates: &[&str], current: &str) -> Vec<Install> {
    if !exists(root) {
        return Vec::new();
    }
    let Some(names) = entry_names(root) else {
        return Vec::new();
    };
    names
        .into_iter()
        .filter(|name| name != "current")
        .filter_map(|name| {
            let path = format!("{root}/{name}");
            if !fs::metadata(&path).is_ok_and(|m| m.is_dir()) {
                return None;
            }
            let binary = probe_binary(&path, candidates);
            Some(Install {
                tag: name,
                is_current: binary.as_deref() == Some(current),
                has_binary: binary.is_some(),
                binary,
                path,
            })
        })
        .collect()
}

/// `flip_current`, with the same errors for a missing or binary-less
/// install. Instead of running `ln -sfn` it renames a fresh symlink into
/// place, which leaves the same layout: `<root>/current` (or, when that is
/// a real directory, `<root>/current/<tag basename>`) pointing at the
/// literal `<root>/<tag>`.
pub fn flip_current(
    root: &str,
    tag: &str,
    candidates: &[&str],
    binary: &str,
) -> Result<(), String> {
    let target = format!("{root}/{tag}");
    if !exists(&target) {
        return Err(format!("no install for tag '{tag}' at {target}"));
    }
    if probe_binary(&target, candidates).is_none() {
        return Err(format!(
            "install dir exists but no {binary} binary inside {target}"
        ));
    }
    let current = PathBuf::from(format!("{root}/current"));
    let real_dir = fs::symlink_metadata(&current).is_ok_and(|m| m.is_dir());
    let dest = if real_dir {
        // `ln -sfn T DIR` with a real directory DIR links inside it.
        let base = Path::new(&target)
            .file_name()
            .map(PathBuf::from)
            .unwrap_or_default();
        current.join(base)
    } else {
        current
    };
    let parent = dest.parent().unwrap_or(Path::new("/"));
    let temp = parent.join(format!(
        ".witchgrid-current-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default()
    ));
    symlink(&target, &temp).map_err(|e| format!("ln -sfn failed: {e}"))?;
    fs::rename(&temp, &dest).map_err(|e| {
        let _ = fs::remove_file(&temp);
        format!("ln -sfn failed: {e}")
    })
}

// ─── tools ───────────────────────────────────────────────────────────────

/// One finished tool run, as Hemlock's `exec_argv` reports it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ran {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

pub trait Tools {
    fn run(&mut self, argv: &[&str]) -> Ran;
}

/// Real tools: PATH lookup, inherited environment and working directory.
pub struct SystemTools;

impl Tools for SystemTools {
    fn run(&mut self, argv: &[&str]) -> Ran {
        let args: Vec<&OsStr> = argv[1..].iter().map(OsStr::new).collect();
        match command::capture_spawn(OsStr::new(argv[0]), &args, TOOL_LIMITS) {
            Ok(out) => Ran {
                exit_code: out.exit_code,
                stdout: command::c_text(&out.stdout),
                stderr: command::c_text(&out.stderr),
            },
            Err((CaptureError::Spawn, error)) => {
                // v0.9.7's forked child reports the execvp failure and exits 127.
                let errno = error.and_then(|e| e.raw_os_error()).unwrap_or(libc::ENOENT);
                // std formats via strerror_r (thread-safe) and appends
                // " (os error N)"; strip that to keep strerror's text.
                let full = std::io::Error::from_raw_os_error(errno).to_string();
                let text = full
                    .rsplit_once(" (os error ")
                    .map_or(full.as_str(), |(message, _)| message);
                Ran {
                    exit_code: 127,
                    stdout: String::new(),
                    stderr: format!("exec_argv() failed to execute '{}': {text}\n", argv[0]),
                }
            }
            Err((error, _)) => Ran {
                exit_code: -1,
                stdout: String::new(),
                stderr: format!("stopped by the Rust agent's capture bounds: {error:?}"),
            },
        }
    }
}

/// Environment probes the release reads from fixed paths.
#[derive(Debug, Clone)]
pub struct Host {
    pub nvcc: PathBuf,
    pub vulkan_header: PathBuf,
}

impl Default for Host {
    fn default() -> Self {
        Self {
            nvcc: "/usr/local/cuda/bin/nvcc".into(),
            vulkan_header: "/usr/include/vulkan/vulkan.h".into(),
        }
    }
}

/// Test-only seam: when set and non-empty in test or debug builds, the CUDA
/// root whose `bin/nvcc` replaces the fixed `/usr/local/cuda/bin/nvcc` probe.
/// Release builds ignore it (matching [`crate::process::linux::FORCE_PGID_FALLBACK_ENV`]).
/// `which nvcc` on PATH is still the fallback either way, and error texts keep
/// naming /usr/local/cuda/bin.
pub const TEST_CUDA_ROOT_ENV: &str = "WITCHGRID_TEST_CUDA_ROOT";

impl Host {
    /// The probes for an install job, honouring [`TEST_CUDA_ROOT_ENV`] in
    /// test and debug builds only.
    pub fn from_env() -> Self {
        let root = if cfg!(any(test, debug_assertions)) {
            std::env::var_os(TEST_CUDA_ROOT_ENV)
        } else {
            None
        };
        Self::with_cuda_root(root)
    }

    pub fn with_cuda_root(root: Option<std::ffi::OsString>) -> Self {
        let mut host = Self::default();
        if let Some(root) = root.filter(|root| !root.is_empty()) {
            host.nvcc = PathBuf::from(root).join("bin/nvcc");
        }
        host
    }
}

pub fn detect_nvcc(host: &Host, tools: &mut dyn Tools) -> Option<String> {
    if host.nvcc.exists() {
        return Some(host.nvcc.to_string_lossy().into_owned());
    }
    let ran = tools.run(&["which", "nvcc"]);
    let path = ran.stdout.trim_matches(TRIM);
    (ran.exit_code == 0 && !path.is_empty()).then(|| path.to_owned())
}

pub fn detect_cuda_arch(tools: &mut dyn Tools) -> String {
    let ran = tools.run(&[
        "nvidia-smi",
        "--query-gpu=compute_cap",
        "--format=csv,noheader",
    ]);
    if ran.exit_code != 0 {
        return "86;89".into();
    }
    for line in ran.stdout.split('\n') {
        let arch: String = line
            .trim_matches(TRIM)
            .chars()
            .filter(|&c| c != '.')
            .collect();
        if !arch.is_empty() {
            return arch;
        }
    }
    "86;89".into()
}

pub fn nproc_str(tools: &mut dyn Tools) -> String {
    let ran = tools.run(&["nproc"]);
    let n = ran.stdout.trim_matches(TRIM);
    if ran.exit_code == 0 && !n.is_empty() {
        n.to_owned()
    } else {
        "8".into()
    }
}

/// `pick_backend`: explicit flavors win; anything else auto-detects.
pub fn pick_backend(flavor: &str, host: &Host, tools: &mut dyn Tools) -> &'static str {
    match flavor {
        "cuda" => "cuda",
        "vulkan" => "vulkan",
        "cpu" => "cpu",
        "macos-arm64" => "metal",
        _ if detect_nvcc(host, tools).is_some() => "cuda",
        _ if host.vulkan_header.exists() => "vulkan",
        _ => "cpu",
    }
}

/// `mark_error`'s truncation: the last `limit` characters (0 = no limit).
pub fn error_tail(text: &str, limit: usize) -> String {
    let n = text.chars().count();
    if limit > 0 && n > limit {
        text.chars().skip(n - limit).collect()
    } else {
        text.to_owned()
    }
}

// ─── schema and rows ─────────────────────────────────────────────────────

/// `ensure_install_schema`, byte for byte.
pub fn schema_sql(table: &str) -> String {
    format!(
        "create table if not exists {table} (\
         id text primary key,\
         tag text not null,\
         flavor text not null,\
         source_url text not null,\
         target_dir text not null,\
         status text not null,\
         bytes_downloaded integer default 0,\
         bytes_total integer default 0,\
         error text,\
         started_at text not null,\
         completed_at text\
         )"
    )
}

pub fn ensure_schemas(db: &Connection) -> rusqlite::Result<()> {
    for kind in Kind::ALL {
        db.execute(&schema_sql(kind.table()), [])?;
    }
    Ok(())
}

/// Insert a queued row with a SQLite-generated id and time; returns the id.
pub fn insert_queued(
    db: &Connection,
    kind: Kind,
    tag: &str,
    flavor: &str,
    source_url: &str,
    target_dir: &str,
) -> rusqlite::Result<String> {
    let id: String = db.query_row("select hex(randomblob(8)) as id", [], |r| r.get(0))?;
    let now: String = db.query_row("select datetime('now') as ts", [], |r| r.get(0))?;
    db.execute(
        &format!(
            "insert into {} (id, tag, flavor, source_url, target_dir, status, started_at) \
             values (?, ?, ?, ?, ?, 'queued', ?)",
            kind.table()
        ),
        (&id, tag, flavor, source_url, target_dir, &now),
    )?;
    Ok(id)
}

/// A job's row update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Status(&'static str),
    /// Already truncated.
    Error(String),
    /// `bytes_total` from a stat of the binary.
    Complete(u64),
}

pub fn apply_step(db: &Connection, kind: Kind, id: &str, step: &Step) -> rusqlite::Result<()> {
    let table = kind.table();
    match step {
        Step::Status(status) => db.execute(
            &format!("update {table} set status='{status}' where id=?"),
            [id],
        )?,
        Step::Error(error) => db.execute(
            &format!("update {table} set status='error', error=? where id=?"),
            [error, id],
        )?,
        Step::Complete(size) => {
            let now: String = db.query_row("select datetime('now') as ts", [], |r| r.get(0))?;
            db.execute(
                &format!(
                    "update {table} set status='complete', bytes_total=?, completed_at=? where id=?"
                ),
                (*size as i64, now, id),
            )?
        }
    };
    Ok(())
}

/// Recent jobs, serialized in column order with SQLite's value types.
pub fn recent_jobs(db: &Connection, kind: Kind) -> rusqlite::Result<String> {
    let mut statement = db.prepare(&kind.recent_jobs_sql())?;
    let names: Vec<String> = statement.column_names().map(str::to_owned).collect();
    let mut rows = statement.query([])?;
    let mut out = String::from("[");
    let mut first = true;
    while let Some(row) = rows.next()? {
        if !first {
            out.push(',');
        }
        first = false;
        out.push('{');
        for (i, name) in names.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let value: serde_json::Value = match row.get_ref(i)? {
                rusqlite::types::ValueRef::Null => serde_json::Value::Null,
                rusqlite::types::ValueRef::Integer(n) => n.into(),
                rusqlite::types::ValueRef::Real(f) => f.into(),
                rusqlite::types::ValueRef::Text(t) | rusqlite::types::ValueRef::Blob(t) => {
                    String::from_utf8_lossy(t).into()
                }
            };
            out.push_str(&serde_json::to_string(name).expect("string"));
            out.push(':');
            out.push_str(&value.to_string());
        }
        out.push('}');
    }
    out.push(']');
    Ok(out)
}

// ─── jobs ────────────────────────────────────────────────────────────────

/// What a queued job does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Job {
    /// llama tar.gz or sd zip download from `url`.
    Prebuilt { url: String },
    /// git clone + cmake; `flavor` feeds `pick_backend`.
    Source { flavor: String },
}

fn failed(argv0: &str, ran: &Ran, limit: usize) -> Step {
    Step::Error(error_tail(
        &format!("{argv0} exit {}: {}", ran.exit_code, ran.stderr),
        limit,
    ))
}

fn stat_size(path: &str) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

/// Run one install job to completion, reporting each row update to `sink`
/// in the release's order. Blocking.
pub fn run_job(
    kind: Kind,
    job: &Job,
    tag: &str,
    target: &str,
    host: &Host,
    tools: &mut dyn Tools,
    sink: &mut dyn FnMut(Step),
) {
    let candidates = kind.engine().candidates();
    match job {
        Job::Prebuilt { url } => prebuilt(kind, url, target, candidates, tools, sink),
        Job::Source { flavor } => source(kind, flavor, tag, target, candidates, host, tools, sink),
    }
}

fn prebuilt(
    kind: Kind,
    url: &str,
    target: &str,
    candidates: &[&str],
    tools: &mut dyn Tools,
    sink: &mut dyn FnMut(Step),
) {
    let sd = kind == Kind::Sd;
    let archive = format!("{target}{}", if sd { ".zip" } else { ".tar.gz" });
    sink(Step::Status("downloading"));
    let ran = tools.run(&["curl", "-fsSL", "-o", &archive, url]);
    if ran.exit_code != 0 {
        return sink(failed("curl", &ran, 256));
    }
    sink(Step::Status("extracting"));
    // Hemlock `make_dirs` creates each missing directory with mode 0755.
    let _ = fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(target);
    let ran = if sd {
        tools.run(&["unzip", "-o", &archive, "-d", target])
    } else {
        tools.run(&["tar", "-xzf", &archive, "-C", target])
    };
    if ran.exit_code != 0 {
        return sink(failed(if sd { "unzip" } else { "tar" }, &ran, 512));
    }
    let Some(bin) = probe_binary(target, candidates) else {
        return sink(Step::Error(if sd {
            format!(
                "extracted archive but no sd-server binary found under {target} (tried flat, bin/, build/bin, and child dirs)"
            )
        } else {
            format!(
                "extracted tarball but no llama-server binary found under {target} (tried flat, build/bin, and llama-*/ layouts)"
            )
        }));
    };
    if sd {
        tools.run(&["chmod", "+x", &bin]);
    }
    let _ = fs::remove_file(&archive);
    sink(Step::Complete(stat_size(&bin)));
}

#[allow(clippy::too_many_arguments)]
fn source(
    kind: Kind,
    flavor: &str,
    tag: &str,
    target: &str,
    candidates: &[&str],
    host: &Host,
    tools: &mut dyn Tools,
    sink: &mut dyn FnMut(Step),
) {
    sink(Step::Status("cloning"));
    let clone = kind.clone_argv(target);
    let clone: Vec<&str> = clone.iter().map(String::as_str).collect();
    let ran = tools.run(&clone);
    if ran.exit_code != 0 {
        return sink(failed("git clone", &ran, 400));
    }
    let lower = tag.to_lowercase();
    if !matches!(lower.as_str(), "head" | "main" | "master" | "latest") {
        let ok = tools
            .run(&["git", "-C", target, "checkout", "-q", tag])
            .exit_code
            == 0;
        if ok && kind != Kind::Llama {
            tools.run(&[
                "git",
                "-C",
                target,
                "submodule",
                "update",
                "--init",
                "--recursive",
            ]);
        }
        if !ok {
            return sink(Step::Error(format!(
                "git checkout '{tag}' failed (not a valid ref; {})",
                kind.checkout_hint()
            )));
        }
    }
    sink(Step::Status("building"));
    let build = format!("{target}/build");
    let mut configure = kind.configure_argv(target, &build);
    if kind != Kind::Piper {
        let backend = pick_backend(flavor, host, tools);
        match kind.cmake_flags(backend, host, tools) {
            Ok(flags) => configure.extend(flags),
            Err(error) => return sink(Step::Error(error)),
        }
        eprintln!("[{}] source build backend={backend}", kind.prefix());
    }
    let configure: Vec<&str> = configure.iter().map(String::as_str).collect();
    let ran = tools.run(&configure);
    if ran.exit_code != 0 {
        if kind == Kind::Piper {
            return sink(Step::Error(error_tail(
                &format!(
                    "cmake configure exit {}: {}\n(piper's build pulls onnxruntime via its own download script — needs curl + a working network)",
                    ran.exit_code, ran.stderr
                ),
                800,
            )));
        }
        return sink(failed("cmake configure", &ran, 600));
    }
    let jobs = nproc_str(tools);
    let ran = tools.run(&[
        "cmake",
        "--build",
        &build,
        "--config",
        "Release",
        "-j",
        &jobs,
        "--target",
        kind.engine().name(),
    ]);
    if ran.exit_code != 0 {
        return sink(failed("cmake build", &ran, 600));
    }
    let Some(bin) = probe_binary(target, candidates) else {
        return sink(Step::Error(kind.no_build_binary(target)));
    };
    tools.run(&["chmod", "+x", &bin]);
    sink(Step::Complete(stat_size(&bin)));
}

#[cfg(test)]
#[path = "engine_install_tests.rs"]
mod tests;
