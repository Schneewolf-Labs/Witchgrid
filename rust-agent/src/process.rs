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

pub fn abort_owned_launch(child: &mut Child) {
    let group = child.id() as i32;
    if group > 1 {
        // SAFETY: spawn successfully ran setsid before exec, and the caller
        // still owns this unreaped child. The kernel cannot recycle its PID
        // before we wait below. This fallback is only for unpublished launches.
        unsafe { libc::kill(-group, libc::SIGKILL) };
    }
    let until = Instant::now() + Duration::from_secs(2);
    while matches!(child.try_wait(), Ok(None)) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
}
