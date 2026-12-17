use std::{
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::PathBuf,
    sync::MutexGuard,
    thread,
    time::{Duration, Instant},
};

use witchgrid_rust_agent::inventory::{
    amd::{AmdGpu, AmdOutput, AmdParseError},
    linux::run_rocm_smi,
};

use super::GPU_FIXTURE_LOCK;

const HEADER: &str = r#"#!/bin/sh
[ "$#" -eq 6 ] && [ "$1" = --showmeminfo ] && [ "$2" = vram ] &&
[ "$3" = --showproductname ] && [ "$4" = --showpower ] &&
[ "$5" = --showtemp ] && [ "$6" = --json ] && [ "$LC_ALL" = C ] || exit 64
printf '%s\n' "$$" > "${0%/*}/pid"
"#;
const CARD: &str = r#"{"card0":{"Card series":"Fixture AMD"}}"#;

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
        let dir = std::env::temp_dir().join(format!("witchgrid-amd-{}-{name}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let fixture = Self {
            executable: dir.join("fake rocm-smi"),
            dir,
            _lock: lock,
        };
        if let Some(script) = script {
            fs::write(&fixture.executable, format!("{HEADER}{script}")).unwrap();
            fs::set_permissions(&fixture.executable, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fixture
    }

    fn run(&self, start_index: i32) -> Result<Vec<AmdGpu>, AmdParseError> {
        let output = run_rocm_smi(&self.executable);
        if self.executable.exists() {
            assert!(!self.proc_path("pid").exists());
        }
        output.parse(start_index)
    }

    fn proc_path(&self, pid_file: &str) -> PathBuf {
        let pid: u32 = fs::read_to_string(self.dir.join(pid_file))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        PathBuf::from(format!("/proc/{pid}"))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

pub(super) fn run_fixture(
    name: &str,
    input: Option<&AmdOutput<'_>>,
    start_index: i32,
) -> Result<Vec<AmdGpu>, AmdParseError> {
    let script = input.map(|input| {
        let stdout = input.stdout.replace('\'', "'\\''");
        format!("printf '%s' '{stdout}'\nexit {}\n", input.exit_code)
    });
    Fixture::new(name, script.as_deref()).run(start_index)
}

#[test]
fn accepts_exact_stdout_limit_and_rejects_extra_byte() {
    for extra in [0, 1] {
        let padding = 65_536 + extra - CARD.len();
        let script = format!("printf '%s' '{CARD}'\nprintf '%{padding}s' ''\n");
        let fixture = Fixture::new("limit", Some(&script));
        let gpus = fixture.run(3).unwrap();
        if extra == 0 {
            assert_eq!(gpus.len(), 1);
            assert_eq!(gpus[0].index, 3);
            assert_eq!(gpus[0].name, "Fixture AMD");
        } else {
            assert!(gpus.is_empty());
        }
    }
}

#[test]
fn stops_and_reaps_active_writer_before_deadline() {
    let fixture = Fixture::new("overflow", Some("exec /usr/bin/yes\n"));
    let start = Instant::now();
    assert!(fixture.run(0).unwrap().is_empty());
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[test]
fn discards_stderr_without_counting_it_against_stdout_limit() {
    let script = format!(
        "[ /proc/$$/fd/2 -ef /dev/null ] || exit 65\nprintf '%131072s' '' >&2\nprintf '\\377' >&2\nprintf '%s' '{CARD}'\n"
    );
    let fixture = Fixture::new("stderr", Some(&script));
    let gpus = fixture.run(0).unwrap();
    assert_eq!(gpus.len(), 1);
    assert_eq!(gpus[0].uuid, "card0");
}

#[test]
fn rejects_invalid_utf8_and_signal_exit() {
    for ending in ["printf '\\377'", "kill -KILL \"$$\""] {
        let script = format!("printf '%s' '{CARD}'\n{ending}\n");
        let fixture = Fixture::new("bad-capture", Some(&script));
        assert!(fixture.run(0).unwrap().is_empty());
    }
}

#[test]
fn times_out_and_reaps_child_even_after_stdout_closes() {
    let script = format!("printf '%s' '{CARD}'\nexec 1>&-\nexec /bin/sleep 8\n");
    let fixture = Fixture::new("closed-stdout", Some(&script));
    let start = Instant::now();
    assert!(fixture.run(0).unwrap().is_empty());
    assert!((Duration::from_secs(2)..Duration::from_secs(5)).contains(&start.elapsed()));
}

#[test]
fn times_out_with_inherited_stdout_and_kills_the_group() {
    let script = format!(
        "/bin/sleep 8 &\nprintf '%s\\n' \"$!\" > \"${{0%/*}}/descendant\"\nprintf '%s' '{CARD}'\n"
    );
    let fixture = Fixture::new("inherited-stdout", Some(&script));
    let start = Instant::now();
    assert!(fixture.run(0).unwrap().is_empty());
    assert!((Duration::from_secs(2)..Duration::from_secs(5)).contains(&start.elapsed()));

    // The descendant can be a zombie until its new parent waits.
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
