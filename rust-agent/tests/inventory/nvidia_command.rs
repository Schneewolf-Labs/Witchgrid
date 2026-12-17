use std::{
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::PathBuf,
    sync::{Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};

use serde_json::Value;
use witchgrid_rust_agent::inventory::{
    linux::{NvidiaCommandOutput, run_nvidia_smi},
    nvidia::NvidiaOutput,
};

// Serialize script creation and execution to avoid inherited write descriptors
// from concurrent fixture creation causing ETXTBSY.
static FIXTURE_LOCK: Mutex<()> = Mutex::new(());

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
        let lock = FIXTURE_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let dir =
            std::env::temp_dir().join(format!("witchgrid-nvidia-{}-{name}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let fixture = Self {
            executable: dir.join("fake nvidia-smi"),
            dir,
            _lock: lock,
        };
        if let Some(script) = script {
            fs::write(&fixture.executable, format!("{HEADER}{script}")).unwrap();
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

pub(super) fn check_fixture(case: &Value, expected: &Value, input: Option<&NvidiaOutput<'_>>) {
    let script = input.map(|input| {
        let stdout = input.stdout.replace('\'', "'\\''");
        format!("printf '%s' '{stdout}'\nexit {}\n", input.exit_code)
    });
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
