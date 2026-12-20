//! v0.9.7 `services.hml` process predicates used by boot orphan discovery
//! and history pruning: `host_has_proc`, `proc_runs_binary`, `is_our_uid`,
//! `read_arg_after`, `process_alive` and `discover_orphan_{llama,sd}_servers`'
//! per-process eligibility. Every function takes the procfs root so tests
//! run against a fake tree; production passes `/proc`.
//!
//! Rust is stricter than the release in two places (PARITY "Boot, reap and
//! reconcile"): argv[0] must equal the agent's resolved engine binary and
//! `<pid>/exe` must be that file (v0.9.7 matched the engine *name* anywhere in
//! argv[0]), and all four UIDs must be the agent's (v0.9.7 read the owner of
//! `/proc/<pid>`).
//!
//! On macOS there is no procfs: v0.9.7's `host_has_proc()` is false there and
//! each predicate reads one `ps -o <column>= -p <pid>` instead. Rust does the
//! same through the pure parsers in `witchgrid_rust_agent::macos` (compared
//! with the pinned source by `tests/run_macos_source.py`); the `root`
//! argument is ignored. Boot discovery reads one `ps` snapshot.

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
#[cfg(target_os = "macos")]
use witchgrid_rust_agent::macos::{ps_runs_binary, ps_state_alive, ps_uid_matches};

/// v0.9.7 `STOP_ESCALATE_WINDOW_SECONDS`: a stopped row older than this is
/// never treated as still lingering (its PID is more likely recycled).
pub const STOP_ESCALATE_WINDOW_SECONDS: i64 = 3600;

/// v0.9.7 `host_has_proc`.
#[cfg(target_os = "linux")]
pub fn host_has_proc(root: &Path) -> bool {
    root.join("self").exists()
}

#[cfg(target_os = "linux")]
fn raw_cmdline(root: &Path, pid: i32) -> Option<Vec<u8>> {
    let bytes = fs::read(root.join(pid.to_string()).join("cmdline")).ok()?;
    (!bytes.is_empty()).then_some(bytes)
}

/// `read_arg_after`'s argv: each NUL-terminated segment (a trailing segment
/// without its NUL is dropped, as in v0.9.7). Bytes decode lossily.
#[cfg(target_os = "linux")]
pub fn argv(root: &Path, pid: i32) -> Option<Vec<String>> {
    let bytes = raw_cmdline(root, pid)?;
    let mut out = Vec::new();
    let mut start = 0;
    for (i, byte) in bytes.iter().enumerate() {
        if *byte == 0 {
            out.push(String::from_utf8_lossy(&bytes[start..i]).into_owned());
            start = i + 1;
        }
    }
    Some(out)
}

/// v0.9.7 `read_arg_after`: the argv element after the first exact `name`.
pub fn arg_after<'a>(argv: &'a [String], name: &str) -> Option<&'a str> {
    argv.windows(2)
        .find(|pair| pair[0] == name)
        .map(|pair| pair[1].as_str())
}

/// v0.9.7 `proc_runs_binary` on Linux: `name` appears in argv[0] (the bytes
/// before the first NUL; all bytes when argv[0] is empty).
#[cfg(target_os = "linux")]
pub fn runs_binary_name(root: &Path, pid: i32, name: &str) -> bool {
    let Some(bytes) = raw_cmdline(root, pid) else {
        return false;
    };
    let head = match bytes.iter().position(|b| *b == 0) {
        Some(nul) if nul > 0 => &bytes[..nul],
        _ => &bytes[..],
    };
    head.windows(name.len()).any(|w| w == name.as_bytes())
}

/// v0.9.7 `process_alive` on Linux: `/proc/<pid>/status` state is not
/// Z, X or T.
#[cfg(target_os = "linux")]
pub fn process_alive(root: &Path, pid: i32) -> bool {
    let Ok(status) = fs::read_to_string(root.join(pid.to_string()).join("status")) else {
        return false;
    };
    let Some(index) = status.find("State:") else {
        return false;
    };
    status[index + 6..]
        .chars()
        .find(|c| *c != ' ' && *c != '\t')
        .is_some_and(|state| !matches!(state, 'Z' | 'X' | 'T'))
}

/// All four `Uid:` values in `/proc/<pid>/status` are `uid`.
#[cfg(target_os = "linux")]
pub fn uid_matches(root: &Path, pid: i32, uid: u32) -> bool {
    let Ok(status) = fs::read_to_string(root.join(pid.to_string()).join("status")) else {
        return false;
    };
    let Some(uids) = status.lines().find_map(|line| line.strip_prefix("Uid:")) else {
        return false;
    };
    let uids: Vec<_> = uids.split_ascii_whitespace().collect();
    uids.len() == 4 && uids.iter().all(|value| value.parse() == Ok(uid))
}

/// v0.9.7 `proc_runs_binary` on macOS: `ps -o command=` contains `name`.
#[cfg(target_os = "macos")]
pub fn runs_binary_name(_root: &Path, pid: i32, name: &str) -> bool {
    ps_runs_binary(crate::process::ps_column(pid, "command").as_deref(), name)
}

/// v0.9.7 `process_alive` on macOS: `ps -o state=` is not Z or T.
#[cfg(target_os = "macos")]
pub fn process_alive(_root: &Path, pid: i32) -> bool {
    ps_state_alive(crate::process::ps_column(pid, "state").as_deref())
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(a), Ok(b)) => (a.dev(), a.ino()) == (b.dev(), b.ino()),
        _ => false,
    }
}

/// What an orphan engine process advertises in its argv.
#[derive(Debug, PartialEq, Eq)]
pub struct Orphan {
    pub pid: i32,
    pub port: u16,
    /// `-m <model>`; v0.9.7 matches rows with this model or a null model.
    pub model: Option<String>,
}

/// Why a process is not an adoptable orphan.
#[derive(Debug, PartialEq, Eq)]
pub enum Ineligible {
    /// No readable, nonempty cmdline (exited, or no procfs entry).
    NoProc,
    /// argv[0] is not the resolved engine binary.
    OtherBinary,
    /// argv[0] matches but `<pid>/exe` is another file.
    OtherExecutable,
    /// Already the PID of a running (or Rust-tracked) row.
    Tracked,
    /// Another user's process.
    OtherUid,
    /// No `--port` / `--listen-port` argument (v0.9.7 logs and skips).
    NoPort,
    /// A port argument that is not a TCP port.
    BadPort,
}

/// Where to look for and how to recognize one engine's orphans.
pub struct Target<'a> {
    /// The agent's resolved binary as written into argv[0].
    pub binary: &'a str,
    /// The executable that path resolves to.
    pub program: &'a Path,
    /// `--port` (llama-server) or `--listen-port` (sd-server).
    pub port_flag: &'a str,
}

/// Where eligibility reads a process's argv, executable and UID.
trait View {
    fn argv(&self, pid: i32) -> Option<Vec<String>>;
    fn same_exe(&self, pid: i32, program: &Path) -> bool;
    fn uid_matches(&self, pid: i32, uid: u32) -> bool;
}

/// procfs under `root`.
#[cfg(target_os = "linux")]
struct ProcView<'a>(&'a Path);

#[cfg(target_os = "linux")]
impl View for ProcView<'_> {
    fn argv(&self, pid: i32) -> Option<Vec<String>> {
        argv(self.0, pid)
    }
    fn same_exe(&self, pid: i32, program: &Path) -> bool {
        same_file(&self.0.join(pid.to_string()).join("exe"), program)
    }
    fn uid_matches(&self, pid: i32, uid: u32) -> bool {
        uid_matches(self.0, pid, uid)
    }
}

/// One `ps -ax -o pid=,uid=,state=,command=` snapshot: argv is the command
/// split on spaces (v0.9.7 `read_arg_after`'s macOS view), UID the `uid`
/// column (`is_our_uid`), executable from `proc_pidpath`.
#[cfg(target_os = "macos")]
struct PsView(std::collections::HashMap<i32, (String, String)>);

#[cfg(target_os = "macos")]
impl View for PsView {
    fn argv(&self, pid: i32) -> Option<Vec<String>> {
        let (_, command) = self.0.get(&pid)?;
        (!command.trim().is_empty()).then(|| crate::process::split_command(command))
    }
    fn same_exe(&self, pid: i32, program: &Path) -> bool {
        crate::process::executable_path(pid).is_ok_and(|exe| same_file(&exe, program))
    }
    fn uid_matches(&self, pid: i32, uid: u32) -> bool {
        let column = self.0.get(&pid).map(|(uid, _)| uid.as_str());
        i32::try_from(uid).is_ok_and(|uid| ps_uid_matches(column, uid))
    }
}

/// One process's eligibility, in v0.9.7's check order (binary, tracked,
/// UID, port) with Rust's executable check after the binary name.
#[cfg(all(test, target_os = "linux"))]
pub fn eligible(
    root: &Path,
    pid: i32,
    target: &Target<'_>,
    uid: u32,
    known: &HashSet<i32>,
) -> Result<Orphan, Ineligible> {
    eligible_in(&ProcView(root), pid, target, uid, known)
}

fn eligible_in(
    view: &impl View,
    pid: i32,
    target: &Target<'_>,
    uid: u32,
    known: &HashSet<i32>,
) -> Result<Orphan, Ineligible> {
    let argv = view.argv(pid).ok_or(Ineligible::NoProc)?;
    if argv.first().map(String::as_str) != Some(target.binary) {
        return Err(Ineligible::OtherBinary);
    }
    if !view.same_exe(pid, target.program) {
        return Err(Ineligible::OtherExecutable);
    }
    if known.contains(&pid) {
        return Err(Ineligible::Tracked);
    }
    if !view.uid_matches(pid, uid) {
        return Err(Ineligible::OtherUid);
    }
    let port = arg_after(&argv, target.port_flag).ok_or(Ineligible::NoPort)?;
    let port = port.parse().map_err(|_| Ineligible::BadPort)?;
    Ok(Orphan {
        pid,
        port,
        model: arg_after(&argv, "-m").map(str::to_owned),
    })
}

/// Every adoptable orphan under `root`, in ascending PID order (as `pgrep`
/// lists them). Ineligible processes are skipped silently except for a
/// missing port, which v0.9.7 logs.
#[cfg(target_os = "linux")]
pub fn scan(root: &Path, target: &Target<'_>, uid: u32, known: &HashSet<i32>) -> Vec<Orphan> {
    if !host_has_proc(root) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let pids = entries
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .collect();
    scan_in(&ProcView(root), pids, target, uid, known)
}

/// macOS: every PID of one `ps` snapshot (the `root` is unused).
#[cfg(target_os = "macos")]
pub fn scan(_root: &Path, target: &Target<'_>, uid: u32, known: &HashSet<i32>) -> Vec<Orphan> {
    let Some(snapshot) = crate::process::ps_snapshot() else {
        return Vec::new();
    };
    let rows: std::collections::HashMap<i32, (String, String)> =
        witchgrid_rust_agent::macos::parse_ps_table(&snapshot)
            .into_iter()
            .map(|row| (row.pid, (row.uid.to_owned(), row.command.to_owned())))
            .collect();
    let pids = rows.keys().copied().collect();
    scan_in(&PsView(rows), pids, target, uid, known)
}

fn scan_in(
    view: &impl View,
    mut pids: Vec<i32>,
    target: &Target<'_>,
    uid: u32,
    known: &HashSet<i32>,
) -> Vec<Orphan> {
    pids.retain(|pid| *pid > 1);
    pids.sort_unstable();
    let mut out = Vec::new();
    for pid in pids {
        match eligible_in(view, pid, target, uid, known) {
            Ok(orphan) => out.push(orphan),
            Err(Ineligible::NoPort | Ineligible::BadPort) => {
                eprintln!(
                    "[orphan] pid {pid} no usable {} in argv, can't adopt",
                    target.port_flag
                );
            }
            Err(_) => {}
        }
    }
    out
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(0);

    struct FakeProc {
        root: PathBuf,
        program: PathBuf,
        other: PathBuf,
    }

    impl FakeProc {
        fn new() -> Self {
            let base = std::env::temp_dir().join(format!(
                "witchgrid-fakeproc-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let root = base.join("proc");
            fs::create_dir_all(root.join("self")).unwrap();
            let program = base.join("llama-server");
            let other = base.join("other-llama-server");
            fs::write(&program, b"engine").unwrap();
            fs::write(&other, b"other").unwrap();
            Self {
                root,
                program,
                other,
            }
        }

        fn process(&self, pid: i32, argv: &[&str], uid: u32, exe: &Path, state: &str) {
            let dir = self.root.join(pid.to_string());
            fs::create_dir_all(&dir).unwrap();
            let mut cmdline = Vec::new();
            for arg in argv {
                cmdline.extend_from_slice(arg.as_bytes());
                cmdline.push(0);
            }
            fs::write(dir.join("cmdline"), cmdline).unwrap();
            fs::write(
                dir.join("status"),
                format!("Name:\tx\nState:\t{state} (x)\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
            )
            .unwrap();
            symlink(exe, dir.join("exe")).unwrap();
        }

        fn target(&self) -> Target<'_> {
            Target {
                binary: "llama-server",
                program: &self.program,
                port_flag: "--port",
            }
        }
    }

    impl Drop for FakeProc {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(self.root.parent().unwrap());
        }
    }

    #[test]
    fn argv_and_arg_after_follow_read_arg_after() {
        let fake = FakeProc::new();
        let dir = fake.root.join("7");
        fs::create_dir_all(&dir).unwrap();
        // The trailing segment without a NUL is dropped, as in v0.9.7.
        fs::write(dir.join("cmdline"), b"a\x00--port\x00123\x00-m\x00tail").unwrap();
        let argv = argv(&fake.root, 7).unwrap();
        assert_eq!(argv, ["a", "--port", "123", "-m"]);
        assert_eq!(arg_after(&argv, "--port"), Some("123"));
        // The last element has no successor.
        assert_eq!(arg_after(&argv, "-m"), None);
        assert_eq!(arg_after(&argv, "--missing"), None);
        assert!(super::argv(&fake.root, 8).is_none());
    }

    #[test]
    fn binary_name_and_liveness_predicates() {
        let fake = FakeProc::new();
        fake.process(
            10,
            &["/opt/llama-server", "--port", "1"],
            5,
            &fake.program,
            "S",
        );
        fake.process(11, &["python3", "llama-server"], 5, &fake.program, "Z");
        fake.process(12, &["x", "--port", "1"], 5, &fake.program, "T");
        assert!(runs_binary_name(&fake.root, 10, "llama-server"));
        // Only argv[0] counts.
        assert!(!runs_binary_name(&fake.root, 11, "llama-server"));
        assert!(!runs_binary_name(&fake.root, 99, "llama-server"));
        assert!(process_alive(&fake.root, 10));
        assert!(!process_alive(&fake.root, 11));
        assert!(!process_alive(&fake.root, 12));
        assert!(!process_alive(&fake.root, 99));
        assert!(uid_matches(&fake.root, 10, 5));
        assert!(!uid_matches(&fake.root, 10, 6));
    }

    #[test]
    fn orphan_eligibility() {
        let fake = FakeProc::new();
        let target = fake.target();
        let uid = 1000;
        let args = ["llama-server", "-m", "/m/a.gguf", "--port", "18111"];
        fake.process(100, &args, uid, &fake.program, "S");
        fake.process(101, &args, uid + 1, &fake.program, "S");
        fake.process(
            102,
            &["/usr/bin/llama-server", "--port", "1"],
            uid,
            &fake.program,
            "S",
        );
        fake.process(103, &args, uid, &fake.other, "S");
        fake.process(
            104,
            &["llama-server", "-m", "/m/a.gguf"],
            uid,
            &fake.program,
            "S",
        );
        fake.process(
            105,
            &["llama-server", "--port", "x"],
            uid,
            &fake.program,
            "S",
        );
        fake.process(
            106,
            &["llama-server", "--port", "18112"],
            uid,
            &fake.program,
            "S",
        );
        fake.process(107, &args, uid, &fake.program, "S");
        let known = HashSet::from([107]);
        let check = |pid| eligible(&fake.root, pid, &target, uid, &known);
        assert_eq!(
            check(100),
            Ok(Orphan {
                pid: 100,
                port: 18111,
                model: Some("/m/a.gguf".into())
            })
        );
        assert_eq!(check(101), Err(Ineligible::OtherUid));
        assert_eq!(check(102), Err(Ineligible::OtherBinary));
        assert_eq!(check(103), Err(Ineligible::OtherExecutable));
        assert_eq!(check(104), Err(Ineligible::NoPort));
        assert_eq!(check(105), Err(Ineligible::BadPort));
        assert_eq!(
            check(106),
            Ok(Orphan {
                pid: 106,
                port: 18112,
                model: None
            })
        );
        assert_eq!(check(107), Err(Ineligible::Tracked));
        assert_eq!(check(999), Err(Ineligible::NoProc));
        let found: Vec<i32> = scan(&fake.root, &target, uid, &known)
            .into_iter()
            .map(|o| o.pid)
            .collect();
        assert_eq!(found, [100, 106]);
        // No procfs: nothing to discover.
        let missing = fake.root.join("absent");
        assert!(scan(&missing, &target, uid, &known).is_empty());
    }

    #[test]
    fn sd_targets_read_listen_port() {
        let fake = FakeProc::new();
        let target = Target {
            binary: "/home/x/.witchgrid/sd-server/current/bin/sd-server",
            program: &fake.program,
            port_flag: "--listen-port",
        };
        fake.process(
            200,
            &[
                target.binary,
                "-m",
                "/m/i.gguf",
                "--listen-port",
                "18200",
                "--port",
                "1",
            ],
            7,
            &fake.program,
            "S",
        );
        let orphan = eligible(&fake.root, 200, &target, 7, &HashSet::new()).unwrap();
        assert_eq!(orphan.port, 18200);
    }
}
