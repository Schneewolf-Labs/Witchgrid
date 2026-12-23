//! Linux backend: procfs identity and pidfd process-group signalling.
//!
//! Group signals use `pidfd_send_signal(PIDFD_SIGNAL_PROCESS_GROUP)` on
//! Linux >= 6.9 ([`GroupSignal::PidfdGroup`]). On older kernels (Ubuntu
//! 22.04 HWE / 24.04 ship 6.8) the preflight sees `EINVAL` for that flag
//! and selects [`GroupSignal::KillPgidVerified`]: `kill(-pgid, sig)` only
//! after re-verifying, immediately before the call, that the group is still
//! the captured service's (see `Group::verified_for_kill`).

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use super::{ExecWrapper, LaunchMatch, UnmanagedTerm};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stat {
    state: u8,
    pgid: i32,
    session: i32,
    ticks: u64,
}

impl Stat {
    fn live(self) -> bool {
        !matches!(self.state, b'Z' | b'X' | b'x')
    }
}

pub struct Boot {
    pub id: String,
    pub uid: u32,
    epoch: i64,
    hz: u64,
}

impl Boot {
    fn read() -> io::Result<Self> {
        // SAFETY: sysconf and geteuid take no pointers and do not mutate Rust state.
        let (hz, uid) = unsafe { (libc::sysconf(libc::_SC_CLK_TCK), libc::geteuid()) };
        let hz = u64::try_from(hz)
            .ok()
            .filter(|hz| *hz > 0)
            .ok_or_else(bad_proc)?;
        let epoch = fs::read_to_string("/proc/stat")?
            .lines()
            .find_map(|line| line.strip_prefix("btime "))
            .and_then(|value| value.parse().ok())
            .ok_or_else(bad_proc)?;
        let id = fs::read_to_string("/proc/sys/kernel/random/boot_id")?
            .trim()
            .to_owned();
        if id.is_empty() {
            return Err(bad_proc());
        }
        Ok(Self { id, uid, epoch, hz })
    }

    fn start_epoch(&self, ticks: u64) -> io::Result<i64> {
        let seconds = i64::try_from(ticks / self.hz).map_err(|_| bad_proc())?;
        self.epoch.checked_add(seconds).ok_or_else(bad_proc)
    }
}

/// How service process groups are signalled, chosen once by the preflight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupSignal {
    /// Linux >= 6.9: `pidfd_send_signal` with `PIDFD_SIGNAL_PROCESS_GROUP`
    /// on the captured leader's pidfd. Immune to PID reuse.
    PidfdGroup,
    /// Older kernels: `kill(-pgid, sig)` after re-verifying the group's
    /// identity right before the call, with a documented residual window.
    KillPgidVerified,
}

impl GroupSignal {
    pub fn describe(self) -> &'static str {
        match self {
            Self::PidfdGroup => "pidfd process-group signals (Linux >= 6.9)",
            Self::KillPgidVerified => {
                "verified kill(-pgid) fallback (kernel lacks PIDFD_SIGNAL_PROCESS_GROUP; Linux >= 6.9 recommended)"
            }
        }
    }
}

/// The mode every `Group` uses, fixed by the first successful preflight.
static GROUP_SIGNAL: OnceLock<GroupSignal> = OnceLock::new();

fn group_signal_mode() -> GroupSignal {
    GROUP_SIGNAL
        .get()
        .copied()
        .unwrap_or(GroupSignal::PidfdGroup)
}

/// `WITCHGRID_RUST_FORCE_PGID_FALLBACK=1` selects the fallback on kernels
/// that support the pidfd group flag, so its tests run on any host. Honoured
/// only in test and debug builds; release builds ignore it.
pub const FORCE_PGID_FALLBACK_ENV: &str = "WITCHGRID_RUST_FORCE_PGID_FALLBACK";

fn force_pgid_fallback() -> bool {
    cfg!(any(test, debug_assertions))
        && std::env::var_os(FORCE_PGID_FALLBACK_ENV).is_some_and(|value| value == "1")
}

pub struct ProcessCapabilities {
    boot: Boot,
    group_signal: GroupSignal,
}

impl ProcessCapabilities {
    pub fn preflight() -> io::Result<Self> {
        let identity = probe_proc_identity()
            .map_err(|error| preflight_error("procfs identity access", error))?;
        let mode = match leader_pidfd(&identity)? {
            Some(pidfd) => leader_mode(&pidfd, identity.pgid)?,
            // Started by a shell that has since exited (`nohup agent &` over
            // ssh, cron/@reboot, `sh -c 'agent & exit'`): the group has no
            // leader to probe. The agent's own pgid/session stay untouched.
            None => leaderless_mode(&identity)?,
        };
        let group_signal = *GROUP_SIGNAL.get_or_init(|| mode);
        Ok(Self {
            boot: identity.boot,
            group_signal,
        })
    }

    pub fn group_signal(&self) -> GroupSignal {
        self.group_signal
    }

    pub fn describe_group_signal(&self) -> &'static str {
        self.group_signal().describe()
    }

    pub fn into_boot(self) -> Boot {
        self.boot
    }
}

fn preflight_error(check: &str, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("runtime process capability preflight ({check}): {error}"),
    )
}

const GROUP_CHECK: &str = "pidfd_send_signal process-group signal 0";

struct Identity {
    boot: Boot,
    pgid: i32,
    session: i32,
    /// The pinned `/proc/<pgid>` of a live leader of the agent's group, or
    /// `None` when that leader has exited (absent or a zombie).
    leader: Option<File>,
}

fn probe_proc_identity() -> io::Result<Identity> {
    let pid = std::process::id();
    // SAFETY: getpgrp takes no arguments and queries the calling process.
    let pgid = unsafe { libc::getpgrp() };
    let own = File::open(format!("/proc/{pid}"))?;
    let path = proc_path(&own);
    let status = fs::read_to_string(path.join("status"))?;
    let namespace_pid = status
        .lines()
        .find_map(|line| line.strip_prefix("NSpid:"))
        .and_then(|pids| pids.trim().parse().ok());
    if namespace_pid != Some(pid) || !same_file(&path, Path::new("/proc/self"))? {
        return Err(refused("procfs does not match the current PID namespace"));
    }
    let own_stat = stat(&path)?;
    if pgid <= 0 || own_stat.pgid != pgid || !own_stat.live() {
        return Err(refused("cannot verify the agent's current process group"));
    }
    // Exercise the procfs surfaces used for identity and legacy listener checks
    // on the agent itself. The contents of argv and the environment are unused.
    for name in ["cmdline", "environ"] {
        io::copy(&mut File::open(path.join(name))?.take(1), &mut io::sink())?;
    }
    for name in ["cwd", "exe"] {
        fs::metadata(path.join(name))?;
    }
    fs::read_dir(path.join("fd"))?.next().transpose()?;
    fs::read_dir("/proc")?.next().transpose()?;
    listeners(&path.join("net"), 0)?;

    // A process-group pidfd signal needs the group's leader PID. When the
    // agent is a member, use the leader of its own group with signal 0 only.
    // The agent holds `pgid` as its PGID, so the number cannot be recycled
    // while it runs: an absent `/proc/<pgid>` is the exited leader.
    let leader = match File::open(format!("/proc/{pgid}")) {
        Ok(leader) => Some(leader),
        Err(error) if absent(&error) => None,
        Err(error) => return Err(error),
    };
    let leader = match leader.map(|dir| (stat(&proc_path(&dir)), dir)) {
        None => None,
        Some((Err(error), _)) if absent(&error) => None,
        Some((Err(error), _)) => return Err(error),
        Some((Ok(leader_stat), _))
            if leader_stat.pgid != pgid || leader_stat.session != own_stat.session =>
        {
            return Err(refused(
                "cannot verify the leader of the agent's process group",
            ));
        }
        Some((Ok(leader_stat), _)) if !leader_stat.live() => None,
        Some((Ok(_), dir)) => Some(dir),
    };
    Ok(Identity {
        boot: Boot::read()?,
        pgid,
        session: own_stat.session,
        leader,
    })
}

/// A pidfd for the live leader of the agent's group, or `None` when the
/// leader exits before or while the pidfd is opened.
fn leader_pidfd(identity: &Identity) -> io::Result<Option<OwnedFd>> {
    let Some(leader) = &identity.leader else {
        return Ok(None);
    };
    let pidfd = match open_pidfd(identity.pgid) {
        Ok(pidfd) => pidfd,
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => return Ok(None),
        Err(error) => return Err(preflight_error("pidfd_open", error)),
    };
    // The proc directory pins the inspected identity across pidfd_open.
    // A vanished leader must not let a recycled PID pass the probe: the
    // pidfd is used only if the pinned leader is still live afterwards.
    let recheck = "procfs group leader recheck";
    match stat(&proc_path(leader)) {
        Ok(current) if current.pgid != identity.pgid => Err(preflight_error(recheck, bad_proc())),
        Ok(current) if current.live() => Ok(Some(pidfd)),
        Ok(_) => Ok(None),
        Err(error) if absent(&error) => Ok(None),
        Err(error) => Err(preflight_error(recheck, error)),
    }
}

fn probe_group_flag(pidfd: &OwnedFd) -> io::Result<()> {
    if force_pgid_fallback() {
        Err(io::Error::from_raw_os_error(libc::EINVAL))
    } else {
        send_group_signal(pidfd, 0)
    }
}

/// The mode, probed through the live leader of the agent's own group.
fn leader_mode(pidfd: &OwnedFd, pgid: i32) -> io::Result<GroupSignal> {
    match probe_group_flag(pidfd) {
        Ok(()) => Ok(GroupSignal::PidfdGroup),
        Err(error) if error.raw_os_error() == Some(libc::EINVAL) => {
            fallback_mode(pidfd, pgid, error)
        }
        Err(error) => Err(preflight_error(GROUP_CHECK, error)),
    }
}

/// EINVAL from the group probe can only mean an unknown flag (signal 0,
/// null info and a fresh pidfd are valid) if the same call without the
/// group flag succeeds. Anything else fails as before. Then exercise the
/// fallback's kill(-pgid) on the agent's own group, which needs no leader.
fn fallback_mode(pidfd: &OwnedFd, pgid: i32, flag_error: io::Error) -> io::Result<GroupSignal> {
    send_signal(pidfd, 0).map_err(|_| preflight_error(GROUP_CHECK, flag_error))?;
    // SAFETY: signal 0 delivers nothing; pgid > 0 is the agent's own group
    // (verified by probe_proc_identity), which the agent keeps alive.
    if unsafe { libc::kill(-pgid, 0) } != 0 {
        return Err(preflight_error(
            "kill process-group signal 0",
            io::Error::last_os_error(),
        ));
    }
    Ok(GroupSignal::KillPgidVerified)
}

/// The mode when the agent's group has no live leader. The flag is probed
/// on the agent's own pidfd first: the agent leads no group, so a kernel
/// with `PIDFD_SIGNAL_PROCESS_GROUP` answers ESRCH and one without it
/// EINVAL (then the fallback is verified exactly as with a leader, without
/// forking). ESRCH proves only that the flag is known, so delivery is then
/// proven with signal 0 to a helper child parked in its own new group.
fn leaderless_mode(identity: &Identity) -> io::Result<GroupSignal> {
    let own = open_pidfd(std::process::id() as i32)
        .map_err(|error| preflight_error("pidfd_open", error))?;
    match probe_group_flag(&own) {
        Err(error) if error.raw_os_error() == Some(libc::EINVAL) => {
            fallback_mode(&own, identity.pgid, error)
        }
        Ok(()) => helper_mode(identity.session),
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => helper_mode(identity.session),
        Err(error) => Err(preflight_error(GROUP_CHECK, error)),
    }
}

fn helper_mode(session: i32) -> io::Result<GroupSignal> {
    let check = "process-group probe helper";
    let helper = super::ProbeChild::spawn().map_err(|error| preflight_error(check, error))?;
    let pid = helper.pid();
    // The helper is the agent's unreaped child, so its PID cannot be
    // recycled until `helper` is dropped; the checks below confirm it is the
    // session-local group leader the probe needs.
    let dir = File::open(format!("/proc/{pid}")).map_err(|error| preflight_error(check, error))?;
    let initial = stat(&proc_path(&dir)).map_err(|error| preflight_error(check, error))?;
    if initial.pgid != pid || initial.session != session || !initial.live() {
        return Err(preflight_error(
            check,
            refused("helper is not a live process-group leader in the agent's session"),
        ));
    }
    let pidfd = open_pidfd(pid).map_err(|error| preflight_error("pidfd_open", error))?;
    send_group_signal(&pidfd, 0).map_err(|error| preflight_error(GROUP_CHECK, error))?;
    Ok(GroupSignal::PidfdGroup)
}

fn bad_proc() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "unexpected Linux proc data")
}

fn refused(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message)
}

fn absent(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESRCH))
}

fn stat(path: &Path) -> io::Result<Stat> {
    parse_stat(&fs::read(path.join("stat"))?).ok_or_else(bad_proc)
}

fn parse_stat(raw: &[u8]) -> Option<Stat> {
    // The process name may contain closing parentheses, spaces and non-UTF-8 bytes.
    let end = raw.iter().rposition(|&byte| byte == b')')?;
    let mut fields = std::str::from_utf8(raw.get(end + 2..)?)
        .ok()?
        .split_ascii_whitespace();
    let state = *fields.next()?.as_bytes().first()?;
    let pgid = fields.nth(1)?.parse().ok()?;
    let session = fields.next()?.parse().ok()?;
    let ticks = fields.nth(15)?.parse().ok()?;
    Some(Stat {
        state,
        pgid,
        session,
        ticks,
    })
}

pub struct Group {
    pub pid: i32,
    pub ticks: u64,
    proc_dir: File,
    pidfd: OwnedFd,
    mode: GroupSignal,
}

fn open_pidfd(pid: i32) -> io::Result<OwnedFd> {
    // SAFETY: pidfd_open takes a positive PID and zero flags, with no pointers.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful pidfd_open returns an owned, open file descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

fn send_group_signal(pidfd: &OwnedFd, signal: i32) -> io::Result<()> {
    // Linux 6.9's process-group flag targets the kernel PID object held
    // by the fd even after the leader is reaped or its number is recycled.
    const PIDFD_SIGNAL_PROCESS_GROUP: libc::c_uint = 1 << 2;
    // SAFETY: the caller supplies an owned pidfd for a verified group leader.
    // A null siginfo requests the kernel-generated signal information.
    let result = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            signal,
            std::ptr::null::<libc::siginfo_t>(),
            PIDFD_SIGNAL_PROCESS_GROUP,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// `pidfd_send_signal` to the pidfd's own process (no group flag; Linux 5.1+).
fn send_signal(pidfd: &OwnedFd, signal: i32) -> io::Result<()> {
    // SAFETY: an owned pidfd; null siginfo requests kernel-generated info.
    let result = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            signal,
            std::ptr::null::<libc::siginfo_t>(),
            0u32,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// SIGTERM one process the agent did not spawn, pinned by a pidfd so a
/// recycled PID can never be signaled: the `/proc/<pid>` directory opened
/// first must still describe the same process (start ticks) after
/// `pidfd_open`, and all four UIDs must be the agent's effective UID.
pub fn terminate_unmanaged(pid: i32) -> io::Result<UnmanagedTerm> {
    if pid <= 1 || u32::try_from(pid).ok() == Some(std::process::id()) {
        return Err(refused("unsafe PID"));
    }
    let gone = |error: io::Error| {
        if absent(&error) || error.raw_os_error() == Some(libc::ESRCH) {
            Ok(UnmanagedTerm::Gone)
        } else {
            Err(error)
        }
    };
    let proc_dir = match File::open(format!("/proc/{pid}")) {
        Ok(dir) => dir,
        Err(error) => return gone(error),
    };
    let path = proc_path(&proc_dir);
    let initial = match stat(&path) {
        Ok(initial) => initial,
        Err(error) => return gone(error),
    };
    let pidfd = match open_pidfd(pid) {
        Ok(pidfd) => pidfd,
        Err(error) => return gone(error),
    };
    match stat(&path) {
        Ok(current) if current.ticks == initial.ticks => {}
        Ok(_) => return Ok(UnmanagedTerm::Gone),
        Err(error) => return gone(error),
    }
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    let status = match fs::read_to_string(path.join("status")) {
        Ok(status) => status,
        Err(error) => return gone(error),
    };
    let uids: Vec<&str> = status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .map(|uids| uids.split_ascii_whitespace().collect())
        .unwrap_or_default();
    if uids.len() != 4 || !uids.iter().all(|uid| uid.parse() == Ok(euid)) {
        return Ok(UnmanagedTerm::OtherUser);
    }
    // The pidfd was verified against the pinned /proc entry above.
    match send_signal(&pidfd, libc::SIGTERM) {
        Ok(()) => Ok(UnmanagedTerm::Signaled),
        Err(error) => gone(error),
    }
}

impl Group {
    pub fn capture(pid: i32) -> io::Result<Self> {
        if pid <= 1 || u32::try_from(pid).ok() == Some(std::process::id()) {
            return Err(refused("unsafe service PID"));
        }
        let proc_dir = File::open(format!("/proc/{pid}"))?;
        let path = proc_path(&proc_dir);
        let initial = stat(&path)?;
        if initial.pgid != pid || initial.session != pid {
            return Err(refused("service is not a session and process group leader"));
        }
        let pidfd = open_pidfd(pid)?;
        // The opened proc directory belongs to the old process even after
        // numeric PID reuse. Confirm it is still valid after acquiring the pidfd.
        let final_stat = stat(&path)?;
        if final_stat.ticks != initial.ticks || final_stat.pgid != pid || final_stat.session != pid
        {
            return Err(refused("service identity changed while opening pidfd"));
        }
        Ok(Self {
            pid,
            ticks: initial.ticks,
            proc_dir,
            pidfd,
            mode: group_signal_mode(),
        })
    }

    /// Use `mode` for this group regardless of the preflight's choice, so
    /// the fallback can be tested on kernels with the pidfd group flag.
    #[cfg(test)]
    pub fn with_mode(mut self, mode: GroupSignal) -> Self {
        self.mode = mode;
        self
    }

    pub fn leader_live(&self) -> io::Result<bool> {
        match stat(&proc_path(&self.proc_dir)) {
            Ok(status) => Ok(status.live()),
            Err(error) if absent(&error) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Signal the group. Returns false when the group no longer exists or,
    /// in the fallback mode, can no longer be verified as this service's.
    pub fn signal(&self, signal: i32) -> io::Result<bool> {
        let result = match self.mode {
            GroupSignal::PidfdGroup => send_group_signal(&self.pidfd, signal),
            GroupSignal::KillPgidVerified => {
                if !self.verified_for_kill()? {
                    return Ok(false);
                }
                // SAFETY: self.pid > 1 (checked at capture) and the group was
                // verified as this service's just above. Residual TOCTOU
                // window: PGID `pid` is kept out of PID allocation while any
                // task (the leader, even as an unreaped zombie, or any member)
                // still holds it as PID, PGID or SID. A different group can
                // therefore only be hit if the leader is reaped and every
                // verified member exits, and the number is recycled into a
                // new session leader, all between the check and this call.
                // That is strictly narrower than v0.9.7's unguarded
                // kill(-pgid), and Linux >= 6.9 (`PidfdGroup`) closes it.
                if unsafe { libc::kill(-self.pid, signal) } == 0 {
                    Ok(())
                } else {
                    Err(io::Error::last_os_error())
                }
            }
        };
        match result {
            Ok(()) => Ok(true),
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Fallback-mode identity check before `kill(-pgid)`. True when either
    /// - the captured leader still exists (live or an unreaped zombie): its
    ///   pinned `/proc/<pid>` directory still answers with the captured start
    ///   ticks, PGID and SID, and its pidfd accepts signal 0 — while it
    ///   exists the PGID cannot be recycled; or
    /// - the leader is gone, no other task holds the number (a task at
    ///   `/proc/<pid>` means the number was recycled, so the old group had
    ///   emptied), and at least one process (live or an unreaped zombie) is
    ///   in session and process group `pid`, started no earlier than the
    ///   captured leader (same boot, so the start ticks compare), and runs
    ///   entirely as the agent's UID. A zombie member still holds the PGID
    ///   (`kill(-pgid, 0)` succeeds), so it pins the number exactly as a
    ///   live member does, and `PidfdGroup` mode sees the same group.
    ///
    /// False means nothing verifies: treat the group as gone, signal nothing.
    fn verified_for_kill(&self) -> io::Result<bool> {
        match stat(&proc_path(&self.proc_dir)) {
            Ok(leader) => {
                if leader.ticks != self.ticks
                    || leader.pgid != self.pid
                    || leader.session != self.pid
                {
                    return Ok(false);
                }
                match send_signal(&self.pidfd, 0) {
                    Ok(()) => return Ok(true),
                    // Exited between the two reads; judge by the members.
                    Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
                    Err(error) => return Err(error),
                }
            }
            Err(error) if absent(&error) => {}
            Err(error) => return Err(error),
        }
        match fs::symlink_metadata(format!("/proc/{}", self.pid)) {
            Ok(_) => return Ok(false),
            Err(error) if absent(&error) => {}
            Err(error) => return Err(error),
        }
        verified_member(self.pid, self.ticks)
    }

    pub fn cwd_matches(&self, cwd: &Path) -> io::Result<bool> {
        same_file(&proc_path(&self.proc_dir).join("cwd"), cwd)
    }

    pub fn leader_ignores_or_blocks_term(&self) -> io::Result<bool> {
        let status = match fs::read_to_string(proc_path(&self.proc_dir).join("status")) {
            Ok(status) => status,
            Err(error) if absent(&error) => return Ok(false),
            Err(error) => return Err(error),
        };
        let term = 1u64 << (libc::SIGTERM - 1);
        Ok(status
            .lines()
            .filter_map(|line| {
                line.strip_prefix("SigBlk:")
                    .or_else(|| line.strip_prefix("SigIgn:"))
            })
            .filter_map(|hex| u64::from_str_radix(hex.trim(), 16).ok())
            .any(|mask| mask & term != 0))
    }

    /// Evidence that a row launched by another agent is this exact group:
    /// start time, UID, executable + argv (`program` is argv[0] resolved
    /// as the launcher's exec did), every `expected_env` pair, and a live
    /// member owning the row's TCP listener. With [`ExecWrapper::Allow`], a
    /// `#!` argv[0] whose process has since exec'd into another program is
    /// accepted in place of the executable + argv match; every other check
    /// still applies.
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
        let start = boot.start_epoch(self.ticks)?;
        if !self.leader_live()? || !(start - 1..=start + 15).contains(&started_epoch) {
            return Err(refused(
                "legacy leader start time does not match the persisted launch",
            ));
        }
        self.validate(boot, program, argv, port, expected_env, wrapper)
    }

    /// Every `validate_legacy` check except the start time: same UID,
    /// executable and argv, environment and a group-owned listener. Boot
    /// orphan adoption uses this: the adopted row's `started_at` may predate
    /// the surviving process (v0.9.7 picks the newest matching history row).
    /// Never accepts an exec wrapper.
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
        let path = proc_path(&self.proc_dir);
        if !self.leader_live()? {
            return Err(refused("leader is not live"));
        }
        let uid = fs::read_to_string(path.join("status"))?
            .lines()
            .find_map(|line| line.strip_prefix("Uid:"))
            .map(|uids| {
                uids.split_ascii_whitespace()
                    .map(str::parse::<u32>)
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()
            .map_err(|_| bad_proc())?
            .ok_or_else(bad_proc)?;
        if uid.len() != 4 || uid.iter().any(|&uid| uid != boot.uid) {
            return Err(refused("legacy leader UID does not match the agent"));
        }
        let matched = if command_matches(&path, program, argv)? {
            LaunchMatch::Exact
        } else if wrapper == ExecWrapper::Allow && super::shebang_file(program).unwrap_or(false) {
            let exe = fs::read_link(path.join("exe")).map_err(|_| refused(COMMAND_MISMATCH))?;
            LaunchMatch::ExecWrapper { exe }
        } else {
            return Err(refused(COMMAND_MISMATCH));
        };
        let env = read_bounded(&path.join("environ"), 1_048_576)?;
        if expected_env
            .iter()
            .any(|(key, value)| env_value(&env, key.as_bytes()) != Some(value.as_bytes()))
        {
            return Err(refused(
                "legacy leader port or pinned GPU environment does not match",
            ));
        }
        if !group_owns_listener(&path, self.pid, port)? || !self.leader_live()? {
            return Err(refused(
                "legacy group does not own the persisted TCP listener",
            ));
        }
        Ok(matched)
    }
}

const COMMAND_MISMATCH: &str =
    "legacy leader executable or argv does not match the persisted launch";

fn proc_path(dir: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()))
}

fn same_file(a: &Path, b: &Path) -> io::Result<bool> {
    let a = fs::metadata(a)?;
    let b = fs::metadata(b)?;
    Ok((a.dev(), a.ino()) == (b.dev(), b.ino()))
}

/// Other processes of this UID with `file` open, found through
/// `/proc/<pid>/fd`. v0.9.7 takes no owner lock but keeps its database open
/// for its whole life, so an open descriptor marks a live owner.
pub fn open_file_holders(file: &Path) -> io::Result<Vec<i32>> {
    let target = match fs::metadata(file) {
        Ok(meta) => (meta.dev(), meta.ino()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let me = std::process::id();
    let mut holders = Vec::new();
    for entry in fs::read_dir("/proc")? {
        let Ok(entry) = entry else { continue };
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == me {
            continue;
        }
        // Unreadable (other UID) or vanished processes are not ours to judge.
        let Ok(fds) = fs::read_dir(entry.path().join("fd")) else {
            continue;
        };
        let held = fds
            .flatten()
            .any(|fd| fs::metadata(fd.path()).is_ok_and(|meta| (meta.dev(), meta.ino()) == target));
        if held {
            holders.push(i32::try_from(pid).map_err(|_| bad_proc())?);
        }
    }
    Ok(holders)
}

fn read_bounded(path: &Path, max: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?.take(max + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(bad_proc());
    }
    Ok(bytes)
}

fn command_matches(proc: &Path, program: &Path, argv: &[String]) -> io::Result<bool> {
    let Some((_, rest)) = argv.split_first() else {
        return Ok(false);
    };
    if !program.is_absolute() {
        return Ok(false);
    }
    let bytes = read_bounded(&proc.join("cmdline"), 1_048_576)?;
    let actual: Vec<_> = bytes
        .strip_suffix(&[0])
        .unwrap_or(&bytes)
        .split(|byte| *byte == 0)
        .collect();
    let expected: Vec<_> = argv.iter().map(|arg| arg.as_bytes()).collect();
    if actual == expected && same_file(&proc.join("exe"), program)? {
        return Ok(true);
    }
    let mut head = Vec::new();
    File::open(program)?.take(256).read_to_end(&mut head)?;
    // Linux inserts the shebang interpreter and its single optional
    // argument before the script path. Rewriting wrappers fail closed.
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
    Ok(actual == expected
        && same_file(
            &proc.join("exe"),
            Path::new(std::ffi::OsStr::from_bytes(interpreter)),
        )?)
}

fn env_value<'a>(env: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    env.split(|&byte| byte == 0)
        .find_map(|pair| pair.strip_prefix(key)?.strip_prefix(b"="))
}

fn members(pgid: i32) -> io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
        if !entry
            .file_name()
            .as_encoded_bytes()
            .iter()
            .all(u8::is_ascii_digit)
        {
            continue;
        }
        let path = entry.path();
        match stat(&path) {
            Ok(status) if status.pgid == pgid && status.session == pgid => out.push(path),
            Ok(_) => {}
            Err(error) if absent(&error) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(out)
}

/// A process in session and process group `pgid`, started at or after
/// `leader_ticks`, whose four UIDs are all the agent's effective UID. Zombies
/// count: an unreaped member still holds the PGID, so the group is present
/// (as `kill(-pgid, 0)` and the pidfd group signal report) and the number
/// cannot be recycled while it exists. Each
/// candidate is read through its own opened `/proc/<pid>` directory so the
/// checks describe one process even if its number is reused meanwhile.
fn verified_member(pgid: i32, leader_ticks: u64) -> io::Result<bool> {
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    for path in members(pgid)? {
        let dir = match File::open(&path) {
            Ok(dir) => dir,
            Err(error) if absent(&error) => continue,
            Err(error) => return Err(error),
        };
        let pinned = proc_path(&dir);
        let member = match stat(&pinned) {
            Ok(member) => member,
            Err(error) if absent(&error) => continue,
            Err(error) => return Err(error),
        };
        if member.pgid != pgid || member.session != pgid || member.ticks < leader_ticks {
            continue;
        }
        let status = match fs::read_to_string(pinned.join("status")) {
            Ok(status) => status,
            Err(error) if absent(&error) => continue,
            Err(error) => return Err(error),
        };
        let uids: Vec<&str> = status
            .lines()
            .find_map(|line| line.strip_prefix("Uid:"))
            .map(|uids| uids.split_ascii_whitespace().collect())
            .unwrap_or_default();
        if uids.len() == 4 && uids.iter().all(|uid| uid.parse() == Ok(euid)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether any live process is in session/process group `pgid` (v0.9.7
/// `group_alive`, read from procfs instead of probing with a signal).
pub fn group_has_members(pgid: i32) -> io::Result<bool> {
    if pgid <= 1 {
        return Ok(false);
    }
    for path in members(pgid)? {
        match stat(&path) {
            Ok(status) if status.live() => return Ok(true),
            Ok(_) => {}
            Err(error) if absent(&error) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

pub fn number_available(pid: i32) -> io::Result<bool> {
    if pid <= 1 {
        return Ok(false);
    }
    let path = PathBuf::from(format!("/proc/{pid}"));
    match stat(&path) {
        Ok(status) if status.live() => Ok(false),
        Ok(_) => Ok(members(pid)?.iter().all(|p| p == &path)),
        Err(error) if absent(&error) => Ok(members(pid)?.is_empty()),
        Err(error) => Err(error),
    }
}

fn listeners(net: &Path, port: u16) -> io::Result<HashSet<u64>> {
    let mut out = HashSet::new();
    for proto in ["tcp", "tcp6"] {
        let text = match fs::read_to_string(net.join(proto)) {
            Ok(text) => text,
            Err(error) if proto == "tcp6" && absent(&error) => continue,
            Err(error) => return Err(error),
        };
        for line in text.lines().skip(1) {
            let mut fields = line.split_ascii_whitespace().skip(1);
            let local_port = fields
                .next()
                .and_then(|field| field.rsplit_once(':'))
                .and_then(|(_, p)| u16::from_str_radix(p, 16).ok());
            if fields.nth(1) == Some("0A") && local_port == Some(port) {
                out.insert(
                    fields
                        .nth(5)
                        .and_then(|s| s.parse().ok())
                        .ok_or_else(bad_proc)?,
                );
            }
        }
    }
    Ok(out)
}

pub fn port_has_listener(port: u16) -> io::Result<bool> {
    Ok(!listeners(Path::new("/proc/self/net"), port)?.is_empty())
}

fn group_owns_listener(proc: &Path, pid: i32, port: u16) -> io::Result<bool> {
    let inodes = listeners(&proc.join("net"), port)?;
    if inodes.is_empty() {
        return Ok(false);
    }
    for member in members(pid)? {
        let dir = match File::open(member) {
            Ok(dir) => dir,
            Err(error) if absent(&error) => continue,
            Err(error) => return Err(error),
        };
        let path = proc_path(&dir);
        let member_stat = match stat(&path) {
            Ok(status) => status,
            Err(error) if absent(&error) => continue,
            Err(error) => return Err(error),
        };
        if member_stat.pgid != pid || member_stat.session != pid || !member_stat.live() {
            continue;
        }
        let entries = match fs::read_dir(path.join("fd")) {
            Ok(entries) => entries,
            Err(error) if absent(&error) => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            let link = match fs::read_link(entry?.path()) {
                Ok(link) => link,
                Err(error) if absent(&error) => continue,
                Err(error) => return Err(error),
            };
            let inode = link
                .to_str()
                .and_then(|link| link.strip_prefix("socket:["))
                .and_then(|link| link.strip_suffix(']'))
                .and_then(|inode| inode.parse::<u64>().ok());
            if inode.is_some_and(|inode| inodes.contains(&inode)) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::time::Duration;

    /// A `/bin/sh -c script` session leader captured in the fallback mode,
    /// whatever the preflight chose on this host.
    fn fallback_group(script: &str, stdout: Stdio) -> (Child, Group) {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(Stdio::null());
        let child = super::super::spawn(&mut command).unwrap();
        let group = Group::capture(child.id() as i32)
            .unwrap()
            .with_mode(GroupSignal::KillPgidVerified);
        (child, group)
    }

    /// Leader exits right away; its backgrounded `sleep` stays in the group.
    /// Returns the reaped leader's group and the descendant's PID.
    fn orphaned_descendant() -> (Group, i32) {
        let (mut child, group) =
            fallback_group("sleep 30 >/dev/null 2>&1 & echo $!", Stdio::piped());
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert!(child.wait().unwrap().success());
        let descendant: i32 = line.trim().parse().unwrap();
        (group, descendant)
    }

    fn live(pid: i32) -> bool {
        stat(Path::new(&format!("/proc/{pid}"))).is_ok_and(Stat::live)
    }

    #[test]
    fn fallback_stops_a_verified_group() {
        let (mut child, group) = fallback_group("exec sleep 30", Stdio::null());
        assert!(group.signal(0).unwrap());
        assert!(group.signal(libc::SIGTERM).unwrap());
        let status = child.wait().unwrap();
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&status),
            Some(libc::SIGTERM)
        );
        // Leader reaped, no members left: gone, and nothing is signalled.
        assert!(!group.signal(0).unwrap());
        assert!(!group.signal(libc::SIGKILL).unwrap());
        assert!(!group_has_members(group.pid).unwrap());
    }

    #[test]
    fn fallback_drains_a_descendant_after_the_leader_exits() {
        let (group, descendant) = orphaned_descendant();
        assert!(!group.leader_live().unwrap());
        assert!(live(descendant));
        // The reaped leader is unverifiable; the descendant verifies the group.
        assert!(group.signal(0).unwrap());
        assert!(group.signal(libc::SIGTERM).unwrap());
        assert!(super::super::wait_gone(&group, &mut None, Duration::from_secs(5)).unwrap());
        assert!(!live(descendant));
        assert!(!group.signal(0).unwrap());
    }

    /// A group that only a zombie holds after its leader was reaped (the
    /// zombie's parent moved to a new session and never reaps it; the
    /// stand-in `tests/fake_zombie_group.py` uses for a member SIGKILL
    /// cannot remove). The fallback must see it as present, as the pidfd
    /// group signal and `kill(-pgid, 0)` do, until the zombie is reaped.
    #[test]
    fn fallback_keeps_a_zombie_held_group_until_it_is_reaped() {
        let (mut child, group) = fallback_group(
            "sh -c 'true & exec setsid sleep 30' >/dev/null 2>&1 & echo $!",
            Stdio::piped(),
        );
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert!(child.wait().unwrap().success());
        let keeper: i32 = line.trim().parse().unwrap();
        // Wait until the leader is reaped and only the zombie is left in G
        // (the keeper has moved to its own session).
        let until = std::time::Instant::now() + Duration::from_secs(5);
        let zombie_only = || {
            let states: Vec<bool> = members(group.pid)
                .unwrap()
                .iter()
                .filter_map(|path| stat(path).ok().map(Stat::live))
                .collect();
            !states.is_empty() && states.iter().all(|live| !live)
        };
        while !zombie_only() {
            assert!(std::time::Instant::now() < until, "no zombie-only group");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!group.leader_live().unwrap());
        assert!(!group_has_members(group.pid).unwrap());
        assert!(group.signal(0).unwrap(), "zombie-held group reported gone");
        assert!(group.signal(libc::SIGKILL).unwrap());
        assert!(group.signal(0).unwrap(), "SIGKILL cannot remove a zombie");
        // Releasing the zombie (its parent dies, init reaps it) empties G.
        // SAFETY: `keeper` is this test's own `setsid sleep` child, still
        // alive (it never exits on its own within the test); no pointers.
        assert_eq!(unsafe { libc::kill(keeper, libc::SIGKILL) }, 0);
        assert!(super::super::wait_gone(&group, &mut None, Duration::from_secs(5)).unwrap());
        assert!(!group.signal(0).unwrap());
    }

    #[test]
    fn fallback_refuses_a_live_leader_whose_identity_no_longer_matches() {
        let (mut child, mut group) = fallback_group("exec sleep 30", Stdio::null());
        // A recorded start time that the process holding the PID does not
        // have: the identity check used for adoption and stop no longer
        // matches, so the group is treated as gone and is not signalled.
        group.ticks += 1;
        assert!(!group.signal(libc::SIGTERM).unwrap());
        assert!(!group.signal(libc::SIGKILL).unwrap());
        assert!(!group.signal(0).unwrap());
        std::thread::sleep(Duration::from_millis(150));
        assert!(
            child.try_wait().unwrap().is_none(),
            "foreign group was signalled"
        );
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn fallback_refuses_members_older_than_the_recorded_leader() {
        let (mut group, descendant) = orphaned_descendant();
        let recorded = group.ticks;
        // Every remaining member predates the recorded leader start, as a
        // group under a reused number would relative to the old record.
        group.ticks = u64::MAX;
        assert!(!group.signal(libc::SIGTERM).unwrap());
        assert!(!group.signal(0).unwrap());
        std::thread::sleep(Duration::from_millis(150));
        assert!(live(descendant), "unverified group was signalled");
        // The same group with its true identity verifies and is stopped.
        group.ticks = recorded;
        assert!(group.signal(libc::SIGKILL).unwrap());
        assert!(super::super::wait_gone(&group, &mut None, Duration::from_secs(5)).unwrap());
        assert!(!live(descendant));
    }

    /// A `#!/bin/sh` launcher that `exec`s python, as a v0.9.7 local service
    /// declaration may name in argv[0]: once python is running the PID is the
    /// launch's but cmdline and exe are python's.
    struct Wrapper {
        dir: PathBuf,
        script: PathBuf,
        argv: Vec<String>,
        port: u16,
        child: Child,
        group: Group,
        boot: Boot,
    }

    const LISTENER: &str = r#"
import os, signal, socket, sys
signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
signal.alarm(30)
if os.environ["LISTEN"] == "1":
    s = socket.socket()
    s.bind(("127.0.0.1", int(os.environ["PORT"])))
    s.listen()
print("ready", flush=True)
while True:
    signal.pause()
"#;

    static WRAPPER_DIRS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

    impl Wrapper {
        fn spawn(listen: bool) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "witchgrid-exec-wrapper-{}-{}",
                std::process::id(),
                WRAPPER_DIRS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            fs::create_dir(&dir).unwrap();
            let listener = dir.join("listener.py");
            fs::write(&listener, LISTENER).unwrap();
            let script = dir.join("wan-host");
            crate::test_exe::write_executable(
                &script,
                format!(
                    "#!/bin/sh\nexec /usr/bin/python3 -I {} \"$@\"\n",
                    listener.display()
                ),
            );
            let port = std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            let argv = vec![script.to_string_lossy().into_owned(), "--flag".into()];
            let mut command = Command::new(&script);
            command
                .arg("--flag")
                .current_dir(&dir)
                .env("PORT", port.to_string())
                .env("LISTEN", if listen { "1" } else { "0" })
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            let mut child = super::super::spawn(&mut command).unwrap();
            let mut line = String::new();
            BufReader::new(child.stdout.take().unwrap())
                .read_line(&mut line)
                .unwrap();
            assert_eq!(line, "ready\n");
            let group = Group::capture(child.id() as i32).unwrap();
            Self {
                dir,
                script,
                argv,
                port,
                child,
                group,
                boot: Boot::read().unwrap(),
            }
        }

        fn start(&self) -> i64 {
            self.boot.start_epoch(self.group.ticks).unwrap()
        }

        fn legacy(
            &self,
            started: i64,
            program: &Path,
            env: &[(&str, &str)],
            wrapper: ExecWrapper,
        ) -> io::Result<LaunchMatch> {
            self.group.validate_legacy(
                &self.boot, started, program, &self.argv, self.port, env, wrapper,
            )
        }
    }

    impl Drop for Wrapper {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn refusal(result: io::Result<LaunchMatch>, reason: &str) {
        let error = result.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
        assert!(error.to_string().contains(reason), "{error}");
    }

    #[test]
    fn handoff_adopts_an_exec_wrapper_only_when_allowed() {
        let w = Wrapper::spawn(true);
        let port = w.port.to_string();
        let env = [("PORT", port.as_str())];
        // Precondition: the plain identity check really fails for this row.
        refusal(
            w.legacy(w.start(), &w.script, &env, ExecWrapper::Refuse),
            "executable or argv",
        );
        let Ok(LaunchMatch::ExecWrapper { exe }) =
            w.legacy(w.start(), &w.script, &env, ExecWrapper::Allow)
        else {
            panic!("exec wrapper was not adopted");
        };
        assert!(same_file(&exe, Path::new("/usr/bin/python3")).unwrap());
        for started in [w.start() - 1, w.start() + 15] {
            assert!(
                w.legacy(started, &w.script, &env, ExecWrapper::Allow)
                    .is_ok()
            );
        }
    }

    #[test]
    fn exec_wrapper_outside_the_start_window_fails_closed() {
        let w = Wrapper::spawn(true);
        let port = w.port.to_string();
        let env = [("PORT", port.as_str())];
        for started in [w.start() - 2, w.start() + 16] {
            refusal(
                w.legacy(started, &w.script, &env, ExecWrapper::Allow),
                "start time",
            );
        }
    }

    #[test]
    fn exec_wrapper_with_a_different_port_env_fails_closed() {
        let w = Wrapper::spawn(true);
        let other = (w.port ^ 1).to_string();
        refusal(
            w.legacy(
                w.start(),
                &w.script,
                &[("PORT", other.as_str())],
                ExecWrapper::Allow,
            ),
            "port or pinned GPU environment",
        );
        let port = w.port.to_string();
        refusal(
            w.legacy(
                w.start(),
                &w.script,
                &[("PORT", port.as_str()), ("CUDA_VISIBLE_DEVICES", "0")],
                ExecWrapper::Allow,
            ),
            "port or pinned GPU environment",
        );
    }

    #[test]
    fn exec_wrapper_without_the_group_owning_the_listener_fails_closed() {
        let w = Wrapper::spawn(false);
        // Someone else (this test process) holds the row's port.
        let foreign = std::net::TcpListener::bind(("127.0.0.1", w.port)).unwrap();
        let port = w.port.to_string();
        refusal(
            w.legacy(
                w.start(),
                &w.script,
                &[("PORT", port.as_str())],
                ExecWrapper::Allow,
            ),
            "TCP listener",
        );
        drop(foreign);
    }

    #[test]
    fn exec_wrapper_argv0_must_be_a_shebang_file() {
        let w = Wrapper::spawn(true);
        let port = w.port.to_string();
        let env = [("PORT", port.as_str())];
        let text = w.dir.join("no-shebang");
        fs::write(&text, "exec /usr/bin/python3\n#!/bin/sh\n").unwrap();
        let short = w.dir.join("one-byte");
        fs::write(&short, "#").unwrap();
        let directory = w.dir.join("a-directory");
        fs::create_dir(&directory).unwrap();
        // An ELF, a text file without `#!`, a 1-byte file and a directory.
        for program in [Path::new("/bin/sh"), &text, &short, &directory] {
            let result = w.legacy(w.start(), program, &env, ExecWrapper::Allow);
            assert!(result.is_err(), "{program:?} adopted");
            if program != directory {
                refusal(result, "executable or argv");
            }
        }
        // A relative argv[0] naming the same script.
        let relative = Path::new("wan-host");
        refusal(
            w.legacy(w.start(), relative, &env, ExecWrapper::Allow),
            "executable or argv",
        );
    }

    #[test]
    fn boot_orphan_validation_never_accepts_an_exec_wrapper() {
        let w = Wrapper::spawn(true);
        let port = w.port.to_string();
        let error = w
            .group
            .validate_launch(&w.boot, &w.script, &w.argv, w.port, &[("PORT", &port)])
            .unwrap_err();
        assert!(error.to_string().contains("executable or argv"), "{error}");
    }

    #[test]
    fn proc_stat_with_difficult_process_name() {
        let row = b"45 ( weird \xff name() ) S 1 45 45 0 -1 0 0 0 0 0 0 0 0 0 0 0 0 0 9981 0";
        assert_eq!(
            parse_stat(row),
            Some(Stat {
                state: b'S',
                pgid: 45,
                session: 45,
                ticks: 9981
            })
        );
        assert_eq!(parse_stat(b"45 (missing fields) S 1"), None);
    }
}
