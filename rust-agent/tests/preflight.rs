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
