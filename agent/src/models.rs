//! Catalog, capabilities, scan-dirs and model delete (v0.9.7 `agent.hml`).
//!
//! Request bodies follow the release's `parse(req.body)` with no try/catch:
//! any body that is not JSON, or whose root is neither an object nor null,
//! is a 500 `internal`. Member lookup uses the release's first-member,
//! NUL-truncated key semantics.

use crate::port_check::json_body;
use crate::profile::{concat_text, legacy_object_field, object_values, validate_legacy_json};
use crate::store::Store;
use crate::supervisor::ApiError;
use axum::http::StatusCode;
use serde::Serialize;
use serde_json::{Value, value::RawValue};
use std::ffi::CString;
use std::fs::{self, DirBuilder};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use witchgrid_agent::capabilities::Capabilities;
use witchgrid_agent::catalog::{self, Entry};

const TRIM: [char; 4] = [' ', '\t', '\n', '\r'];

fn error(status: StatusCode, message: impl Into<String>) -> ApiError {
    ApiError {
        status,
        message: message.into(),
        exposed: true,
    }
}

fn bad(message: impl Into<String>) -> ApiError {
    error(StatusCode::BAD_REQUEST, message)
}

fn internal() -> ApiError {
    error(StatusCode::INTERNAL_SERVER_ERROR, "internal")
}

/// The raw JSON of a non-null top-level member, or None for a null root or
/// a missing/null member.
fn member(body: &[u8], key: &str) -> Result<Option<String>, ApiError> {
    let text = json_body(body);
    let root: &RawValue = serde_json::from_slice(&text).map_err(|_| internal())?;
    validate_legacy_json(root).map_err(|_| internal())?;
    match root.get().as_bytes()[0] {
        b'n' => Ok(None),
        b'{' => Ok(legacy_object_field(root, key)
            .map_err(|_| internal())?
            .map(|raw| raw.get().to_owned())
            .filter(|raw| raw != "null")),
        _ => Err(internal()),
    }
}

/// `has_dotdot` from the release.
pub fn has_dotdot(path: &str) -> bool {
    path == ".." || path.contains("/../") || path.starts_with("../") || path.ends_with("/..")
}

/// `path_under` from the release: a string prefix with a '/' boundary.
pub fn path_under(dir: &str, path: &str) -> bool {
    if dir.is_empty() {
        return false;
    }
    let dir = dir.strip_suffix('/').unwrap_or(dir);
    path == dir || path.starts_with(&format!("{dir}/"))
}

/// Validate `POST /scan-dirs`. The release iterates array elements, object
/// member values (including repeated keys) or string characters, coerces
/// each with string concatenation, trims and validates in order.
pub fn scan_dirs_request(body: &[u8]) -> Result<Vec<String>, ApiError> {
    let raw = member(body, "extra")?.ok_or_else(|| bad("extra (array of paths) required"))?;
    let raw: &RawValue = serde_json::from_str(&raw).map_err(|_| internal())?;
    let items: Vec<String> = match raw.get().as_bytes()[0] {
        b'[' => serde_json::from_str::<Vec<&RawValue>>(raw.get())
            .map_err(|_| internal())?
            .into_iter()
            .map(concat_text)
            .collect(),
        b'{' => object_values(raw.get())
            .map_err(|_| internal())?
            .into_iter()
            .map(concat_text)
            .collect(),
        b'"' => serde_json::from_str::<String>(raw.get())
            .map_err(|_| internal())?
            .chars()
            .map(String::from)
            .collect(),
        _ => return Err(internal()),
    };
    let mut clean = Vec::new();
    for item in items {
        let dir = item.trim_matches(TRIM);
        if dir.is_empty() {
            continue;
        }
        if !dir.starts_with('/') {
            return Err(bad(format!("scan dirs must be absolute paths: {dir}")));
        }
        if has_dotdot(dir) {
            return Err(bad(format!("scan dirs must not contain '..': {dir}")));
        }
        clean.push(dir.to_owned());
    }
    Ok(clean)
}

/// Validate `POST /models/delete` up to the release's emptiness check.
pub fn delete_request(body: &[u8]) -> Result<String, ApiError> {
    let raw = member(body, "path")?.ok_or_else(|| bad("path required"))?;
    if !raw.starts_with('"') {
        // `.ends_with` on a non-string throws in the release.
        return Err(internal());
    }
    let path: String = serde_json::from_str(&raw).map_err(|_| internal())?;
    if path.is_empty() {
        return Err(bad("path required"));
    }
    Ok(path)
}

enum Unlink {
    Outside,
    Failed(io::Error),
}

/// Rust-only containment: the file's directory, resolved through any
/// symlinks, must lie inside a resolved scan root. The release checks only
/// the path string, so a symlinked directory inside a root could make it
/// delete a GGUF elsewhere. The final component is unlinked relative to the
/// verified directory handle, never followed.
fn unlink_contained(path: &str, roots: &[&str]) -> Result<(), Unlink> {
    let (parent, name) = path.rsplit_once('/').ok_or(Unlink::Outside)?;
    let parent = if parent.is_empty() { "/" } else { parent };
    let parent = CString::new(parent).map_err(|_| Unlink::Outside)?;
    let name = CString::new(name).map_err(|_| Unlink::Outside)?;
    #[cfg(target_os = "linux")]
    let flags = libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC;
    // macOS has no O_PATH; a read-only directory handle serves the same role.
    #[cfg(target_os = "macos")]
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
    // SAFETY: parent is a NUL-terminated path; the result is checked.
    let fd = unsafe { libc::open(parent.as_ptr(), flags) };
    if fd < 0 {
        return Err(Unlink::Failed(io::Error::last_os_error()));
    }
    // SAFETY: fd is a fresh descriptor owned only here.
    let dir = unsafe { OwnedFd::from_raw_fd(fd) };
    let real = dir_path(&dir).map_err(Unlink::Failed)?;
    let inside = roots
        .iter()
        .filter_map(|root| fs::canonicalize(root).ok())
        .any(|root| real.starts_with(root));
    if !inside {
        return Err(Unlink::Outside);
    }
    // SAFETY: dir is a live directory handle and name is NUL-terminated.
    if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) } != 0 {
        return Err(Unlink::Failed(io::Error::last_os_error()));
    }
    Ok(())
}

/// The resolved path of an open directory handle.
#[cfg(target_os = "linux")]
fn dir_path(dir: &OwnedFd) -> io::Result<std::path::PathBuf> {
    fs::read_link(format!("/proc/self/fd/{}", dir.as_raw_fd()))
}

/// The resolved path of an open directory handle (`fcntl(F_GETPATH)`).
#[cfg(target_os = "macos")]
fn dir_path(dir: &OwnedFd) -> io::Result<std::path::PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut buf = [0u8; libc::PATH_MAX as usize];
    // SAFETY: F_GETPATH writes at most MAXPATHLEN (== PATH_MAX) bytes,
    // NUL-terminated, into buf; dir is a live descriptor.
    if unsafe { libc::fcntl(dir.as_raw_fd(), libc::F_GETPATH, buf.as_mut_ptr()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    Ok(std::ffi::OsStr::from_bytes(&buf[..len]).into())
}

/// Catalog state shared by the routes and registration.
#[derive(Default)]
pub struct Catalog {
    canonical: String,
    extra: Vec<String>,
    entries: Vec<Entry>,
    caps: Capabilities,
}

/// Serialize in release member order (this build's `Value` maps sort keys).
fn raw(value: impl Serialize) -> Box<RawValue> {
    serde_json::value::to_raw_value(&value).expect("catalog values serialize")
}

/// v0.9.7 `live_put`: mirror state into `agent_settings` as `live:<key>`.
fn live_put(db: &Store, key: &str, value: impl Serialize) -> rusqlite::Result<()> {
    db.set_setting(&format!("live:{key}"), raw(value).get())
}

#[derive(Serialize)]
struct ScanDirs<'a> {
    canonical: &'a str,
    extra: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    count: Option<usize>,
}

impl Catalog {
    /// v0.9.7 boot order: create the canonical dir, record the engine probes
    /// (taken by the caller, which may block), then scan with the persisted
    /// scan-dirs override (if any) applied over the environment's list.
    pub fn boot(
        db: &Store,
        caps: Capabilities,
        canonical: String,
        env_extra: Vec<String>,
    ) -> rusqlite::Result<Self> {
        if !Path::new(&canonical).exists()
            && let Err(err) = DirBuilder::new()
                .recursive(true)
                .mode(0o755)
                .create(&canonical)
        {
            eprintln!("[agent] could not create canonical dir {canonical}: {err}");
        }
        if caps.llama_server.is_empty() {
            eprintln!("[agent] llama-server not installed; capabilities empty");
        } else {
            eprintln!("[agent] llama-server: {} flags", caps.llama_server.len());
        }
        if caps.sabrewing_installed {
            eprintln!(
                "[agent] sabrewing: engines=[{}]",
                caps.sabrewing_engines.join(", ")
            );
        }
        live_put(db, "caps", caps.engines(None))?;
        live_put(db, "runtime", caps.runtime())?;

        let mut extra = env_extra;
        if let Some(saved) = db.setting("scan_dirs_extra")?.filter(|s| !s.is_empty()) {
            // The release and this agent only persist arrays of strings.
            match serde_json::from_str::<Vec<String>>(&saved) {
                Ok(dirs) => extra = dirs,
                Err(err) => eprintln!("[agent] bad scan_dirs_extra override: {err}"),
            }
        }
        let mut catalog = Self {
            canonical,
            extra,
            entries: Vec::new(),
            caps,
        };
        live_put(db, "scan_dirs", &catalog.extra)?;
        catalog.rescan(db)?;
        eprintln!("[agent] catalog: {} GGUF(s)", catalog.entries.len());
        Ok(catalog)
    }

    pub fn rescan(&mut self, db: &Store) -> rusqlite::Result<usize> {
        self.entries = catalog::scan(Some(&self.canonical), &self.extra);
        live_put(db, "models", &self.entries)?;
        Ok(self.entries.len())
    }

    /// Registration value. `Value` maps sort keys; members are unchanged.
    pub fn models(&self) -> Value {
        serde_json::to_value(&self.entries).unwrap_or_default()
    }

    pub fn canonical(&self) -> &str {
        &self.canonical
    }

    /// The current extra scan directories (v0.9.7 `live:scan_dirs`).
    pub fn extra_dirs(&self) -> &[String] {
        &self.extra
    }

    /// The first catalog entry's path for `alias` (v0.9.7 blob lookup).
    pub fn path_of(&self, alias: &str) -> Option<String> {
        self.entries
            .iter()
            .find(|entry| entry.alias == alias)
            .map(|entry| entry.path.clone())
    }

    pub fn models_raw(&self) -> Box<RawValue> {
        raw(&self.entries)
    }

    /// The engine capability maps measured at boot.
    pub fn caps(&self) -> &Capabilities {
        &self.caps
    }

    /// After an engine activation: replace the probed capabilities and
    /// mirror them (and the runtime, for llama) like `do_rescan_caps*`.
    pub fn update_caps(
        &mut self,
        db: &Store,
        runtime: bool,
        update: impl FnOnce(&mut Capabilities),
    ) -> rusqlite::Result<()> {
        update(&mut self.caps);
        live_put(db, "caps", self.caps.engines(None))?;
        if runtime {
            live_put(db, "runtime", self.caps.runtime())?;
        }
        Ok(())
    }

    pub fn runtime(&self) -> Value {
        serde_json::to_value(self.caps.runtime()).unwrap_or_default()
    }

    pub fn capabilities(&self, local: &RawValue) -> Box<RawValue> {
        raw(self.caps.engines(Some(local)))
    }

    pub fn scan_dirs(&self) -> Box<RawValue> {
        raw(ScanDirs {
            canonical: &self.canonical,
            extra: &self.extra,
            count: None,
        })
    }

    pub fn set_scan_dirs(
        &mut self,
        db: &Store,
        clean: Vec<String>,
    ) -> Result<Box<RawValue>, ApiError> {
        self.extra = clean;
        let saved = raw(&self.extra);
        db.set_setting("scan_dirs_extra", saved.get())?;
        live_put(db, "scan_dirs", &saved)?;
        let count = self.rescan(db)?;
        Ok(raw(ScanDirs {
            canonical: &self.canonical,
            extra: &self.extra,
            count: Some(count),
        }))
    }

    pub fn delete(&mut self, db: &Store, path: &str) -> Result<Box<RawValue>, ApiError> {
        if !path.ends_with(".gguf") {
            return Err(bad("only .gguf files can be deleted"));
        }
        if has_dotdot(path) {
            return Err(bad("path must not contain '..'"));
        }
        let roots: Vec<&str> = std::iter::once(self.canonical.as_str())
            .chain(self.extra.iter().map(String::as_str))
            .collect();
        let forbidden = || error(StatusCode::FORBIDDEN, "path is not under a scan dir");
        if !roots.iter().any(|root| path_under(root, path)) {
            return Err(forbidden());
        }
        // A NUL cannot name a file. The release would truncate there.
        if path.contains('\0') || !Path::new(path).exists() {
            return Err(error(StatusCode::NOT_FOUND, "file not found on this node"));
        }
        match unlink_contained(path, &roots) {
            Ok(()) => {}
            Err(Unlink::Outside) => return Err(forbidden()),
            // v0.9.7 exits on any removal failure. Rust reports it instead.
            Err(Unlink::Failed(err)) => {
                return Err(error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("delete failed: {err}"),
                ));
            }
        }
        let count = self.rescan(db)?;
        #[derive(Serialize)]
        struct Deleted {
            ok: bool,
            count: usize,
        }
        Ok(raw(Deleted { ok: true, count }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::PathBuf;

    struct Lab {
        root: PathBuf,
        db: Store,
        catalog: Catalog,
    }

    impl Lab {
        fn new(label: &str) -> Self {
            let root = std::env::temp_dir()
                .join(format!("witchgrid-models-{label}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            for dir in ["models", "extra", "outside"] {
                fs::create_dir_all(root.join(dir)).unwrap();
            }
            let db = Store::open(&root.join("agent.db")).unwrap();
            let catalog = Catalog {
                canonical: root.join("models").to_str().unwrap().to_owned(),
                extra: vec![root.join("extra").to_str().unwrap().to_owned()],
                ..Default::default()
            };
            Self { root, db, catalog }
        }

        fn path(&self, rel: &str) -> String {
            self.root.join(rel).to_str().unwrap().to_owned()
        }

        fn delete(&mut self, rel: &str) -> Result<String, (StatusCode, String)> {
            let path = self.path(rel);
            self.catalog
                .delete(&self.db, &path)
                .map(|raw| raw.get().to_owned())
                .map_err(|e| (e.status, e.message))
        }
    }

    impl Drop for Lab {
        fn drop(&mut self) {
            let _ = fs::set_permissions(
                self.root.join("models/ro"),
                fs::Permissions::from_mode(0o700),
            );
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn status(result: Result<impl std::fmt::Debug, ApiError>) -> (u16, String) {
        let err = result.unwrap_err();
        (err.status.as_u16(), err.message)
    }

    #[test]
    fn scan_dirs_validation_follows_release_iteration_and_coercion() {
        let ok = |body: &str| scan_dirs_request(body.as_bytes()).unwrap();
        assert_eq!(ok(r#"{"extra":[]}"#), Vec::<String>::new());
        assert_eq!(
            ok(r#"{"extra":["/..a/b..", " /x/ ", "", "  ", "\t/tab\n"]}"#),
            ["/..a/b..", "/x/", "/tab"]
        );
        assert_eq!(ok(r#"{"extra":{"a":"/1","a":"/2"}}"#), ["/1", "/2"]);
        assert_eq!(ok(r#"{"extra":{}}"#), Vec::<String>::new());
        assert_eq!(ok(r#"{"extra":""}"#), Vec::<String>::new());
        assert_eq!(ok(r#"{"extra":"/ /"}"#), ["/", "/"]);
        assert_eq!(ok(r#"{"extra":["/dup1"],"extra":["/dup2"]}"#), ["/dup1"]);
        assert_eq!(ok(r#"{"extra\u0000x":["/nul"]}"#), ["/nul"]);
        assert_eq!(ok(r#"{"extra":["/a\u0000b"]}"#), ["/a\0b"]);
        for (body, code, message) in [
            ("", 500, "internal"),
            ("{", 500, "internal"),
            ("[]", 500, "internal"),
            ("5", 500, "internal"),
            (r#""x""#, 500, "internal"),
            (r#"{"extra":5}"#, 500, "internal"),
            (r#"{"extra":true}"#, 500, "internal"),
            ("null", 400, "extra (array of paths) required"),
            ("{}", 400, "extra (array of paths) required"),
            (r#"{"extra":null}"#, 400, "extra (array of paths) required"),
            (
                r#"{"extra":["rel"]}"#,
                400,
                "scan dirs must be absolute paths: rel",
            ),
            (
                r#"{"extra":["/x","rel"]}"#,
                400,
                "scan dirs must be absolute paths: rel",
            ),
            (
                r#"{"extra":["../a"]}"#,
                400,
                "scan dirs must be absolute paths: ../a",
            ),
            (
                r#"{"extra":[".."]}"#,
                400,
                "scan dirs must be absolute paths: ..",
            ),
            (
                r#"{"extra":["/a/../b"]}"#,
                400,
                "scan dirs must not contain '..': /a/../b",
            ),
            (
                r#"{"extra":["/a/.."]}"#,
                400,
                "scan dirs must not contain '..': /a/..",
            ),
            (
                r#"{"extra":[42]}"#,
                400,
                "scan dirs must be absolute paths: 42",
            ),
            (
                r#"{"extra":[null]}"#,
                400,
                "scan dirs must be absolute paths: null",
            ),
            (
                r#"{"extra":[1.5]}"#,
                400,
                "scan dirs must be absolute paths: 1.5",
            ),
            (
                r#"{"extra":[true]}"#,
                400,
                "scan dirs must be absolute paths: true",
            ),
            (
                r#"{"extra":[1e300]}"#,
                400,
                "scan dirs must be absolute paths: 1e+300",
            ),
            (
                r#"{"extra":[{"a":1}]}"#,
                400,
                r#"scan dirs must be absolute paths: {"a":1}"#,
            ),
            (
                r#"{"extra":[[1,"x"]]}"#,
                400,
                r#"scan dirs must be absolute paths: [1,"x"]"#,
            ),
            (
                r#"{"extra":{"x":1}}"#,
                400,
                "scan dirs must be absolute paths: 1",
            ),
            (
                r#"{"extra":"/abc"}"#,
                400,
                "scan dirs must be absolute paths: a",
            ),
        ] {
            assert_eq!(
                status(scan_dirs_request(body.as_bytes())),
                (code, message.to_owned()),
                "{body}"
            );
        }
    }

    #[test]
    fn delete_request_shapes() {
        for (body, code, message) in [
            ("", 500, "internal"),
            ("{", 500, "internal"),
            ("null", 400, "path required"),
            ("{}", 400, "path required"),
            (r#"{"path":null}"#, 400, "path required"),
            (r#"{"path":""}"#, 400, "path required"),
            (r#"{"path":5}"#, 500, "internal"),
            (r#"{"path":true}"#, 500, "internal"),
            (r#"{"path":["x.gguf"]}"#, 500, "internal"),
            (r#"{"path":{"a":1}}"#, 500, "internal"),
        ] {
            assert_eq!(
                status(delete_request(body.as_bytes())),
                (code, message.to_owned()),
                "{body}"
            );
        }
        assert_eq!(
            delete_request(br#"{"path":"/m/x.gguf","path":5}"#).unwrap(),
            "/m/x.gguf"
        );
    }

    #[test]
    fn path_helpers_match_release() {
        for path in ["..", "/a/../b", "../a", "/a/.."] {
            assert!(has_dotdot(path), "{path}");
        }
        for path in ["/..a/b..", "/a/b", "...", "/a/..b"] {
            assert!(!has_dotdot(path), "{path}");
        }
        assert!(path_under("/m", "/m/x.gguf"));
        assert!(path_under("/m/", "/m/x.gguf"));
        assert!(path_under("/m", "/m//x.gguf"));
        assert!(path_under("/m", "/m"));
        assert!(!path_under("/m", "/m-evil/x.gguf"));
        assert!(!path_under("", "/m/x.gguf"));
    }

    #[test]
    fn delete_outcomes_and_containment() {
        let mut lab = Lab::new("delete");
        for rel in [
            "models/a.gguf",
            "extra/b.gguf",
            "outside/o.gguf",
            "outside/p.gguf",
        ] {
            fs::write(lab.root.join(rel), b"x").unwrap();
        }
        fs::write(lab.root.join("models/notes.txt"), b"x").unwrap();
        fs::create_dir(lab.root.join("models/d.gguf")).unwrap();
        symlink(lab.root.join("outside"), lab.root.join("models/outdir")).unwrap();
        symlink(
            lab.root.join("outside/p.gguf"),
            lab.root.join("models/link.gguf"),
        )
        .unwrap();
        symlink(
            lab.root.join("models/nope"),
            lab.root.join("models/dangling.gguf"),
        )
        .unwrap();
        let forbidden = (403, "path is not under a scan dir".to_owned());
        let err = |r: Result<String, (StatusCode, String)>| {
            let (status, message) = r.unwrap_err();
            (status.as_u16(), message)
        };
        assert_eq!(
            err(lab.delete("models/notes.txt")),
            (400, "only .gguf files can be deleted".into())
        );
        assert_eq!(
            err(lab.delete("models/../outside/o.gguf")),
            (400, "path must not contain '..'".into())
        );
        assert_eq!(err(lab.delete("outside/o.gguf")), forbidden);
        assert_eq!(err(lab.delete("models-evil/x.gguf")), forbidden);
        assert_eq!(
            err(lab.delete("models/missing.gguf")),
            (404, "file not found on this node".into())
        );
        assert_eq!(
            err(lab.delete("models/dangling.gguf")),
            (404, "file not found on this node".into())
        );
        // Rust-only: a symlinked directory cannot carry the delete outside.
        assert_eq!(err(lab.delete("models/outdir/o.gguf")), forbidden);
        assert!(lab.root.join("outside/o.gguf").exists());
        // A symlinked file is unlinked itself; its target stays.
        assert_eq!(
            lab.delete("models/link.gguf").unwrap(),
            r#"{"ok":true,"count":0}"#
        );
        assert!(lab.root.join("outside/p.gguf").exists());
        assert!(!lab.root.join("models/link.gguf").exists());
        // Rust-only: removal failures are 500s (v0.9.7 exits instead).
        let (code, message) = err(lab.delete("models/d.gguf"));
        assert_eq!(code, 500);
        assert!(message.starts_with("delete failed: "), "{message}");
        let ro = lab.root.join("models/ro");
        fs::create_dir(&ro).unwrap();
        fs::write(ro.join("r.gguf"), b"x").unwrap();
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o500)).unwrap();
        // Root bypasses directory permissions. Only check as a normal user.
        if unsafe { libc::geteuid() } != 0 {
            assert_eq!(err(lab.delete("models/ro/r.gguf")).0, 500);
        }
        assert_eq!(
            lab.delete("models/a.gguf").unwrap(),
            r#"{"ok":true,"count":0}"#
        );
        assert_eq!(
            lab.delete("extra/b.gguf").unwrap(),
            r#"{"ok":true,"count":0}"#
        );
        assert!(!lab.root.join("models/a.gguf").exists());
        let nul = format!("{}\0x.gguf", lab.path("models/notes.txt"));
        assert_eq!(
            lab.catalog
                .delete(&lab.db, &nul)
                .map_err(|e| e.status.as_u16())
                .unwrap_err(),
            404
        );
    }

    #[test]
    fn scan_dirs_persist_where_the_release_reads_them() {
        let mut lab = Lab::new("persist");
        let extra = vec![lab.path("extra"), "/never/created".to_owned()];
        let reply = lab.catalog.set_scan_dirs(&lab.db, extra.clone()).unwrap();
        // Release member order: canonical, extra, count.
        assert_eq!(
            reply.get(),
            format!(
                r#"{{"canonical":{},"extra":{},"count":0}}"#,
                json!(lab.path("models")),
                json!(extra)
            )
        );
        assert_eq!(
            lab.catalog.scan_dirs().get(),
            json!({"canonical": lab.path("models"), "extra": extra}).to_string()
        );
        assert_eq!(
            lab.db.setting("scan_dirs_extra").unwrap().unwrap(),
            json!(extra).to_string()
        );
        assert_eq!(
            lab.db.setting("live:scan_dirs").unwrap().unwrap(),
            json!(extra).to_string()
        );
        assert_eq!(lab.db.setting("live:models").unwrap().unwrap(), "[]");
        // A later boot applies the saved list over the environment's.
        let canonical = lab.path("models");
        let booted = Catalog::boot(
            &lab.db,
            Capabilities::default(),
            canonical,
            vec!["/env".into()],
        )
        .unwrap();
        assert_eq!(booted.extra, extra);
        lab.db.set_setting("scan_dirs_extra", "not json").unwrap();
        let canonical = lab.path("models/new/canonical");
        let booted = Catalog::boot(
            &lab.db,
            Capabilities::default(),
            canonical.clone(),
            vec!["/env".into()],
        )
        .unwrap();
        assert_eq!(booted.extra, ["/env"]);
        assert!(Path::new(&canonical).is_dir());
        for key in ["live:caps", "live:runtime"] {
            assert!(lab.db.setting(key).unwrap().is_some(), "{key}");
        }
    }
}
