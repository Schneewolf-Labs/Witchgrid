use std::{
    io::{self, Read},
    mem::MaybeUninit,
    os::unix::process::CommandExt,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use super::nonblocking_stdout_pipe;

const STDOUT_LIMIT: usize = 64 * 1024;
const TIMEOUT: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuCaptureError {
    RelativeExecutable,
    Io,
    Deadline,
    StdoutLimit,
    InvalidUtf8,
}

pub(super) type CommandCapture = Result<Option<(i32, String)>, GpuCaptureError>;

pub(super) fn capture_command(executable: &Path, args: &[&str]) -> CommandCapture {
    use GpuCaptureError::*;
    if !executable.is_absolute() {
        return Err(RelativeExecutable);
    }
    let (stdout, writer) = nonblocking_stdout_pipe().map_err(|_| Io)?;
    let start = Instant::now();
    let Ok(mut child) = Command::new(executable)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
    else {
        // Hemlock treats an exec exception as an unavailable vendor.
        return Ok(None);
    };

    let pid = child.id() as libc::pid_t;
    let output = capture(stdout, pid, start);
    // Check ownership before signaling even when capture ended before observing exit.
    // WNOWAIT keeps the leader's PID reserved until the group has been signaled.
    if matches!(has_exited(pid), Err(err) if err.raw_os_error() == Some(libc::ECHILD)) {
        return Err(Io);
    }
    // SAFETY: the unreaped leader's PID identifies the process group created above.
    if unsafe { libc::kill(-pid, libc::SIGKILL) } == -1 {
        let _ = child.kill();
    }
    let status = child.wait().map_err(|_| Io)?;
    let output = output?;
    if !status.success() {
        return Ok(None);
    }
    Ok(Some((
        0,
        String::from_utf8(output).map_err(|_| InvalidUtf8)?,
    )))
}

fn capture(
    mut stdout: impl Read,
    pid: libc::pid_t,
    start: Instant,
) -> Result<Vec<u8>, GpuCaptureError> {
    use GpuCaptureError::*;
    let mut output = Vec::with_capacity(STDOUT_LIMIT);
    let mut buffer = [0; 4096];
    let mut eof = false;
    while start.elapsed() < TIMEOUT {
        if !eof {
            let remaining = STDOUT_LIMIT - output.len();
            let read_size = buffer.len().min(remaining + 1);
            match stdout.read(&mut buffer[..read_size]) {
                Ok(0) => eof = true,
                Ok(count) if count <= remaining => {
                    output.extend_from_slice(&buffer[..count]);
                    continue;
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => (),
                Ok(_) => return Err(StdoutLimit),
                Err(_) => return Err(Io),
            }
        }
        if eof && has_exited(pid).map_err(|_| Io)? && start.elapsed() < TIMEOUT {
            return Ok(output);
        }
        thread::sleep(POLL_INTERVAL.min(TIMEOUT.saturating_sub(start.elapsed())));
    }
    Err(Deadline)
}

fn has_exited(pid: libc::pid_t) -> io::Result<bool> {
    let mut info = MaybeUninit::<libc::siginfo_t>::zeroed();
    loop {
        // SAFETY: info points to writable siginfo_t storage. On Linux, WNOHANG
        // sets si_pid to zero when there is no exit to report.
        if unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        } == 0
        {
            // SAFETY: waitid initialized info with the exit event or a zero si_pid.
            return Ok(unsafe { info.assume_init().si_pid() } != 0);
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}
