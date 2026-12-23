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

/// Whether `Group::validate_legacy` may accept an exec wrapper: a row whose
/// argv[0] is a `#!` launcher script that has since `exec`ed into another
/// program, so the PID is the launch's but its cmdline and executable are
/// the new program's. v0.9.7 refuses such rows; Rust adopts them on a
/// handoff of a declared local service when every other identity check
/// (start time, UIDs, environment, listener, working directory) passes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecWrapper {
    Refuse,
    Allow,
}

/// Which launch evidence a legacy leader matched.
#[derive(Debug, PartialEq, Eq)]
pub enum LaunchMatch {
    /// argv and executable as launched (directly or via the `#!` interpreter).
    Exact,
    /// An exec wrapper ([`ExecWrapper::Allow`]); `exe` is what it exec'd into.
    ExecWrapper { exe: std::path::PathBuf },
}

/// An exec wrapper's argv[0]: an absolute path to a regular file whose
/// first two bytes are `#!`. Opened non-blocking and re-checked on the open
/// descriptor so a FIFO swapped in cannot stall the caller; reads 2 bytes.
fn shebang_file(program: &std::path::Path) -> io::Result<bool> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    if !program.is_absolute() || !std::fs::metadata(program)?.is_file() {
        return Ok(false);
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(program)?;
    if !file.metadata()?.is_file() {
        return Ok(false);
    }
    let mut head = Vec::with_capacity(2);
    file.take(2).read_to_end(&mut head)?;
    Ok(head == b"#!")
}

/// What `terminate_unmanaged` did.
#[derive(Debug, PartialEq, Eq)]
pub enum UnmanagedTerm {
    Signaled,
    /// No such process (or it exited while being pinned): nothing signaled.
    Gone,
    /// The process does not run entirely as the agent's effective UID.
    OtherUser,
}

pub fn spawn(command: &mut Command) -> io::Result<Child> {
    // SAFETY: the child hook uses async-signal-safe POSIX calls on local
    // storage before exec. It does not allocate, lock or read Rust globals.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut empty = std::mem::MaybeUninit::uninit();
            if libc::sigemptyset(empty.as_mut_ptr()) != 0
                || libc::sigprocmask(libc::SIG_SETMASK, empty.as_ptr(), std::ptr::null_mut()) != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn()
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
