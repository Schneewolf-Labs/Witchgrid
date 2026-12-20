use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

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

pub struct ProcessCapabilities(Boot);

impl ProcessCapabilities {
    pub fn preflight() -> io::Result<Self> {
        let (boot, pgid, leader) = probe_proc_identity()
            .map_err(|error| preflight_error("procfs identity access", error))?;
        let pidfd = open_pidfd(pgid).map_err(|error| preflight_error("pidfd_open", error))?;
        // The proc directory pins the inspected identity across pidfd_open.
        // A vanished leader must not let a recycled PID pass the probe.
        let current = stat(&proc_path(&leader))
            .map_err(|error| preflight_error("procfs group leader recheck", error))?;
        if current.pgid != pgid || !current.live() {
            return Err(preflight_error("procfs group leader recheck", bad_proc()));
        }
        send_group_signal(&pidfd, 0)
            .map_err(|error| preflight_error("pidfd_send_signal process-group signal 0", error))?;
        Ok(Self(boot))
    }

    pub fn into_boot(self) -> Boot {
        self.0
    }
}

fn preflight_error(check: &str, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("runtime process capability preflight ({check}): {error}"),
    )
}

fn probe_proc_identity() -> io::Result<(Boot, i32, File)> {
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
    let leader = File::open(format!("/proc/{pgid}"))?;
    let leader_stat = stat(&proc_path(&leader))?;
    if leader_stat.pgid != pgid || leader_stat.session != own_stat.session || !leader_stat.live() {
        return Err(refused(
            "cannot verify a live leader of the agent's process group",
        ));
    }
    Ok((Boot::read()?, pgid, leader))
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

/// What `terminate_unmanaged` did.
#[derive(Debug, PartialEq, Eq)]
pub enum UnmanagedTerm {
    Signaled,
    /// No such process (or it exited while being pinned): nothing signaled.
    Gone,
    /// The process does not run entirely as the agent's effective UID.
    OtherUser,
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
    // SAFETY: an owned pidfd for the verified process; null siginfo, no flags.
    let result = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            libc::SIGTERM,
            std::ptr::null::<libc::siginfo_t>(),
            0u32,
        )
    };
    if result == 0 {
        Ok(UnmanagedTerm::Signaled)
    } else {
        gone(io::Error::last_os_error())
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
        })
    }

    pub fn leader_live(&self) -> io::Result<bool> {
        match stat(&proc_path(&self.proc_dir)) {
            Ok(status) => Ok(status.live()),
            Err(error) if absent(&error) => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub fn signal(&self, signal: i32) -> io::Result<bool> {
        match send_group_signal(&self.pidfd, signal) {
            Ok(()) => Ok(true),
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(false),
            Err(error) => Err(error),
        }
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
    /// member owning the row's TCP listener.
    pub fn validate_legacy(
        &self,
        boot: &Boot,
        started_epoch: i64,
        program: &Path,
        argv: &[String],
        port: u16,
        expected_env: &[(&str, &str)],
    ) -> io::Result<()> {
        let start = boot.start_epoch(self.ticks)?;
        if !self.leader_live()? || !(start - 1..=start + 15).contains(&started_epoch) {
            return Err(refused(
                "legacy leader start time does not match the persisted launch",
            ));
        }
        self.validate_launch(boot, program, argv, port, expected_env)
    }

    /// Every `validate_legacy` check except the start time: same UID,
    /// executable and argv, environment and a group-owned listener. Boot
    /// orphan adoption uses this: the adopted row's `started_at` may predate
    /// the surviving process (v0.9.7 picks the newest matching history row).
    pub fn validate_launch(
        &self,
        boot: &Boot,
        program: &Path,
        argv: &[String],
        port: u16,
        expected_env: &[(&str, &str)],
    ) -> io::Result<()> {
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
        if !command_matches(&path, program, argv)? {
            return Err(refused(
                "legacy leader executable or argv does not match the persisted launch",
            ));
        }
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
        Ok(())
    }
}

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

#[cfg(test)]
mod tests {
    use super::*;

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
