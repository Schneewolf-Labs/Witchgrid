//! Service process groups: spawn, identity and signalling.
//!
//! The platform backends expose the same API: `Boot`, `ProcessCapabilities`
//! (startup preflight), `Group` (a captured session/process-group leader),
//! `terminate_unmanaged`, `open_file_holders`, `group_has_members`,
//! `number_available` and `port_has_listener`.
//! - Linux (`linux.rs`): procfs identity and pidfd process-group signals
//!   (Linux >= 6.9), or a verified `kill(-pgid)` fallback on older kernels.
//! - macOS (`macos.rs`): `proc_pidinfo` identity re-verified immediately
//!   before every `kill(-pgid, sig)`; see its module docs for the residual
//!   race that pidfds close on Linux.

use std::io;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;

/// What `terminate_unmanaged` did.
#[derive(Debug, PartialEq, Eq)]
pub enum UnmanagedTerm {
    Signaled,
    /// No such process (or it exited while being pinned): nothing signaled.
    Gone,
    /// The process does not run entirely as the agent's effective UID.
    OtherUser,
}

/// Launch a long-lived workload as its own session leader with an empty
/// signal mask and no inherited agent descriptor >= 3 (#73, C96).
///
/// Descriptors 0-2 are whatever `command` configured. Every other descriptor
/// the fork duplicated is marked close-on-exec in the child (not closed:
/// std's exec-error pipe must survive until `exec`), so a descriptor another
/// agent thread had open without `O_CLOEXEC` at fork time (macOS's
/// `pipe()` + `fcntl` window, a raw `libc::pipe`/`dup`, a dependency) never
/// reaches the workload. A leaked probe-pipe write end would otherwise keep
/// the heartbeat's read from seeing EOF for the workload's whole lifetime.
/// The agent passes no descriptor >= 3 to workloads on purpose (no
/// LISTEN_FDS or socket handoff); one that ever needs to must be exempted
/// here explicitly.
pub fn spawn(command: &mut Command) -> io::Result<Child> {
    spawn_marking(command, false)
}

/// `spawn`, optionally forcing the portable `fcntl` sweep instead of Linux's
/// `close_range` (tests exercise the pre-5.11 fallback through this).
fn spawn_marking(command: &mut Command, force_sweep: bool) -> io::Result<Child> {
    // Computed in the parent: getrlimit is not on the async-signal-safe list.
    let bound = fd_sweep_bound();
    // SAFETY: the child hook runs between fork and exec and uses only
    // async-signal-safe calls (setsid, sigemptyset, sigprocmask, fcntl and
    // the raw close_range syscall) on the stack and on the captured `bound`
    // integer. It does not allocate, lock or read Rust globals, and it only
    // sets FD_CLOEXEC, so std's own exec-error pipe stays open until exec.
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut empty = std::mem::MaybeUninit::uninit();
            if libc::sigemptyset(empty.as_mut_ptr()) != 0
                || libc::sigprocmask(libc::SIG_SETMASK, empty.as_ptr(), std::ptr::null_mut()) != 0
            {
                return Err(io::Error::last_os_error());
            }
            mark_inherited_cloexec(bound, force_sweep)
        });
    }
    command.spawn()
}

/// Ceiling for the `fcntl` sweep: an rlimit of millions would otherwise cost
/// that many syscalls per launch. The agent never holds anywhere near this
/// many descriptors.
const FD_SWEEP_CAP: libc::rlim_t = 1 << 16;

/// Exclusive upper bound for the `fcntl` sweep: the RLIMIT_NOFILE soft limit
/// (new descriptors are numbered below it), capped at `FD_SWEEP_CAP`; the
/// cap itself when the limit is unknown or unlimited. Residual: a descriptor
/// opened before the limit was lowered, or numbered above the cap, is not
/// swept (Linux's `close_range` has no such gap).
fn fd_sweep_bound() -> libc::c_int {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid, writable rlimit for the duration of the call.
    let known = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } == 0
        && limit.rlim_cur != libc::RLIM_INFINITY;
    let bound = if known {
        limit.rlim_cur.min(FD_SWEEP_CAP)
    } else {
        FD_SWEEP_CAP
    };
    // Both arms are <= 1 << 16, so the conversion cannot fail.
    libc::c_int::try_from(bound).unwrap_or(1 << 16)
}

/// Child side: mark every descriptor >= 3 close-on-exec. Linux uses one
/// `close_range(3, ~0, CLOSE_RANGE_CLOEXEC)`; a kernel without it (< 5.11:
/// ENOSYS, or EINVAL for the flag) or a seccomp filter refusing it (EPERM)
/// falls back to the `fcntl` sweep. Async-signal-safe, allocation-free.
#[cfg(target_os = "linux")]
fn mark_inherited_cloexec(bound: libc::c_int, force_sweep: bool) -> io::Result<()> {
    if !force_sweep {
        // SAFETY: close_range only changes descriptor flags of this (child)
        // process; the arguments are plain integers and it touches no memory.
        let result = unsafe {
            libc::syscall(
                libc::SYS_close_range,
                3 as libc::c_uint,
                libc::c_uint::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            )
        };
        if result == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if !matches!(
            error.raw_os_error(),
            Some(libc::ENOSYS | libc::EINVAL | libc::EPERM)
        ) {
            return Err(error);
        }
    }
    cloexec_sweep(bound)
}

/// Child side (macOS has no close_range): the `fcntl` sweep up to the bound
/// the parent computed. Async-signal-safe, allocation-free.
#[cfg(not(target_os = "linux"))]
fn mark_inherited_cloexec(bound: libc::c_int, _force_sweep: bool) -> io::Result<()> {
    cloexec_sweep(bound)
}

/// Set FD_CLOEXEC on every open descriptor in `3..bound`; EBADF (not open)
/// is skipped. Only fcntl, so async-signal-safe and allocation-free
/// (`io::Error::last_os_error` stores the errno inline).
fn cloexec_sweep(bound: libc::c_int) -> io::Result<()> {
    for fd in 3..bound {
        // SAFETY: F_GETFD only reads the flags of descriptor `fd`, which may
        // or may not be open; an unopened number fails with EBADF.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EBADF) {
                continue;
            }
            return Err(error);
        }
        if flags & libc::FD_CLOEXEC != 0 {
            continue;
        }
        // SAFETY: `fd` is open (F_GETFD just succeeded and the child is
        // single-threaded); F_SETFD only adds close-on-exec to its flags.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// A forked child parked in a new process group of its own (same session),
/// for signal-0 group probes when the agent's own group has no live leader.
/// SIGKILLed and reaped on drop, so it never outlives the probe.
pub(crate) struct ProbeChild(libc::pid_t);

impl ProbeChild {
    pub(crate) fn spawn() -> io::Result<Self> {
        // SAFETY: after fork the child calls only async-signal-safe functions
        // (setpgid, pause) and never returns into Rust code, so it touches no
        // allocator, lock or Rust state even when the parent is multithreaded.
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            return Err(io::Error::last_os_error());
        }
        if pid == 0 {
            // SAFETY: see above; the parent SIGKILLs this child, pause() only
            // sleeps until a signal arrives and signal 0 delivers none.
            unsafe {
                libc::setpgid(0, 0);
                loop {
                    libc::pause();
                }
            }
        }
        let child = Self(pid);
        // Also set from the parent so the new group exists before any probe,
        // whichever of the two calls runs first.
        // SAFETY: pid is the agent's own unreaped, not yet exec'd child.
        if unsafe { libc::setpgid(pid, pid) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(child)
    }

    pub(crate) fn pid(&self) -> i32 {
        self.0
    }
}

impl Drop for ProbeChild {
    fn drop(&mut self) {
        // SAFETY: self.0 is the agent's own child and is reaped only below,
        // so its PID cannot have been recycled; signalling it is exact.
        unsafe { libc::kill(self.0, libc::SIGKILL) };
        loop {
            // SAFETY: waits for that specific child; a null status pointer
            // is allowed.
            if unsafe { libc::waitpid(self.0, std::ptr::null_mut(), 0) } >= 0
                || io::Error::last_os_error().raw_os_error() != Some(libc::EINTR)
            {
                break;
            }
        }
    }
}

pub fn wait_gone(group: &Group, child: &mut Option<Child>, duration: Duration) -> io::Result<bool> {
    // A representable Duration can still overflow an absolute Instant deadline.
    let start = Instant::now();
    loop {
        reap(child)?;
        if !group.signal(0)? {
            return Ok(true);
        }
        if start.elapsed() >= duration {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub fn reap(child: &mut Option<Child>) -> io::Result<()> {
    if let Some(process) = child
        && process.try_wait()?.is_some()
    {
        *child = None;
    }
    Ok(())
}

/// SIGKILL the whole group of a launch that `spawn` returned but that was
/// never published, then reap its leader. Only for a `Child` nobody has
/// waited on: taking it by value keeps the caller from reaping it first.
///
/// The group is signalled by number (`kill(-pid)`) only while `pid` is
/// still this process's unreaped child: a live or zombie leader keeps the
/// PID, and with it PGID `pid`, out of allocation, so the number cannot name
/// a foreign group. A leader that is already reaped (a contract violation)
/// is never signalled by number. A leader that has not exited within 2 s
/// (uninterruptible sleep) is handed to a reaper thread instead of being
/// dropped as a zombie.
pub fn abort_owned_launch(mut child: Child) {
    let group = child.id() as i32;
    if group > 1 && unreaped_child(group) {
        // SAFETY: spawn ran setsid before exec, so the leader's PGID is its
        // PID, and a session leader can change neither. `unreaped_child` just
        // confirmed `group` is still our own child, and the only waiter is
        // this function (it owns the `Child`; the agent has no other reaper),
        // so the number cannot be recycled before this call.
        unsafe { libc::kill(-group, libc::SIGKILL) };
    }
    let until = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                // Never leave a zombie behind: wait for it off-thread. If the
                // thread cannot start, the child is dropped unreaped (the PID
                // stays held, so nothing can be mis-signalled).
                let _ = std::thread::Builder::new()
                    .name("launch-reaper".into())
                    .spawn(move || child.wait());
                return;
            }
            // Reaped, or no longer waitable: nothing left to do.
            Ok(Some(_)) | Err(_) => return,
        }
    }
}

/// Whether `pid` is a child of this process that has not been reaped yet
/// (running, stopped or a zombie). Peeks with `WNOWAIT`, so it reaps nothing.
fn unreaped_child(pid: i32) -> bool {
    let Ok(id) = libc::id_t::try_from(pid) else {
        return false;
    };
    loop {
        // SAFETY: siginfo_t is plain data; all-zero is a valid value.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a valid, writable siginfo_t for the duration of
        // the call; WNOHANG keeps it from blocking and WNOWAIT leaves any
        // exit status in place for the real wait.
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                id,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if result == 0 {
            return true;
        }
        if io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            // ECHILD: reaped already, or never ours.
            return false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::process::Stdio;

    /// Env var that lets an `#[ignore]`d leak scenario run (only inside the
    /// isolated re-exec of this test binary, see `isolated`).
    const ISOLATED: &str = "WITCHGRID_C96_ISOLATED";

    /// Re-run one ignored scenario alone in a fresh copy of this test
    /// binary. The scenario deliberately creates a non-CLOEXEC pipe; in the
    /// shared multithreaded harness any other test's unrelated spawn could
    /// inherit its write end too and keep it open, so the EOF it asserts
    /// would be flaky for reasons that have nothing to do with `spawn`.
    fn isolated(name: &str) {
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                name,
                "--exact",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(ISOLATED, "1")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "{name} failed in isolation ({}):\n{stdout}\n{stderr}",
            out.status
        );
    }

    /// A raw `pipe()` with neither end close-on-exec: the state a probe pipe
    /// is in during macOS's `pipe()` + `fcntl(FD_CLOEXEC)` window, or forever
    /// for a raw `libc::pipe` (#73).
    fn leaky_pipe() -> (OwnedFd, OwnedFd) {
        let mut fds = [0; 2];
        // SAFETY: `fds` is a valid, writable array of two c_ints.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: pipe() just returned these two descriptors, owned by nobody
        // else.
        let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        // SAFETY: F_GETFD on a descriptor we own.
        let flags = unsafe { libc::fcntl(write.as_raw_fd(), libc::F_GETFD) };
        assert_eq!(flags & libc::FD_CLOEXEC, 0, "pipe() must not set CLOEXEC");
        (read, write)
    }

    /// A non-CLOEXEC duplicate of `fd` numbered at least `min` (F_DUPFD
    /// picks the lowest free number, so it never clobbers another fd).
    fn dup_at_least(fd: &OwnedFd, min: libc::c_int) -> OwnedFd {
        // SAFETY: F_DUPFD on a descriptor we own returns a new descriptor.
        let dup = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD, min) };
        assert!(dup >= min, "F_DUPFD: {}", io::Error::last_os_error());
        // SAFETY: F_DUPFD just returned this descriptor, owned by nobody else.
        unsafe { OwnedFd::from_raw_fd(dup) }
    }

    /// Whether a read on `read` reaches EOF within `timeout` (no writer left).
    fn eof_within(read: &OwnedFd, timeout: Duration) -> bool {
        let mut pfd = libc::pollfd {
            fd: read.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let millis = libc::c_int::try_from(timeout.as_millis()).unwrap();
        // SAFETY: `pfd` is one valid, writable pollfd.
        if unsafe { libc::poll(&mut pfd, 1, millis) } != 1 {
            return false;
        }
        let mut byte = 0u8;
        // SAFETY: reads at most one byte into a valid one-byte buffer; poll
        // reported the descriptor readable, so this does not block.
        unsafe { libc::read(read.as_raw_fd(), (&raw mut byte).cast(), 1) == 0 }
    }

    /// Descriptors of `pid` that refer to the same pipe as `fd`.
    #[cfg(target_os = "linux")]
    fn pipe_holders(pid: u32, fd: &OwnedFd) -> Vec<String> {
        let target = std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd())).unwrap();
        std::fs::read_dir(format!("/proc/{pid}/fd"))
            .unwrap()
            .filter_map(|entry| {
                let entry = entry.ok()?;
                (std::fs::read_link(entry.path()).ok()? == target)
                    .then(|| entry.file_name().to_string_lossy().into_owned())
            })
            .collect()
    }

    /// The #73 scenario: an agent descriptor that is not CLOEXEC at fork
    /// time (here a whole raw pipe, plus a high-numbered duplicate of its
    /// write end near the sweep bound) must not survive into a long-lived
    /// workload, so the read end hits EOF as soon as the agent drops its
    /// write end, while the workload is still running.
    fn workload_does_not_inherit(force_sweep: bool) {
        let (read, write) = leaky_pipe();
        let high = dup_at_least(&write, fd_sweep_bound() - 16);
        let mut command = Command::new("/bin/sleep");
        command
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = spawn_marking(&mut command, force_sweep).unwrap();
        // spawn returned, so the child has exec'd /bin/sleep.
        // No procfs on macOS: there the EOF check alone decides.
        #[cfg(target_os = "linux")]
        let held = pipe_holders(child.id(), &read);
        #[cfg(not(target_os = "linux"))]
        let held: Vec<String> = Vec::new();
        drop((write, high));
        let eof = eof_within(&read, Duration::from_secs(1));
        let alive = child.try_wait().unwrap().is_none();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(
            alive,
            "the workload exited early; the EOF check proves nothing"
        );
        assert!(
            held.is_empty() && eof,
            "workload inherited the pipe: holds it as fds {held:?}; \
             read end saw EOF within 1 s while the workload lived: {eof}"
        );
    }

    #[test]
    #[ignore = "run in isolation by workload_never_inherits_agent_descriptors"]
    fn isolated_leak_default() {
        if std::env::var_os(ISOLATED).is_some() {
            workload_does_not_inherit(false);
        }
    }

    #[test]
    #[ignore = "run in isolation by sweep_fallback_never_inherits_agent_descriptors"]
    fn isolated_leak_sweep() {
        if std::env::var_os(ISOLATED).is_some() {
            workload_does_not_inherit(true);
        }
    }

    /// The default path: `close_range` on Linux >= 5.11, the sweep on macOS.
    #[test]
    fn workload_never_inherits_agent_descriptors() {
        isolated("process::tests::isolated_leak_default");
    }

    /// The `fcntl` sweep itself (Linux < 5.11 / seccomp fallback; macOS's
    /// only path), including a descriptor just below its bound.
    #[test]
    fn sweep_fallback_never_inherits_agent_descriptors() {
        isolated("process::tests::isolated_leak_sweep");
    }

    #[test]
    fn sweep_bound_is_the_soft_nofile_limit_capped() {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `limit` is a valid, writable rlimit.
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
            0
        );
        let expected = if limit.rlim_cur == libc::RLIM_INFINITY {
            FD_SWEEP_CAP
        } else {
            limit.rlim_cur.min(FD_SWEEP_CAP)
        };
        let bound = fd_sweep_bound();
        assert_eq!(libc::rlim_t::try_from(bound).unwrap(), expected);
        assert!(bound > 3 && bound <= 1 << 16, "{bound}");
    }

    /// The hook keeps setsid: the workload leads its own session and group.
    #[test]
    fn workload_still_leads_its_own_session() {
        let mut command = Command::new("/bin/sleep");
        command.arg("30");
        let mut child = spawn_marking(&mut command, true).unwrap();
        let pid = child.id() as libc::pid_t;
        // SAFETY: getsid/getpgid only query the given (our, unreaped) child.
        let (sid, pgid) = unsafe { (libc::getsid(pid), libc::getpgid(pid)) };
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!((sid, pgid), (pid, pid));
    }
}
