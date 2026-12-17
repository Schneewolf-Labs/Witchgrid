use std::{
    io::{self, Read},
    os::fd::AsRawFd,
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const STDOUT_LIMIT: usize = 64 * 1024;
const TIMEOUT: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(5);

/// Run the inventory seam's `df -B1 -- path` using a trusted absolute executable.
/// Return complete UTF-8 stdout (at most 64 KiB) from a successful exit within
/// two seconds. Command and capture failures are unavailable samples (`None`).
pub fn run_df(executable: &Path, argv: [&str; 4]) -> Option<String> {
    if !matches!(argv, ["df", "-B1", "--", _]) || !executable.is_absolute() {
        return None;
    }

    let (stdout, writer) = io::pipe().ok()?;
    // SAFETY: stdout owns this fresh pipe read descriptor. F_SETFL takes an
    // integer flag and changes only the read end, leaving child writes blocking.
    if unsafe { libc::fcntl(stdout.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
        return None;
    }

    let start = Instant::now();
    let child = Command::new(executable)
        .args(&argv[1..])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    capture_and_reap(child, stdout, start)
}

fn capture_and_reap(mut child: Child, stdout: impl Read, start: Instant) -> Option<String> {
    let output = capture(&mut child, stdout, start);
    if output.is_none() {
        // wait is required even if kill races with exit. Capture has already
        // closed the read end, so inherited writers cannot hold up this wait.
        let _ = child.kill();
        let _ = child.wait();
    }
    output
}

fn capture(child: &mut Child, mut stdout: impl Read, start: Instant) -> Option<String> {
    let mut output = Vec::with_capacity(STDOUT_LIMIT);
    let mut buffer = [0; 4096];
    let mut eof = false;
    while start.elapsed() < TIMEOUT {
        let status = child.try_wait().ok()?;
        if status.is_some_and(|status| !status.success()) {
            return None;
        }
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
        if eof && status.is_some() && start.elapsed() < TIMEOUT {
            return String::from_utf8(output).ok();
        }
        thread::sleep(POLL_INTERVAL.min(TIMEOUT.saturating_sub(start.elapsed())));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_failure_kills_and_reaps_child() {
        let child = Command::new("/bin/sleep").arg("10").spawn().unwrap();
        let pid = child.id();
        let start = Instant::now();
        assert!(capture_and_reap(child, BrokenReader, start).is_none());
        assert!(start.elapsed() < TIMEOUT);
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
    }

    struct BrokenReader;

    impl Read for BrokenReader {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("fixture reader failure"))
        }
    }
}
