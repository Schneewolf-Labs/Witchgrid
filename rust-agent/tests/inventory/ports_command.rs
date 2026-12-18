use std::{
    collections::HashMap,
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::MutexGuard,
    time::{Duration, Instant},
};

use witchgrid_rust_agent::inventory::{
    linux::{GpuCaptureError, ListeningPortsError, run_listening_ports},
    ports::SsOutput,
};

use super::GPU_FIXTURE_LOCK;

const HEADER: &str = r#"#!/bin/sh
dir="${0%/*}"
printf '%s\n' "$#" "$@" >> "$dir/args"
printf '%s\n' "$$" >> "$dir/pid"
[ "$LC_ALL" = C ] && [ /proc/$$/fd/0 -ef /dev/null ] && [ /proc/$$/fd/2 -ef /dev/null ] || exit 64
: > "$dir/ready"
"#;
const ROW: &str = "LISTEN 0 1 *:80 *:* pid=007\n";

struct Fixture {
    dir: PathBuf,
    executable: PathBuf,
    _lock: MutexGuard<'static, ()>,
}

impl Fixture {
    fn new(name: &str, script: Option<&str>) -> Self {
        let lock = GPU_FIXTURE_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let dir =
            std::env::temp_dir().join(format!("witchgrid-ports-{}-{name}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let fixture = Self {
            executable: dir.join("fake ss"),
            dir,
            _lock: lock,
        };
        if let Some(script) = script {
            fs::write(&fixture.executable, format!("{HEADER}{script}")).unwrap();
            fs::set_permissions(&fixture.executable, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fixture
    }

    fn run(&self) -> Result<HashMap<String, Vec<i32>>, ListeningPortsError> {
        let args = self.dir.join("args");
        let pid_file = self.dir.join("pid");
        let ready = self.dir.join("ready");
        let result = run_listening_ports(&self.executable);
        if self.executable.exists() {
            assert_eq!(fs::read_to_string(args).unwrap(), "1\n-Hltnp\n");
            assert!(ready.exists(), "expected C locale and null stdin/stderr");
            let pid: u32 = fs::read_to_string(pid_file)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert!(
                !Path::new(&format!("/proc/{pid}")).exists(),
                "child {pid} was not reaped"
            );
        } else {
            assert!(!args.exists());
            assert!(!pid_file.exists());
            assert!(!ready.exists());
        }
        result
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

pub(super) fn run_ports_fixture(
    name: &str,
    input: Option<&SsOutput<'_>>,
) -> Result<HashMap<String, Vec<i32>>, ListeningPortsError> {
    let script = input.map(|input| {
        let stdout = input.stdout.replace('\'', "'\\''");
        format!("printf '%s' '{stdout}'\nexit {}\n", input.exit_code)
    });
    Fixture::new(name, script.as_deref()).run()
}

#[test]
fn rejects_relative_executable() {
    assert_eq!(
        run_listening_ports(Path::new("fake ss")),
        Err(ListeningPortsError::Capture(
            GpuCaptureError::RelativeExecutable
        ))
    );
}

#[test]
fn accepts_exact_stdout_limit_and_rejects_extra_byte() {
    for extra in [0, 1] {
        let padding = 65_536 + extra - ROW.len();
        let script = format!("printf '%s' '{ROW}'\nprintf '%{padding}s' ''\n");
        let fixture = Fixture::new("limit", Some(&script));
        let result = fixture.run();
        if extra == 0 {
            assert_eq!(
                result.unwrap(),
                HashMap::from([("007".to_owned(), vec![80])])
            );
        } else {
            assert_eq!(
                result,
                Err(ListeningPortsError::Capture(GpuCaptureError::StdoutLimit))
            );
        }
    }
}

#[test]
fn stops_and_reaps_active_writer_before_deadline() {
    let fixture = Fixture::new("writer", Some("exec /usr/bin/yes\n"));
    let start = Instant::now();
    assert_eq!(
        fixture.run(),
        Err(ListeningPortsError::Capture(GpuCaptureError::StdoutLimit))
    );
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[test]
fn propagates_invalid_utf8_after_valid_row() {
    let script = format!("printf '%s' '{ROW}'\nprintf '\\377'\n");
    let fixture = Fixture::new("utf8", Some(&script));
    assert_eq!(
        fixture.run(),
        Err(ListeningPortsError::Capture(GpuCaptureError::InvalidUtf8))
    );
}

#[test]
fn times_out_and_reaps_child_after_valid_row_and_eof() {
    let script = format!("printf '%s' '{ROW}'\nexec 1>&-\nexec /bin/sleep 8\n");
    let fixture = Fixture::new("deadline", Some(&script));
    let start = Instant::now();
    assert_eq!(
        fixture.run(),
        Err(ListeningPortsError::Capture(GpuCaptureError::Deadline))
    );
    assert!((Duration::from_secs(2)..Duration::from_secs(5)).contains(&start.elapsed()));
}
