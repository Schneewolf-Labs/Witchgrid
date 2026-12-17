#![cfg(target_os = "linux")]

use std::{
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
    time::{Duration, Instant},
};

use witchgrid_rust_agent::inventory::{
    DiskField, DiskParseError, DiskParseErrorKind,
    linux::{InventoryError, SysinfoSample, collect_with, run_df},
};

// A concurrent spawn can inherit a writable script descriptor before exec,
// causing ETXTBSY when another test tries to exec that script.
static FIXTURE_LOCK: Mutex<()> = Mutex::new(());

struct Fixture {
    dir: PathBuf,
    executable: PathBuf,
    _lock: MutexGuard<'static, ()>,
}

impl Fixture {
    fn new(name: &str, script: &str) -> Self {
        let lock = FIXTURE_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let dir = std::env::temp_dir().join(format!("witchgrid-df-{}-{name}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let fixture = Self {
            executable: dir.join("fake df"),
            dir,
            _lock: lock,
        };
        fs::write(&fixture.executable, format!("#!/bin/sh\n{script}")).unwrap();
        fs::set_permissions(&fixture.executable, fs::Permissions::from_mode(0o700)).unwrap();
        fixture
    }

    fn run(&self, operand: &str) -> Option<String> {
        run_df(&self.executable, ["df", "-B1", "--", operand])
    }

    fn assert_reaped(&self, pid_file: &Path) {
        let pid: u32 = fs::read_to_string(pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn passes_one_literal_operand_after_end_of_options() {
    let fixture = Fixture::new(
        "literal",
        r#"[ "$#" -eq 3 ] && [ "$1" = -B1 ] && [ "$2" = -- ] || exit 64
printf '%s' "$3"
"#,
    );
    let operand = "-scan with space;$(printf wrong)";
    assert_eq!(fixture.run(operand).as_deref(), Some(operand));
}

#[test]
fn failed_spawn_nonzero_exit_and_invalid_utf8_are_unavailable() {
    let fixture = Fixture::new(
        "unavailable",
        r#"case "$3" in
    nonzero) printf 'plausible stdout\n'; exit 7 ;;
    invalid-utf8) printf '\377\n' ;;
esac
"#,
    );
    assert_eq!(fixture.run("nonzero"), None);
    assert_eq!(fixture.run("invalid-utf8"), None);
    assert_eq!(
        run_df(
            &fixture.dir.join("missing executable"),
            ["df", "-B1", "--", "/"]
        ),
        None
    );
}

#[test]
fn accepts_limit_and_rejects_one_byte_more() {
    let fixture = Fixture::new("limit", "exec /usr/bin/head -c \"$3\" /dev/zero\n");
    let output = fixture.run("65536").unwrap();
    assert_eq!(output.as_bytes(), &[0; 65_536]);
    assert_eq!(fixture.run("65537"), None);
}

#[test]
fn over_limit_writer_is_killed_and_reaped_before_timeout() {
    let fixture = Fixture::new(
        "overflow",
        "printf '%s\\n' \"$$\" > \"$3\"\nexec /usr/bin/yes\n",
    );
    let pid_file = fixture.dir.join("child pid");
    let start = Instant::now();
    assert_eq!(fixture.run(pid_file.to_str().unwrap()), None);
    assert!(start.elapsed() < Duration::from_secs(2));
    fixture.assert_reaped(&pid_file);
}

#[test]
fn times_out_and_reaps_hanging_child_even_after_stdout_closes() {
    let fixture = Fixture::new(
        "hang",
        "printf '%s\\n' \"$$\" > \"$3\"\nexec 1>&-\nexec /bin/sleep 8\n",
    );
    let pid_file = fixture.dir.join("child pid");
    let start = Instant::now();
    assert_eq!(fixture.run(pid_file.to_str().unwrap()), None);
    assert!((Duration::from_secs(2)..Duration::from_secs(5)).contains(&start.elapsed()));
    fixture.assert_reaped(&pid_file);
}

#[test]
fn times_out_when_descendant_holds_stdout_after_child_exits() {
    let fixture = Fixture::new(
        "inherited",
        "printf '%s\\n' \"$$\" > \"$3\"\n/bin/sleep 8 &\nprintf 'partial stdout\\n'\n",
    );
    let pid_file = fixture.dir.join("child pid");
    let start = Instant::now();
    assert_eq!(fixture.run(pid_file.to_str().unwrap()), None);
    assert!((Duration::from_secs(2)..Duration::from_secs(5)).contains(&start.elapsed()));
    fixture.assert_reaped(&pid_file);
}

#[test]
fn collection_skips_unavailable_and_surfaces_invalid_numeric_output() {
    let fixture = Fixture::new(
        "collection",
        r#"printf 'Filesystem header\n/dev/fixture 4194304 ignored bad ignored\n'
[ "$3" != unavailable ]
"#,
    );
    let mut invoked = Vec::new();
    let result = collect_with(
        Some("unavailable"),
        &["invalid"],
        || 1,
        || {
            Ok(SysinfoSample {
                totalram: 0,
                freeram: 0,
                bufferram: 0,
                mem_unit: 1,
            })
        },
        |_| true,
        |argv| {
            invoked.push(argv[3].to_owned());
            run_df(&fixture.executable, argv)
        },
        None,
    );
    let Err(InventoryError::Disk(err)) = result else {
        panic!("expected invalid disk output");
    };
    assert_eq!(invoked, ["unavailable", "invalid"]);
    assert_eq!(
        err,
        DiskParseError {
            path: "invalid",
            field: DiskField::Free,
            kind: DiskParseErrorKind::InvalidNumber,
        }
    );
}
