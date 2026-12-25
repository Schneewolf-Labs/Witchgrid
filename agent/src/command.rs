//! Bounded capture of a probe command's stdout and stderr.
//!
//! v0.9.7's `exec_argv` resolves the program through PATH, inherits the
//! agent environment, captures both streams without a size limit and waits
//! without a deadline. This keeps the same resolution and environment but
//! bounds each stream and the total runtime, then kills the probe's process
//! group so a stuck or chatty binary cannot pin the agent.

use std::{
    ffi::OsStr,
    io::{self, Read},
    mem::MaybeUninit,
    os::{fd::AsRawFd, unix::process::CommandExt},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Maximum bytes accepted on each of stdout and stderr.
    pub bytes: usize,
    pub timeout: Duration,
}

#[derive(Debug, Default)]
pub struct Captured {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// v0.9.7 `exit_code`: the exit status, or -1 when a signal ended it.
    pub exit_code: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureError {
    /// The program could not be started. v0.9.7's child exits 127 with only
    /// a diagnostic on stderr, which no caller here can parse, so callers
    /// treat this exactly like empty output.
    Spawn,
    Io,
    Deadline,
    OutputLimit,
}

/// Run `program args...` with stdin on /dev/null in its own process group.
pub fn capture(program: &OsStr, args: &[&OsStr], limits: Limits) -> Result<Captured, CaptureError> {
    capture_spawn(program, args, limits).map_err(|(error, _)| error)
}

/// As [`capture`], but a spawn failure also carries its OS error.
pub fn capture_spawn(
    program: &OsStr,
    args: &[&OsStr],
    limits: Limits,
) -> Result<Captured, (CaptureError, Option<io::Error>)> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|error| (CaptureError::Spawn, Some(error)))?;
    let pid = child.id() as libc::pid_t;
    let result = drain(&mut child, pid, limits);
    // The leader is still unreaped (waitid WNOWAIT), so its PID is also the
    // live group ID. Remove any descendants before reaping it.
    // SAFETY: plain syscall on the group this function created.
    if unsafe { libc::kill(-pid, libc::SIGKILL) } == -1 {
        let _ = child.kill();
    }
    let status = child.wait();
    let mut captured = result.map_err(|error| (error, None))?;
    captured.exit_code = status.ok().and_then(|s| s.code()).unwrap_or(-1);
    Ok(captured)
}

fn set_nonblocking(fd: libc::c_int) -> io::Result<()> {
    // SAFETY: fcntl on a descriptor owned by the caller.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn drain(child: &mut Child, pid: libc::pid_t, limits: Limits) -> Result<Captured, CaptureError> {
    use CaptureError::*;
    let start = Instant::now();
    let mut streams: [Option<Box<dyn ReadFd>>; 2] = [
        child.stdout.take().map(|s| Box::new(s) as Box<dyn ReadFd>),
        child.stderr.take().map(|s| Box::new(s) as Box<dyn ReadFd>),
    ];
    for stream in streams.iter().flatten() {
        set_nonblocking(stream.fd()).map_err(|_| Io)?;
    }
    let mut output = [Vec::new(), Vec::new()];
    let mut chunk = [0u8; 8192];
    while streams.iter().any(Option::is_some) {
        let remaining = limits
            .timeout
            .checked_sub(start.elapsed())
            .ok_or(Deadline)?;
        let mut fds: Vec<libc::pollfd> = streams
            .iter()
            .map(|stream| libc::pollfd {
                fd: stream.as_ref().map_or(-1, |s| s.fd()),
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        let wait_ms = remaining.as_millis().clamp(1, i32::MAX as u128) as libc::c_int;
        // SAFETY: fds is a live, correctly sized pollfd array. Negative fds are ignored.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, wait_ms) };
        if ready == -1 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(Io);
        }
        for (index, pollfd) in fds.iter_mut().enumerate() {
            if pollfd.revents == 0 {
                continue;
            }
            let Some(stream) = streams[index].as_mut() else {
                continue;
            };
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) => {
                        streams[index] = None;
                        break;
                    }
                    Ok(count) => {
                        if output[index].len() + count > limits.bytes {
                            return Err(OutputLimit);
                        }
                        output[index].extend_from_slice(&chunk[..count]);
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => return Err(Io),
                }
            }
        }
    }
    // Both streams closed. The leader may still be running.
    while !has_exited(pid).map_err(|_| Io)? {
        if start.elapsed() >= limits.timeout {
            return Err(Deadline);
        }
        thread::sleep(Duration::from_millis(5));
    }
    let [stdout, stderr] = output;
    Ok(Captured {
        stdout,
        stderr,
        exit_code: -1,
    })
}

trait ReadFd: Read {
    fn fd(&self) -> libc::c_int;
}

impl<T: Read + AsRawFd> ReadFd for T {
    fn fd(&self) -> libc::c_int {
        self.as_raw_fd()
    }
}

fn has_exited(pid: libc::pid_t) -> io::Result<bool> {
    let mut info = MaybeUninit::<libc::siginfo_t>::zeroed();
    loop {
        // SAFETY: info points to writable siginfo_t storage. WNOHANG leaves
        // si_pid zero when there is no exit to report; WNOWAIT keeps the PID.
        if unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        } == 0
        {
            // SAFETY: waitid initialized info.
            return Ok(unsafe { info.assume_init().si_pid() } != 0);
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

/// The release builds a C string from each captured stream.
pub fn c_text(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: Limits = Limits {
        bytes: 1024,
        timeout: Duration::from_secs(5),
    };

    fn sh(script: &str, limits: Limits) -> Result<Captured, CaptureError> {
        capture(
            OsStr::new("/bin/sh"),
            &[OsStr::new("-c"), OsStr::new(script)],
            limits,
        )
    }

    #[test]
    fn captures_both_streams_regardless_of_exit_status() {
        let out = sh("printf out; printf err >&2; exit 3", LIMITS).unwrap();
        assert_eq!(
            (&out.stdout[..], &out.stderr[..]),
            (&b"out"[..], &b"err"[..])
        );
        assert_eq!(out.exit_code, 3);
        assert_eq!(sh("kill -9 $$", LIMITS).unwrap().exit_code, -1);
    }

    #[test]
    fn missing_program_is_a_spawn_error() {
        let missing = capture(OsStr::new("/nonexistent/witchgrid-probe"), &[], LIMITS);
        assert_eq!(missing.unwrap_err(), CaptureError::Spawn);
    }

    #[test]
    fn output_and_time_are_bounded_and_descendants_are_killed() {
        assert_eq!(
            sh("head -c 4096 /dev/zero", LIMITS).unwrap_err(),
            CaptureError::OutputLimit
        );
        assert_eq!(
            sh("head -c 4096 /dev/zero >&2", LIMITS).unwrap_err(),
            CaptureError::OutputLimit
        );
        let started = Instant::now();
        let quick = Limits {
            bytes: 1024,
            timeout: Duration::from_millis(300),
        };
        // A grandchild holding the pipe open must not extend the deadline.
        assert_eq!(
            sh("sleep 30 & echo started; wait", quick).unwrap_err(),
            CaptureError::Deadline
        );
        // The leader closing its streams but running on is also bounded.
        assert_eq!(
            sh("exec >&- 2>&-; sleep 30", quick).unwrap_err(),
            CaptureError::Deadline
        );
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn c_text_stops_at_nul_and_replaces_invalid_utf8() {
        assert_eq!(c_text(b"a\xffb\0hidden"), "a\u{fffd}b");
    }
}
