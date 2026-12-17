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
use crate::inventory::nvidia::{NvidiaGpu, NvidiaOutput, NvidiaParseError, parse_nvidia_csv};

const ARGS: [&str; 2] = [
    "--query-gpu=index,name,memory.total,memory.free,uuid,power.draw,power.limit,temperature.gpu",
    "--format=csv,noheader,nounits",
];
const STDOUT_LIMIT: usize = 64 * 1024;
const TIMEOUT: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(5);

/// Owns the capture so parsed names and UUIDs can borrow directly from stdout.
pub struct NvidiaCommandOutput(Option<(i32, String)>);

impl NvidiaCommandOutput {
    /// Unavailable captures and nonzero exits yield an empty GPU list.
    pub fn parse(&self) -> Result<Vec<NvidiaGpu<'_>>, NvidiaParseError> {
        parse_nvidia_csv(self.0.as_ref().map(|(exit_code, stdout)| NvidiaOutput {
            exit_code: *exit_code,
            stdout,
        }))
    }
}

/// Run the fixed NVIDIA inventory query with a trusted absolute executable path.
/// Capture up to 64 KiB of UTF-8 stdout within two seconds and reap the direct
/// child. Stdin and stderr go to /dev/null. Capture failures are unavailable.
pub fn run_nvidia_smi(executable: &Path) -> NvidiaCommandOutput {
    NvidiaCommandOutput(capture_command(executable))
}

fn capture_command(executable: &Path) -> Option<(i32, String)> {
    if !executable.is_absolute() {
        return None;
    }
    let (stdout, writer) = nonblocking_stdout_pipe().ok()?;
    let start = Instant::now();
    let mut child = Command::new(executable)
        .args(ARGS)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .ok()?;

    let pid = child.id() as libc::pid_t;
    let output = capture(stdout, pid, start);
    // Check ownership before signaling even when capture ended before observing exit.
    // WNOWAIT keeps the leader's PID reserved until the group has been signaled.
    if matches!(has_exited(pid), Err(err) if err.raw_os_error() == Some(libc::ECHILD)) {
        return None;
    }
    // SAFETY: the unreaped leader's PID identifies the process group created above.
    if unsafe { libc::kill(-pid, libc::SIGKILL) } == -1 {
        let _ = child.kill();
    }
    let status = child.wait().ok()?;
    Some((status.code()?, String::from_utf8(output?).ok()?))
}

fn capture(mut stdout: impl Read, pid: libc::pid_t, start: Instant) -> Option<Vec<u8>> {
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
                _ => return None,
            }
        }
        if eof && has_exited(pid).ok()? && start.elapsed() < TIMEOUT {
            return Some(output);
        }
        thread::sleep(POLL_INTERVAL.min(TIMEOUT.saturating_sub(start.elapsed())));
    }
    None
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
