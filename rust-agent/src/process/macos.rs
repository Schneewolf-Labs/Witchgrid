//! macOS backend. There is no pidfd, so a process group is identified by
//! its leader's PID plus start time (`proc_pidinfo(PROC_PIDTBSDINFO)`,
//! microseconds since the epoch) and re-verified immediately before every
//! `kill(-pgid, sig)`. A group whose leader cannot be verified (exited and
//! reaped, replaced, or unreadable) is never signalled as a bare PGID —
//! the same rule as on Linux.
//!
//! Residual race (documented in PARITY "Install, upgrade and supported
//! targets"): between the identity check and `kill(2)` the leader can exit,
//! be reaped, and its PID be reused by a new session leader, which the
//! signal would then reach. On Linux the pidfd closes this window; on macOS
//! it is bounded by the few instructions between the two system calls and
//! requires a full PID-space wrap in that interval. XNU never hands out a
//! PID that is still in use as a process-group or session ID, so a group
//! whose verified leader is alive (or an unreaped zombie) cannot be
//! impersonated.
//!
//! Evidence for adopting a group launched by another agent uses
//! `KERN_PROCARGS2` (argv and environment), `proc_pidpath` (executable),
//! `PROC_PIDVNODEPATHINFO` (working directory) and `lsof` (listener owned by
//! the group). Liveness of numbers and listeners uses libproc and `netstat`.
//! The `ps`-based v0.9.7 predicates live in `crate::orphans`.

use std::ffi::{CStr, OsStr};
use std::fs;
use std::io;
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use witchgrid_rust_agent::command::{Captured, Limits, capture};
use witchgrid_rust_agent::macos::{
    netstat_has_listener, parse_lsof_pids, parse_procargs2, ps_argv, vnode_path,
};

use super::{ExecWrapper, LaunchMatch, UnmanagedTerm};

/// `<sys/proc.h>` `SZOMB`.
const SZOMB: u32 = 5;
/// System tools at their fixed macOS locations (never resolved via PATH).
const LSOF: &str = "/usr/sbin/lsof";
const NETSTAT: &str = "/usr/sbin/netstat";
const PS: &str = "/bin/ps";
const TOOL_LIMITS: Limits = Limits {
    bytes: 8 << 20,
    timeout: Duration::from_secs(15),
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Info {
    status: u32,
    pgid: i32,
    uids: [u32; 3],
    /// Start time in microseconds since the epoch.
    start_us: u64,
}

impl Info {
    fn live(self) -> bool {
        self.status != SZOMB
    }
}

fn bad_data(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

fn refused(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message)
}

fn absent(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESRCH))
}

/// The OS error after a libproc call that reported failure, or ESRCH when
/// it returned 0 without setting errno (no such process).
fn libproc_error() -> io::Error {
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(0) | None => io::Error::from_raw_os_error(libc::ESRCH),
        _ => error,
    }
}

/// `proc_pidinfo(pid, PROC_PIDTBSDINFO)`.
fn bsdinfo(pid: i32) -> io::Result<Info> {
    if pid <= 0 {
        return Err(io::Error::from_raw_os_error(libc::ESRCH));
    }
    let mut info = MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: info is zeroed, writable storage of exactly `size` bytes for
    // the PROC_PIDTBSDINFO flavor; the result is checked below.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written <= 0 {
        return Err(libproc_error());
    }
    if written != size {
        return Err(bad_data("short proc_bsdinfo"));
    }
    // SAFETY: proc_pidinfo filled the whole structure (it was also zeroed).
    let info = unsafe { info.assume_init() };
    if i64::from(info.pbi_pid) != i64::from(pid) {
        return Err(bad_data("proc_bsdinfo for another PID"));
    }
    Ok(Info {
        status: info.pbi_status,
        pgid: i32::try_from(info.pbi_pgid).map_err(|_| bad_data("PGID out of range"))?,
        uids: [info.pbi_uid, info.pbi_ruid, info.pbi_svuid],
        start_us: info
            .pbi_start_tvsec
            .checked_mul(1_000_000)
            .and_then(|us| us.checked_add(info.pbi_start_tvusec))
            .ok_or_else(|| bad_data("start time out of range"))?,
    })
}

fn session(pid: i32) -> io::Result<i32> {
    // SAFETY: getsid takes a PID and no pointers.
    let sid = unsafe { libc::getsid(pid) };
    if sid < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(sid)
    }
}

/// PIDs in process group `pgid` (`proc_listpgrppids`), each confirmed by
/// its own `proc_bsdinfo` to still be in that group.
fn group_members(pgid: i32) -> io::Result<Vec<(i32, Info)>> {
    if pgid <= 1 {
        return Ok(Vec::new());
    }
    let mut capacity = 256usize;
    let pids = loop {
        let mut buffer = vec![0 as libc::pid_t; capacity];
        let bytes = libc::c_int::try_from(capacity * std::mem::size_of::<libc::pid_t>())
            .map_err(|_| bad_data("too many group members"))?;
        // SAFETY: buffer holds `capacity` pid_t slots, `bytes` in total.
        let count = unsafe { libc::proc_listpgrppids(pgid, buffer.as_mut_ptr().cast(), bytes) };
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        let count = count as usize;
        if count < capacity {
            buffer.truncate(count);
            break buffer;
        }
        capacity *= 4;
    };
    let mut out = Vec::new();
    for pid in pids.into_iter().filter(|pid| *pid > 0) {
        match bsdinfo(pid) {
            Ok(info) if info.pgid == pgid => out.push((pid, info)),
            Ok(_) => {}
            Err(error) if absent(&error) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(out)
}

/// `sysctl({CTL_KERN, KERN_PROCARGS2, pid})`: the raw argument area.
fn procargs(pid: i32) -> io::Result<Vec<u8>> {
    let mut argmax: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>();
    let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
    // SAFETY: two-level integer sysctl read into argmax/len; no new value.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            (&raw mut argmax).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    let mut buffer = vec![0u8; usize::try_from(argmax).map_err(|_| bad_data("ARGMAX"))?];
    let mut size = buffer.len();
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    // SAFETY: buffer has `size` writable bytes; the kernel updates size to
    // the bytes it wrote. No new value is supplied.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buffer.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    buffer.truncate(size);
    Ok(buffer)
}

/// `proc_pidpath`: the executable a process runs.
pub fn executable_path(pid: i32) -> io::Result<PathBuf> {
    let mut buffer = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: buffer has PROC_PIDPATHINFO_MAXSIZE writable bytes.
    let len = unsafe {
        libc::proc_pidpath(
            pid,
            buffer.as_mut_ptr().cast(),
            libc::PROC_PIDPATHINFO_MAXSIZE as u32,
        )
    };
    if len <= 0 {
        return Err(libproc_error());
    }
    buffer.truncate(len as usize);
    Ok(PathBuf::from(OsStr::from_bytes(&buffer)))
}

/// `PROC_PIDVNODEPATHINFO`: the working directory of a process.
fn cwd_path(pid: i32) -> io::Result<PathBuf> {
    let mut info = MaybeUninit::<libc::proc_vnodepathinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    // SAFETY: zeroed, writable storage of `size` bytes for this flavor.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written <= 0 {
        return Err(libproc_error());
    }
    if written != size {
        return Err(bad_data("short proc_vnodepathinfo"));
    }
    // SAFETY: filled by the kernel (and zeroed before).
    let info = unsafe { info.assume_init() };
    // The field is MAXPATHLEN (== PATH_MAX) bytes, which libc spells as
    // [[c_char; 32]; 32]; vnode_path reads all of it.
    if std::mem::size_of_val(&info.pvi_cdir.vip_path) != libc::PATH_MAX as usize {
        return Err(bad_data("vip_path is not MAXPATHLEN bytes"));
    }
    let path = vnode_path(&info.pvi_cdir.vip_path).ok_or_else(|| bad_data("unterminated cwd"))?;
    Ok(PathBuf::from(OsStr::from_bytes(path)))
}

fn run_tool(program: &str, args: &[&str]) -> io::Result<Captured> {
    let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    capture(OsStr::new(program), &args, TOOL_LIMITS)
        .map_err(|error| io::Error::other(format!("{program}: {error:?}")))
}

/// `lsof -t` PIDs. lsof exits 1 with no output when nothing matches.
fn lsof_pids(args: &[&str]) -> io::Result<Vec<i32>> {
    let out = run_tool(LSOF, args)?;
    match out.exit_code {
        0 => {}
        1 if out.stdout.is_empty() => return Ok(Vec::new()),
        code => return Err(io::Error::other(format!("lsof exited {code}"))),
    }
    let text = std::str::from_utf8(&out.stdout).map_err(|_| bad_data("lsof output"))?;
    parse_lsof_pids(text).ok_or_else(|| bad_data("lsof output"))
}

fn same_file(a: &Path, b: &Path) -> io::Result<bool> {
    let a = fs::metadata(a)?;
    let b = fs::metadata(b)?;
    Ok((a.dev(), a.ino()) == (b.dev(), b.ino()))
}

fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

pub struct Boot {
    pub id: String,
    pub uid: u32,
}

impl Boot {
    fn read() -> io::Result<Self> {
        let mut buffer = [0u8; 64];
        let mut len = buffer.len();
        // SAFETY: the name is NUL-terminated; buffer/len describe writable
        // storage and no new value is supplied.
        if unsafe {
            libc::sysctlbyname(
                c"kern.bootsessionuuid".as_ptr(),
                buffer.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        let id = CStr::from_bytes_until_nul(&buffer[..len.min(buffer.len())])
            .map_err(|_| bad_data("boot session UUID"))?
            .to_str()
            .map_err(|_| bad_data("boot session UUID"))?
            .to_owned();
        if id.is_empty() {
            return Err(bad_data("empty boot session UUID"));
        }
        Ok(Self { id, uid: euid() })
    }
}

pub struct ProcessCapabilities(Boot);

impl ProcessCapabilities {
    /// Exercise every identity source the backend relies on against the
    /// agent itself and its group leader, then send signal 0 to the
    /// agent's group through the same verified path as service signals.
    /// When that leader has exited, the signal goes to a helper child's
    /// group instead (the verified path needs a live leader).
    pub fn preflight() -> io::Result<Self> {
        let check = |what: &str, error: io::Error| {
            io::Error::new(
                error.kind(),
                format!("runtime process capability preflight ({what}): {error}"),
            )
        };
        let pid = std::process::id() as i32;
        // SAFETY: getpgrp takes no arguments and queries the calling process.
        let pgid = unsafe { libc::getpgrp() };
        let own = bsdinfo(pid).map_err(|e| check("proc_pidinfo", e))?;
        if pgid <= 0 || own.pgid != pgid || !own.live() {
            return Err(check(
                "process group",
                refused("cannot verify the agent's current process group"),
            ));
        }
        let own_session = session(0).map_err(|e| check("getsid", e))?;
        // The agent holds `pgid` as its PGID, so XNU cannot reuse the number
        // while it runs: an absent leader is one that exited, as when the
        // agent was started by a shell that has since exited (`nohup agent
        // &` over ssh, `sh -c 'agent & exit'`). The agent's own group and
        // session are left as they are either way.
        let leader = match bsdinfo(pgid) {
            Ok(leader) => Some(leader),
            Err(error) if absent(&error) => None,
            Err(error) => return Err(check("group leader proc_pidinfo", error)),
        };
        let leader = match leader {
            Some(leader) if leader.live() => match session(pgid) {
                Ok(sid) if leader.pgid == pgid && sid == own_session => Some(leader),
                Ok(_) => {
                    return Err(check(
                        "group leader",
                        refused("cannot verify the leader of the agent's process group"),
                    ));
                }
                Err(error) if absent(&error) => None,
                Err(error) => return Err(check("getsid", error)),
            },
            // Exited (a zombie, whose PGID XNU may no longer report, or
            // already reaped).
            _ => None,
        };
        let parsed = procargs(pid).map_err(|e| check("KERN_PROCARGS2", e))?;
        parse_procargs2(&parsed).ok_or_else(|| check("KERN_PROCARGS2", bad_data("layout")))?;
        executable_path(pid).map_err(|e| check("proc_pidpath", e))?;
        cwd_path(pid).map_err(|e| check("PROC_PIDVNODEPATHINFO", e))?;
        group_members(pgid).map_err(|e| check("proc_listpgrppids", e))?;
        for tool in [LSOF, NETSTAT, PS] {
            let meta = fs::metadata(tool).map_err(|e| check(tool, e))?;
            if !meta.is_file() {
                return Err(check(tool, refused("not a regular file")));
            }
        }
        port_has_listener(0).map_err(|e| check("netstat", e))?;
        let signalled = match leader {
            Some(leader) => Group {
                pid: pgid,
                ticks: leader.start_us,
            }
            .signal(0),
            // A leaderless group is never signalled as a bare PGID (see the
            // module docs), so prove the verified path on a helper child
            // parked in a new group of its own instead.
            None => helper_group_signal(own_session),
        };
        if !signalled.map_err(|e| check("verified group signal 0", e))? {
            return Err(check("verified group signal 0", refused("group vanished")));
        }
        Ok(Self(
            Boot::read().map_err(|e| check("kern.bootsessionuuid", e))?,
        ))
    }

    /// The process-group signalling mode, for the startup log line.
    pub fn describe_group_signal(&self) -> &'static str {
        "kill(-pgid) after leader identity verification (macOS, no pidfd)"
    }

    pub fn into_boot(self) -> Boot {
        self.0
    }
}

/// Signal 0 through the verified `Group` path to a helper child leading a
/// new process group in the agent's session; the helper is killed and
/// reaped on return. Its PID cannot be reused while it is unreaped.
fn helper_group_signal(own_session: i32) -> io::Result<bool> {
    let helper = super::ProbeChild::spawn()?;
    let pid = helper.pid();
    let info = bsdinfo(pid)?;
    if info.pgid != pid || !info.live() || session(pid)? != own_session {
        return Err(refused(
            "helper is not a live process-group leader in the agent's session",
        ));
    }
    Group {
        pid,
        ticks: info.start_us,
    }
    .signal(0)
}

/// SIGTERM one process the agent did not spawn, after checking that every
/// UID is the agent's effective UID and that the PID still names the same
/// process (start time read before and after the UID check). The residual
/// race before `kill(2)` is the one described in the module docs.
pub fn terminate_unmanaged(pid: i32) -> io::Result<UnmanagedTerm> {
    if pid <= 1 || u32::try_from(pid).ok() == Some(std::process::id()) {
        return Err(refused("unsafe PID"));
    }
    let gone = |error: io::Error| {
        if absent(&error) {
            Ok(UnmanagedTerm::Gone)
        } else {
            Err(error)
        }
    };
    let initial = match bsdinfo(pid) {
        Ok(info) if info.live() => info,
        Ok(_) => return Ok(UnmanagedTerm::Gone),
        Err(error) => return gone(error),
    };
    let uid = euid();
    if initial.uids.iter().any(|&u| u != uid) {
        return Ok(UnmanagedTerm::OtherUser);
    }
    match bsdinfo(pid) {
        Ok(current) if current.start_us == initial.start_us && current.live() => {}
        Ok(_) => return Ok(UnmanagedTerm::Gone),
        Err(error) => return gone(error),
    }
    // SAFETY: a positive, non-agent PID whose identity was just verified.
    if unsafe { libc::kill(pid, libc::SIGTERM) } == 0 {
        Ok(UnmanagedTerm::Signaled)
    } else {
        gone(io::Error::last_os_error())
    }
}

pub struct Group {
    pub pid: i32,
    /// The leader's start time in microseconds since the epoch.
    pub ticks: u64,
}

/// What the leader check found right before a group operation.
enum Leader {
    /// The captured leader (possibly an unreaped zombie) still holds the PID.
    Verified(Info),
    /// No process has the PID, or another process does.
    Unverifiable,
}

impl Group {
    pub fn capture(pid: i32) -> io::Result<Self> {
        if pid <= 1 || u32::try_from(pid).ok() == Some(std::process::id()) {
            return Err(refused("unsafe service PID"));
        }
        let initial = bsdinfo(pid)?;
        if initial.pgid != pid || session(pid)? != pid {
            return Err(refused("service is not a session and process group leader"));
        }
        let current = bsdinfo(pid)?;
        if current.start_us != initial.start_us || current.pgid != pid {
            return Err(refused("service identity changed while capturing it"));
        }
        Ok(Self {
            pid,
            ticks: initial.start_us,
        })
    }

    fn leader(&self) -> io::Result<Leader> {
        match bsdinfo(self.pid) {
            Ok(info) if info.start_us == self.ticks && info.pgid == self.pid => {
                Ok(Leader::Verified(info))
            }
            Ok(_) => Ok(Leader::Unverifiable),
            Err(error) if absent(&error) => Ok(Leader::Unverifiable),
            Err(error) => Err(error),
        }
    }

    pub fn leader_live(&self) -> io::Result<bool> {
        Ok(matches!(self.leader()?, Leader::Verified(info) if info.live()))
    }

    /// Signal the group. Returns false when the group no longer exists.
    /// With an unverifiable leader, an empty group is gone; a nonempty one
    /// reports alive to a signal-0 probe and refuses any real signal.
    pub fn signal(&self, signal: i32) -> io::Result<bool> {
        match self.leader()? {
            Leader::Verified(_) => {
                // Residual race: see the module docs.
                // SAFETY: the leader's PID and start time were verified just
                // above, and self.pid > 1 (checked at capture).
                if unsafe { libc::kill(-self.pid, signal) } == 0 {
                    return Ok(true);
                }
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::ESRCH) {
                    Ok(false)
                } else {
                    Err(error)
                }
            }
            Leader::Unverifiable => {
                if group_members(self.pid)?.is_empty() {
                    Ok(false)
                } else if signal == 0 {
                    Ok(true)
                } else {
                    Err(refused(
                        "process-group leader cannot be verified; refusing to signal the bare PGID",
                    ))
                }
            }
        }
    }

    pub fn cwd_matches(&self, cwd: &Path) -> io::Result<bool> {
        let path = cwd_path(self.pid)?;
        let matches = same_file(&path, cwd)?;
        if !self.leader_live()? {
            return Err(refused(
                "leader changed while reading its working directory",
            ));
        }
        Ok(matches)
    }

    /// v0.9.7 `sigterm_unreceivable` answers false without procfs.
    pub fn leader_ignores_or_blocks_term(&self) -> io::Result<bool> {
        Ok(false)
    }

    /// As on Linux: start time within the persisted launch window, then
    /// every [`Group::validate_launch`] check, accepting an exec wrapper in
    /// place of the executable + argv match only with [`ExecWrapper::Allow`].
    #[allow(clippy::too_many_arguments)]
    pub fn validate_legacy(
        &self,
        boot: &Boot,
        started_epoch: i64,
        program: &Path,
        argv: &[String],
        port: u16,
        expected_env: &[(&str, &str)],
        wrapper: ExecWrapper,
    ) -> io::Result<LaunchMatch> {
        let start = i64::try_from(self.ticks / 1_000_000).map_err(|_| bad_data("start"))?;
        if !self.leader_live()? || !(start - 1..=start + 15).contains(&started_epoch) {
            return Err(refused(
                "legacy leader start time does not match the persisted launch",
            ));
        }
        self.validate(boot, program, argv, port, expected_env, wrapper)
    }

    /// Same UID (effective, real, saved), executable and argv, environment
    /// and a group member owning the TCP listener. Never accepts an exec
    /// wrapper.
    pub fn validate_launch(
        &self,
        boot: &Boot,
        program: &Path,
        argv: &[String],
        port: u16,
        expected_env: &[(&str, &str)],
    ) -> io::Result<()> {
        self.validate(boot, program, argv, port, expected_env, ExecWrapper::Refuse)
            .map(drop)
    }

    fn validate(
        &self,
        boot: &Boot,
        program: &Path,
        argv: &[String],
        port: u16,
        expected_env: &[(&str, &str)],
        wrapper: ExecWrapper,
    ) -> io::Result<LaunchMatch> {
        let Leader::Verified(info) = self.leader()? else {
            return Err(refused("leader is not live"));
        };
        if !info.live() {
            return Err(refused("leader is not live"));
        }
        if info.uids.iter().any(|&uid| uid != boot.uid) {
            return Err(refused("legacy leader UID does not match the agent"));
        }
        let raw = procargs(self.pid)?;
        let args = parse_procargs2(&raw).ok_or_else(|| bad_data("KERN_PROCARGS2 layout"))?;
        let exe = executable_path(self.pid)?;
        let matched = if command_matches(&args.argv, &exe, program, argv)? {
            LaunchMatch::Exact
        } else if wrapper == ExecWrapper::Allow && super::shebang_file(program).unwrap_or(false) {
            LaunchMatch::ExecWrapper { exe }
        } else {
            return Err(refused(
                "legacy leader executable or argv does not match the persisted launch",
            ));
        };
        if expected_env
            .iter()
            .any(|(key, value)| env_value(&args.env, key.as_bytes()) != Some(value.as_bytes()))
        {
            return Err(refused(
                "legacy leader port or pinned GPU environment does not match",
            ));
        }
        if !self.owns_listener(port)? || !self.leader_live()? {
            return Err(refused(
                "legacy group does not own the persisted TCP listener",
            ));
        }
        Ok(matched)
    }

    fn owns_listener(&self, port: u16) -> io::Result<bool> {
        let pgid = self.pid.to_string();
        let tcp = format!("-iTCP:{port}");
        let pids = lsof_pids(&["-nP", "-a", "-g", &pgid, &tcp, "-sTCP:LISTEN", "-t"])?;
        for pid in pids {
            match bsdinfo(pid) {
                Ok(info) if info.pgid == self.pid && info.live() => return Ok(true),
                Ok(_) => {}
                Err(error) if absent(&error) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(false)
    }
}

/// argv as recorded equals the launch, and the executable is `program`;
/// or, for a `#!` script, the interpreter (and its one optional argument)
/// precede the script path as the kernel inserts them.
fn command_matches(
    actual: &[&[u8]],
    exe: &Path,
    program: &Path,
    argv: &[String],
) -> io::Result<bool> {
    let Some((_, rest)) = argv.split_first() else {
        return Ok(false);
    };
    if !program.is_absolute() {
        return Ok(false);
    }
    let expected: Vec<&[u8]> = argv.iter().map(|arg| arg.as_bytes()).collect();
    if actual == expected.as_slice() && same_file(exe, program)? {
        return Ok(true);
    }
    let mut head = Vec::new();
    use std::io::Read;
    fs::File::open(program)?.take(256).read_to_end(&mut head)?;
    let Some(line) = head
        .strip_prefix(b"#!")
        .and_then(|header| header.split(|&b| b == b'\n').next())
    else {
        return Ok(false);
    };
    let mut parts = line
        .trim_ascii()
        .splitn(2, |byte| matches!(byte, b' ' | b'\t'));
    let Some(interpreter) = parts.next().filter(|path| path.starts_with(b"/")) else {
        return Ok(false);
    };
    let mut expected = vec![interpreter];
    if let Some(arg) = parts
        .next()
        .map(<[u8]>::trim_ascii)
        .filter(|s| !s.is_empty())
    {
        expected.push(arg);
    }
    expected.push(program.as_os_str().as_bytes());
    expected.extend(rest.iter().map(|arg| arg.as_bytes()));
    Ok(actual == expected.as_slice() && same_file(exe, Path::new(OsStr::from_bytes(interpreter)))?)
}

fn env_value<'a>(env: &[&'a [u8]], key: &[u8]) -> Option<&'a [u8]> {
    env.iter()
        .find_map(|pair| pair.strip_prefix(key)?.strip_prefix(b"="))
}

/// Other processes with `file` open (`lsof -t`; the agent's own UID's
/// processes are always visible to it).
pub fn open_file_holders(file: &Path) -> io::Result<Vec<i32>> {
    match fs::metadata(file) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    }
    let path = file
        .to_str()
        .ok_or_else(|| bad_data("non-UTF-8 database path"))?;
    let me = std::process::id() as i32;
    Ok(lsof_pids(&["-nP", "-t", "--", path])?
        .into_iter()
        .filter(|pid| *pid != me)
        .collect())
}

/// Whether any live process is in process group `pgid`.
pub fn group_has_members(pgid: i32) -> io::Result<bool> {
    Ok(group_members(pgid)?.iter().any(|(_, info)| info.live()))
}

/// The PID is free for reuse as a service identity: no live process holds
/// it and no other process is in a group with that number.
pub fn number_available(pid: i32) -> io::Result<bool> {
    if pid <= 1 {
        return Ok(false);
    }
    match bsdinfo(pid) {
        Ok(info) if info.live() => Ok(false),
        Ok(_) => Ok(group_members(pid)?.iter().all(|(member, _)| *member == pid)),
        Err(error) if absent(&error) => Ok(group_members(pid)?.is_empty()),
        Err(error) => Err(error),
    }
}

/// Whether any TCP socket is listening on `port` (`netstat -an -p tcp`,
/// which lists every user's sockets).
pub fn port_has_listener(port: u16) -> io::Result<bool> {
    let out = run_tool(NETSTAT, &["-an", "-p", "tcp"])?;
    if out.exit_code != 0 {
        return Err(io::Error::other(format!(
            "netstat exited {}",
            out.exit_code
        )));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(netstat_has_listener(&text, port))
}

/// The argv `ps -o command=` shows for `pid` (v0.9.7's macOS view, lossy
/// for arguments with spaces), or `None` when ps fails.
pub fn ps_column(pid: i32, column: &str) -> Option<String> {
    let args = witchgrid_rust_agent::macos::ps_column_args(pid, column);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = run_tool(PS, &args).ok()?;
    (out.exit_code == 0).then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// One `ps -ax -ww -o pid=,uid=,state=,command=` snapshot, for boot orphan
/// discovery (v0.9.7 runs `pgrep` then per-PID `ps`).
pub fn ps_snapshot() -> Option<String> {
    let out = run_tool(PS, &["-ax", "-ww", "-o", "pid=,uid=,state=,command="]).ok()?;
    (out.exit_code == 0).then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `ps_argv` re-exported for the orphan predicates.
pub fn split_command(command: &str) -> Vec<String> {
    ps_argv(command).into_iter().map(str::to_owned).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // These run only on a macOS host (the CI macos-15 job).
    #[test]
    fn own_identity_is_readable_and_stable() {
        let pid = std::process::id() as i32;
        let a = bsdinfo(pid).unwrap();
        let b = bsdinfo(pid).unwrap();
        assert!(a.live());
        assert_eq!(a.start_us, b.start_us);
        assert_eq!(a.uids, [euid(); 3]);
        let args = procargs(pid).unwrap();
        let parsed = parse_procargs2(&args).unwrap();
        assert!(!parsed.argv.is_empty());
        assert!(executable_path(pid).unwrap().is_absolute());
        assert!(cwd_path(pid).unwrap().is_absolute());
        assert!(matches!(bsdinfo(0), Err(e) if absent(&e)));
    }

    #[test]
    fn spawned_group_is_captured_signalled_and_gone() {
        let mut command = std::process::Command::new("/bin/sleep");
        command.arg("30");
        let mut child = super::super::spawn(&mut command).unwrap();
        let pid = child.id() as i32;
        let group = Group::capture(pid).unwrap();
        assert!(group.leader_live().unwrap());
        assert!(group_has_members(pid).unwrap());
        assert!(!number_available(pid).unwrap());
        assert!(group.signal(libc::SIGTERM).unwrap());
        child.wait().unwrap();
        // Reaped: the leader is unverifiable and the group is empty.
        assert!(!group.signal(0).unwrap());
        assert!(!group.leader_live().unwrap());
        assert!(Group::capture(1).is_err());
    }

    #[test]
    fn tools_answer() {
        assert!(!port_has_listener(0).unwrap());
        let me = std::process::id() as i32;
        assert!(ps_column(me, "command").is_some());
        assert!(ps_snapshot().unwrap().lines().count() > 1);
    }
}
