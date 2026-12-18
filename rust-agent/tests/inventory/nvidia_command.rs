use std::{
    collections::HashMap,
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::MutexGuard,
    thread,
    time::{Duration, Instant},
};

use serde_json::Value;
use witchgrid_rust_agent::inventory::{
    compute_apps::ComputeApp,
    linux::{
        ComputeAppsError, GpuCaptureError, NvidiaCommandOutput, UnmanagedCommandOutput,
        run_nvidia_compute_apps, run_nvidia_smi, run_nvidia_unmanaged_procs,
    },
    nvidia::NvidiaOutput,
    unmanaged::ProcessMetadata,
};

use super::GPU_FIXTURE_LOCK;

const HEADER: &str = r#"#!/bin/sh
[ "$#" -eq 2 ] &&
[ "$1" = "--query-gpu=index,name,memory.total,memory.free,uuid,power.draw,power.limit,temperature.gpu" ] &&
[ "$2" = "--format=csv,noheader,nounits" ] || exit 64
printf '%s\n' "$$" > "${0%/*}/pid"
"#;
const ROW: &str = "0, Fixture GPU, 32, 16, GPU-fixture, 2.5, 20, 45";

struct Fixture {
    dir: PathBuf,
    executable: PathBuf,
    _lock: MutexGuard<'static, ()>,
}

impl Fixture {
    fn new(name: &str, script: Option<&str>) -> Self {
        Self::with_header(name, HEADER, script)
    }

    fn with_header(name: &str, header: &str, script: Option<&str>) -> Self {
        let lock = GPU_FIXTURE_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let dir =
            std::env::temp_dir().join(format!("witchgrid-nvidia-{}-{name}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let fixture = Self {
            executable: dir.join("fake nvidia-smi"),
            dir,
            _lock: lock,
        };
        if let Some(script) = script {
            fs::write(&fixture.executable, format!("{header}{script}")).unwrap();
            fs::set_permissions(&fixture.executable, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fixture
    }

    fn run(&self) -> NvidiaCommandOutput {
        run_nvidia_smi(&self.executable)
    }

    fn proc_path(&self, pid_file: &str) -> PathBuf {
        let pid: u32 = fs::read_to_string(self.dir.join(pid_file))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        PathBuf::from(format!("/proc/{pid}"))
    }

    fn assert_reaped(&self) {
        assert!(!self.proc_path("pid").exists());
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn output_script(input: &NvidiaOutput<'_>) -> String {
    let stdout = input.stdout.replace('\'', "'\\''");
    format!("printf '%s' '{stdout}'\nexit {}\n", input.exit_code)
}

pub(super) fn check_fixture(case: &Value, expected: &Value, input: Option<&NvidiaOutput<'_>>) {
    let script = input.map(output_script);
    let fixture = Fixture::new(case["name"].as_str().unwrap(), script.as_deref());
    super::assert_nvidia_result(case, expected, fixture.run().parse());
    if input.is_some() {
        fixture.assert_reaped();
    }
}

#[test]
fn accepts_exact_stdout_limit_and_rejects_extra_byte() {
    for extra in [0, 1] {
        let row = format!("{ROW}\n");
        let padding = 65_536 + extra - row.len();
        let script = format!("printf '%s' '{row}'\nprintf '%{padding}s' ''\n");
        let fixture = Fixture::new("limit", Some(&script));
        let output = fixture.run();
        let gpus = output.parse().unwrap();
        assert_eq!(gpus.len(), usize::from(extra == 0));
        if extra == 0 {
            assert_eq!(gpus[0].name, "Fixture GPU");
        }
        fixture.assert_reaped();
    }
}

#[test]
fn stops_and_reaps_active_writer_before_deadline() {
    let fixture = Fixture::new("overflow", Some("exec /usr/bin/yes\n"));
    let start = Instant::now();
    assert!(fixture.run().parse().unwrap().is_empty());
    assert!(start.elapsed() < Duration::from_secs(2));
    fixture.assert_reaped();
}

#[test]
fn times_out_and_reaps_child_even_after_stdout_closes() {
    let script = format!("printf '%s\\n' '{ROW}'\nexec 1>&-\nexec /bin/sleep 8\n");
    let fixture = Fixture::new("closed-stdout", Some(&script));
    let start = Instant::now();
    assert!(fixture.run().parse().unwrap().is_empty());
    assert!((Duration::from_secs(2)..Duration::from_secs(5)).contains(&start.elapsed()));
    fixture.assert_reaped();
}

#[test]
fn times_out_with_inherited_stdout_and_kills_the_group() {
    let script = format!(
        "/bin/sleep 8 &\nprintf '%s\\n' \"$!\" > \"${{0%/*}}/descendant\"\nprintf '%s\\n' '{ROW}'\n"
    );
    let fixture = Fixture::new("inherited-stdout", Some(&script));
    let start = Instant::now();
    assert!(fixture.run().parse().unwrap().is_empty());
    assert!((Duration::from_secs(2)..Duration::from_secs(5)).contains(&start.elapsed()));
    fixture.assert_reaped();

    // The descendant may still be a zombie awaiting its new parent's wait.
    let stat = fixture.proc_path("descendant").join("stat");
    let start = Instant::now();
    loop {
        match fs::read_to_string(&stat) {
            Ok(stat) if stat.rsplit_once(") ").unwrap().1.starts_with('Z') => break,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
            result => assert!(start.elapsed() < Duration::from_secs(1), "{result:?}"),
        }
        thread::sleep(Duration::from_millis(5));
    }
}

const COMPUTE_HEADER: &str = r#"#!/bin/sh
dir="${0%/*}"
printf '%s\n' "$#" "$@" >> "$dir/args"
[ "$LC_ALL" = C ] && [ /proc/$$/fd/0 -ef /dev/null ] && [ /proc/$$/fd/2 -ef /dev/null ] || exit 64
printf '%s\n' "$$" >> "$dir/pid"
"#;
const GPUS: &[Option<(&str, i32)>] = &[Some(("GPU-a", 7))];
const APP_ROW: &str = "11,32,GPU-a\n";

impl Fixture {
    fn compute_apps(name: &str, script: Option<&str>) -> Self {
        Self::with_header(name, COMPUTE_HEADER, script)
    }

    fn query_compute_apps(
        &self,
        gpus: &[Option<(&str, i32)>],
    ) -> Result<Vec<ComputeApp>, ComputeAppsError> {
        let args = self.dir.join("args");
        let should_run = !gpus.is_empty() && self.executable.exists();
        let result = run_nvidia_compute_apps(&self.executable, gpus);
        if should_run {
            assert_eq!(
                fs::read_to_string(args).unwrap(),
                "2\n--query-compute-apps=pid,used_memory,gpu_uuid\n--format=csv,noheader,nounits\n"
            );
            self.assert_reaped();
        } else {
            assert!(!args.exists(), "unexpected compute-app invocation");
        }
        result
    }
}

pub(super) fn run_compute_apps_fixture(
    name: &str,
    gpus: &[Option<(&str, i32)>],
    input: Option<&NvidiaOutput<'_>>,
) -> Result<Vec<ComputeApp>, ComputeAppsError> {
    let script = input.map(output_script);
    Fixture::compute_apps(name, script.as_deref()).query_compute_apps(gpus)
}

#[test]
fn compute_apps_rejects_relative_executable() {
    assert_eq!(
        run_nvidia_compute_apps(Path::new("fake nvidia-smi"), GPUS),
        Err(ComputeAppsError::Capture(
            GpuCaptureError::RelativeExecutable
        ))
    );
}

#[test]
fn compute_apps_accepts_exact_limit_and_rejects_extra_byte() {
    for extra in [0, 1] {
        let padding = 65_536 + extra - APP_ROW.len();
        let script = format!("printf '%s' '{APP_ROW}'\nprintf '%{padding}s' ''\n");
        let fixture = Fixture::compute_apps("compute-limit", Some(&script));
        let result = fixture.query_compute_apps(GPUS);
        if extra == 0 {
            assert_eq!(
                result.unwrap(),
                [ComputeApp {
                    pid: 11,
                    gpu_index: 7,
                    used_mb: 32
                }]
            );
        } else {
            assert_eq!(
                result,
                Err(ComputeAppsError::Capture(GpuCaptureError::StdoutLimit))
            );
        }
    }
}

#[test]
fn compute_apps_reaps_active_writer_on_overflow() {
    let fixture = Fixture::compute_apps("compute-writer", Some("exec /usr/bin/yes\n"));
    let start = Instant::now();
    assert_eq!(
        fixture.query_compute_apps(GPUS),
        Err(ComputeAppsError::Capture(GpuCaptureError::StdoutLimit))
    );
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[test]
fn compute_apps_propagates_invalid_utf8_after_valid_row() {
    let script = format!("printf '%s' '{APP_ROW}'\nprintf '\\377'\n");
    let fixture = Fixture::compute_apps("compute-utf8", Some(&script));
    assert_eq!(
        fixture.query_compute_apps(GPUS),
        Err(ComputeAppsError::Capture(GpuCaptureError::InvalidUtf8))
    );
}

#[test]
fn compute_apps_times_out_and_reaps_child_after_valid_row_and_eof() {
    let script = format!("printf '%s' '{APP_ROW}'\nexec 1>&-\nexec /bin/sleep 8\n");
    let fixture = Fixture::compute_apps("compute-deadline", Some(&script));
    let start = Instant::now();
    assert_eq!(
        fixture.query_compute_apps(GPUS),
        Err(ComputeAppsError::Capture(GpuCaptureError::Deadline))
    );
    assert!((Duration::from_secs(2)..Duration::from_secs(5)).contains(&start.elapsed()));
}

const UNMANAGED_ROW: &str = "11,worker,32,GPU-a\n";

impl Fixture {
    fn query_unmanaged<'a>(
        &self,
        gpus: &'a [Option<(&'a str, i32)>],
        known_pids: &'a [i32],
        metadata: &'a HashMap<i32, ProcessMetadata>,
    ) -> Result<UnmanagedCommandOutput<'a>, GpuCaptureError> {
        let args = self.dir.join("args");
        let should_run = !gpus.is_empty() && self.executable.exists();
        let result = run_nvidia_unmanaged_procs(&self.executable, gpus, known_pids, metadata);
        if should_run {
            assert_eq!(
                fs::read_to_string(args).unwrap(),
                "2\n--query-compute-apps=pid,process_name,used_memory,gpu_uuid\n--format=csv,noheader,nounits\n"
            );
            self.assert_reaped();
        } else {
            assert!(!args.exists(), "unexpected unmanaged invocation");
        }
        result
    }
}

pub(super) fn run_unmanaged_fixture<'a>(
    name: &str,
    gpus: &'a [Option<(&'a str, i32)>],
    known_pids: &'a [i32],
    input: Option<&NvidiaOutput<'_>>,
    metadata: &'a HashMap<i32, ProcessMetadata>,
) -> UnmanagedCommandOutput<'a> {
    let script = input.map(output_script);
    Fixture::compute_apps(name, script.as_deref())
        .query_unmanaged(gpus, known_pids, metadata)
        .expect(name)
}

#[test]
fn unmanaged_skips_empty_gpus_before_executable_validation() {
    let relative = Path::new("fake nvidia-smi");
    let metadata = HashMap::new();
    let output = run_nvidia_unmanaged_procs(relative, &[], &[], &metadata).unwrap();
    assert!(output.parse().unwrap().is_empty());
    assert_eq!(
        run_nvidia_unmanaged_procs(relative, GPUS, &[], &metadata).unwrap_err(),
        GpuCaptureError::RelativeExecutable
    );
}

#[test]
fn unmanaged_accepts_exact_limit_and_rejects_extra_byte() {
    let metadata = HashMap::new();
    for extra in [0, 1] {
        let padding = 65_536 + extra - UNMANAGED_ROW.len();
        let script = format!("printf '%s' '{UNMANAGED_ROW}'\nprintf '%{padding}s' ''\n");
        let fixture = Fixture::compute_apps("unmanaged-limit", Some(&script));
        let result = fixture.query_unmanaged(GPUS, &[], &metadata);
        if extra == 0 {
            let output = result.unwrap();
            let rows = output.parse().unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].process_name, "worker");
        } else {
            assert_eq!(result.unwrap_err(), GpuCaptureError::StdoutLimit);
        }
    }
}

#[test]
fn unmanaged_reaps_active_writer_on_overflow() {
    let fixture = Fixture::compute_apps("unmanaged-writer", Some("exec /usr/bin/yes\n"));
    let start = Instant::now();
    assert_eq!(
        fixture
            .query_unmanaged(GPUS, &[], &HashMap::new())
            .unwrap_err(),
        GpuCaptureError::StdoutLimit
    );
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[test]
fn unmanaged_propagates_invalid_utf8_after_valid_row() {
    let script = format!("printf '%s' '{UNMANAGED_ROW}'\nprintf '\\377'\n");
    let fixture = Fixture::compute_apps("unmanaged-utf8", Some(&script));
    assert_eq!(
        fixture
            .query_unmanaged(GPUS, &[], &HashMap::new())
            .unwrap_err(),
        GpuCaptureError::InvalidUtf8
    );
}

#[test]
fn unmanaged_times_out_and_reaps_child_after_valid_row_and_eof() {
    let script = format!("printf '%s' '{UNMANAGED_ROW}'\nexec 1>&-\nexec /bin/sleep 8\n");
    let fixture = Fixture::compute_apps("unmanaged-deadline", Some(&script));
    let start = Instant::now();
    assert_eq!(
        fixture
            .query_unmanaged(GPUS, &[], &HashMap::new())
            .unwrap_err(),
        GpuCaptureError::Deadline
    );
    assert!((Duration::from_secs(2)..Duration::from_secs(5)).contains(&start.elapsed()));
}
