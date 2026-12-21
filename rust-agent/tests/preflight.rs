// Seccomp, prctl and pidfd fixtures for the Linux process preflight.
#![cfg(target_os = "linux")]

use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn instruction(code: u32, jt: u8, jf: u8, k: u32) -> libc::sock_filter {
    libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    }
}

struct Paths {
    data: PathBuf,
    home: PathBuf,
    declarations: PathBuf,
}

fn fixture(name: &str) -> (Fixture, Paths) {
    let root =
        std::env::temp_dir().join(format!("witchgrid-preflight-{}-{name}", std::process::id()));
    DirBuilder::new().mode(0o700).create(&root).unwrap();
    let fixture = Fixture(root);
    let paths = Paths {
        data: fixture.0.join("data"),
        home: fixture.0.join("home"),
        declarations: fixture.0.join("declarations"),
    };
    for path in [&paths.data, &paths.home, &paths.declarations] {
        fs::create_dir(path).unwrap();
    }
    (fixture, paths)
}

/// Terminate on any socket or fork attempt, then allow everything else.
fn finish_filter(filters: &mut Vec<libc::sock_filter>) {
    let mut deny = |number, action| {
        filters.push(instruction(
            libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K,
            0,
            1,
            number,
        ));
        filters.push(instruction(libc::BPF_RET | libc::BPF_K, 0, 0, action));
    };
    for number in [
        libc::SYS_socket,
        libc::SYS_bind,
        libc::SYS_listen,
        libc::SYS_clone,
        libc::SYS_clone3,
    ] {
        deny(number as u32, libc::SECCOMP_RET_KILL_PROCESS);
    }
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    for number in [libc::SYS_fork, libc::SYS_vfork] {
        deny(number as u32, libc::SECCOMP_RET_KILL_PROCESS);
    }
    filters.push(instruction(
        libc::BPF_RET | libc::BPF_K,
        0,
        0,
        libc::SECCOMP_RET_ALLOW,
    ));
}

fn run_filtered(paths: &Paths, filters: Vec<libc::sock_filter>) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_witchgrid-rust-agent"));
    cmd.env_clear()
        .env("HOME", &paths.home)
        .env("WITCHGRID_DATA_DIR", &paths.data)
        .env("WITCHGRID_LOCAL_SERVICES", &paths.declarations)
        .env("WITCHGRID_NODE_ID", "offline-preflight-test")
        // Required as in v0.9.7. The preflight fails before any socket, so
        // neither URL is contacted; port 9 and loopback keep it inert anyway.
        .env("WITCHGRID_CP_URL", "http://127.0.0.1:9")
        .env("WITCHGRID_AGENT_URL", "http://127.0.0.1:9")
        .env("WITCHGRID_AGENT_HOST", "127.0.0.1")
        .env("WITCHGRID_AGENT_PORT", "0");
    // SAFETY: pre_exec only makes prctl syscalls on the child and reports the
    // OS errno on failure. The initialized BPF array stays alive and the
    // kernel copies it during PR_SET_SECCOMP.
    unsafe {
        cmd.pre_exec(move || {
            let zero = 0 as libc::c_ulong;
            let program = libc::sock_fprog {
                len: filters.len() as u16,
                filter: filters.as_ptr().cast_mut(),
            };
            if libc::prctl(
                libc::PR_SET_NO_NEW_PRIVS,
                1 as libc::c_ulong,
                zero,
                zero,
                zero,
            ) != 0
                || libc::prctl(
                    libc::PR_SET_SECCOMP,
                    libc::SECCOMP_MODE_FILTER as libc::c_ulong,
                    &program as *const libc::sock_fprog,
                    zero,
                    zero,
                ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.output().unwrap()
}

fn check_failure(name: &str, syscall: libc::c_long, errno: i32, check: &str, existing_db: bool) {
    let (_fixture, paths) = fixture(name);
    let db = paths.data.join("witchgrid-agent.db");
    if existing_db {
        fs::write(&db, b"untouched fixture database").unwrap();
    }

    // seccomp_data starts with the system call number. Return the requested
    // errno for the capability probe and terminate on any socket or fork attempt.
    let mut filters = vec![
        instruction(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, 0, 0),
        instruction(
            libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K,
            0,
            1,
            syscall as u32,
        ),
        instruction(
            libc::BPF_RET | libc::BPF_K,
            0,
            0,
            libc::SECCOMP_RET_ERRNO | errno as u32,
        ),
    ];
    finish_filter(&mut filters);
    let output = run_filtered(&paths, filters);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(&format!("runtime process capability preflight ({check})")),
        "{stderr}"
    );
    assert!(stderr.contains(&format!("os error {errno}")), "{stderr}");
    assert!(!stderr.contains("listening"), "{stderr}");
    assert!(output.stdout.is_empty());
    let entries: Vec<_> = fs::read_dir(&paths.data)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    if existing_db {
        assert_eq!(entries.as_slice(), std::slice::from_ref(&db));
        assert_eq!(fs::read(db).unwrap(), b"untouched fixture database");
    } else {
        assert!(entries.is_empty());
    }
    assert!(fs::read_dir(&paths.home).unwrap().next().is_none());
    assert!(fs::read_dir(&paths.declarations).unwrap().next().is_none());
}

/// A pre-6.9 kernel: `pidfd_send_signal` answers EINVAL only for the
/// process-group flag. The preflight selects the verified kill(-pgid)
/// fallback, logs it, and startup continues to the HTTP bind (which the
/// filter turns into SIGSYS, so nothing listens or writes state).
#[cfg(target_endian = "little")]
#[test]
fn pre_6_9_kernel_selects_the_verified_kill_fallback() {
    const PIDFD_SIGNAL_PROCESS_GROUP: u32 = 1 << 2;
    // Low word of seccomp_data.args[3] (the flags argument).
    const FLAGS_LOW: u32 = 16 + 3 * 8;
    let (_fixture, paths) = fixture("pre-6-9");
    let load = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
    let jeq = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
    let mut filters = vec![
        instruction(load, 0, 0, 0),
        instruction(jeq, 0, 3, libc::SYS_pidfd_send_signal as u32),
        instruction(load, 0, 0, FLAGS_LOW),
        instruction(jeq, 0, 1, PIDFD_SIGNAL_PROCESS_GROUP),
        instruction(
            libc::BPF_RET | libc::BPF_K,
            0,
            0,
            libc::SECCOMP_RET_ERRNO | libc::EINVAL as u32,
        ),
        instruction(load, 0, 0, 0),
    ];
    finish_filter(&mut filters);
    let output = run_filtered(&paths, filters);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("runtime process capability preflight"),
        "{stderr}"
    );
    assert!(
        stderr.contains("[agent] process-group signalling: verified kill(-pgid) fallback"),
        "{stderr}"
    );
    assert_eq!(
        std::os::unix::process::ExitStatusExt::signal(&output.status),
        Some(libc::SIGSYS),
        "{stderr}"
    );
    assert!(fs::read_dir(&paths.data).unwrap().next().is_none());
}

#[test]
fn unsupported_pidfd_open_fails_before_side_effects() {
    check_failure(
        "pidfd-open",
        libc::SYS_pidfd_open,
        libc::ENOSYS,
        "pidfd_open",
        false,
    );
}

#[test]
fn unsupported_group_signal_fails_before_side_effects() {
    check_failure(
        "unsupported-group",
        libc::SYS_pidfd_send_signal,
        libc::EINVAL,
        "pidfd_send_signal process-group signal 0",
        false,
    );
}

#[test]
fn denied_group_signal_fails_before_side_effects() {
    check_failure(
        "denied-group",
        libc::SYS_pidfd_send_signal,
        libc::EPERM,
        "pidfd_send_signal process-group signal 0",
        true,
    );
}

#[test]
fn denied_procfs_access_fails_before_side_effects() {
    check_failure(
        "denied-procfs",
        libc::SYS_getdents64,
        libc::EACCES,
        "procfs identity access",
        false,
    );
}

/// Seccomp filter for the group-leader fixtures: terminate on the first
/// socket (the HTTP bind follows the preflight's log line), allow the rest,
/// including fork for the shell and the preflight's probe helper.
fn socket_kill_filter() -> Vec<libc::sock_filter> {
    let mut filters = vec![instruction(
        libc::BPF_LD | libc::BPF_W | libc::BPF_ABS,
        0,
        0,
        0,
    )];
    for number in [libc::SYS_socket, libc::SYS_bind, libc::SYS_listen] {
        filters.push(instruction(
            libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K,
            0,
            1,
            number as u32,
        ));
        filters.push(instruction(
            libc::BPF_RET | libc::BPF_K,
            0,
            0,
            libc::SECCOMP_RET_KILL_PROCESS,
        ));
    }
    filters.push(instruction(
        libc::BPF_RET | libc::BPF_K,
        0,
        0,
        libc::SECCOMP_RET_ALLOW,
    ));
    filters
}

/// The agent's startup in a fresh process group led by `/bin/sh`.
/// - `leader_exits = false`: sh stays alive as the leader and waits.
/// - `leader_exits = true`: a background subshell waits until sh has exited
///   and been reaped, then execs the agent, so the agent's group has no
///   leader for the whole preflight (`setsid sh -c 'agent & exit'`).
///
/// Returns the agent's stderr and its wait status (it dies with SIGSYS at
/// the HTTP bind).
fn run_in_group(name: &str, leader_exits: bool, force_fallback: bool) -> (String, i32) {
    let (_fixture, paths) = fixture(name);
    let log = paths.home.parent().unwrap().join("agent.log");
    let script = if leader_exits {
        r#"leader=$$
(while kill -0 "$leader" 2>/dev/null; do sleep 0.01; done; exec "$0" 2>"$1") >/dev/null &
echo $!
exit 0"#
    } else {
        r#"echo $$; "$0" 2>"$1"; status=$?; exit "$status""#
    };
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(script)
        .arg(env!("CARGO_BIN_EXE_witchgrid-rust-agent"))
        .arg(&log)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &paths.home)
        .env("WITCHGRID_DATA_DIR", &paths.data)
        .env("WITCHGRID_LOCAL_SERVICES", &paths.declarations)
        .env("WITCHGRID_NODE_ID", "offline-preflight-test")
        .env("WITCHGRID_CP_URL", "http://127.0.0.1:9")
        .env("WITCHGRID_AGENT_URL", "http://127.0.0.1:9")
        .env("WITCHGRID_AGENT_HOST", "127.0.0.1")
        .env("WITCHGRID_AGENT_PORT", "0")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        // The background subshell must not hold a pipe `output()` reads.
        .stderr(std::process::Stdio::null())
        .process_group(0);
    if force_fallback {
        cmd.env("WITCHGRID_RUST_FORCE_PGID_FALLBACK", "1");
    }
    let filters = socket_kill_filter();
    // SAFETY: as in run_filtered: prctl syscalls only, the BPF array outlives
    // the call and the kernel copies it.
    unsafe {
        cmd.pre_exec(move || {
            let zero = 0 as libc::c_ulong;
            let program = libc::sock_fprog {
                len: filters.len() as u16,
                filter: filters.as_ptr().cast_mut(),
            };
            if libc::prctl(
                libc::PR_SET_NO_NEW_PRIVS,
                1 as libc::c_ulong,
                zero,
                zero,
                zero,
            ) != 0
                || libc::prctl(
                    libc::PR_SET_SECCOMP,
                    libc::SECCOMP_MODE_FILTER as libc::c_ulong,
                    &program as *const libc::sock_fprog,
                    zero,
                    zero,
                ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let status = if leader_exits {
        // The orphaned agent is re-parented to this test process so its
        // exit status can be collected. Only the specific PID is waited for.
        // SAFETY: prctl with integer arguments only.
        assert_eq!(
            unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) },
            0
        );
        let output = cmd.output().unwrap();
        assert!(output.status.success());
        let agent: libc::pid_t = String::from_utf8(output.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let mut status = 0;
        // SAFETY: waits for one specific descendant; status is a valid out pointer.
        assert_eq!(unsafe { libc::waitpid(agent, &mut status, 0) }, agent);
        status
    } else {
        let output = cmd.output().unwrap();
        let leader: i32 = String::from_utf8(output.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(leader > 1);
        // sh reports the agent's SIGSYS death as 128 + SIGSYS.
        assert_eq!(output.status.code(), Some(128 + libc::SIGSYS));
        libc::SIGSYS
    };
    let stderr = fs::read_to_string(&log).unwrap();
    assert!(fs::read_dir(&paths.data).unwrap().next().is_none());
    (stderr, status)
}

fn group_signal_line(stderr: &str) -> &str {
    assert!(
        !stderr.contains("runtime process capability preflight"),
        "{stderr}"
    );
    stderr
        .lines()
        .find(|line| line.starts_with("[agent] process-group signalling: "))
        .unwrap_or_else(|| panic!("no group-signal line: {stderr}"))
}

/// An agent whose process group leader has exited (started by a shell that
/// then exited: `nohup agent &` over ssh, cron/@reboot, `sh -c 'agent &
/// exit'`) passes the preflight and selects the same group-signal mode as
/// with a live leader, for both the detected and the forced fallback mode.
#[test]
fn leaderless_group_selects_the_same_mode_as_a_live_leader() {
    for force_fallback in [false, true] {
        let suffix = if force_fallback { "-fallback" } else { "" };
        let (live, live_status) = run_in_group(&format!("live{suffix}"), false, force_fallback);
        let (orphan, orphan_status) =
            run_in_group(&format!("orphan{suffix}"), true, force_fallback);
        assert_eq!(live_status, libc::SIGSYS);
        // SIGSYS at the bind: the preflight passed and startup continued.
        assert!(libc::WIFSIGNALED(orphan_status), "{orphan}");
        assert_eq!(libc::WTERMSIG(orphan_status), libc::SIGSYS, "{orphan}");
        assert_eq!(group_signal_line(&orphan), group_signal_line(&live));
        if force_fallback {
            assert!(
                group_signal_line(&orphan).contains("verified kill(-pgid) fallback"),
                "{orphan}"
            );
        }
    }
}
