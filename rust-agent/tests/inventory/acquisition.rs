use std::{
    collections::HashMap,
    env, fs, io,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
};

use serde::Deserialize;
use serde_json::Value;
use witchgrid_rust_agent::inventory::{
    cmdline::CmdlineTextError,
    linux::{
        CmdlineReadError, GpuCaptureError, InventoryAcquisitionError, ListeningPortsError,
        ProcessMetadataError, UnmanagedBatchError, acquire_unmanaged_inventory,
    },
    ports::{PortErrorKind, PortParseError},
    unmanaged::{UnmanagedErrorKind, UnmanagedField, UnmanagedParseError},
};

struct FixtureDir(PathBuf);

impl FixtureDir {
    fn new(name: &str) -> Self {
        let path = env::temp_dir().join(format!(
            "witchgrid-acquisition-{}-{name}",
            std::process::id()
        ));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }
}

impl Drop for FixtureDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Deserialize)]
struct Gpu {
    uuid: String,
    index: i32,
}

#[derive(Deserialize)]
struct CommandResult {
    exit_code: i32,
    output: String,
}

#[derive(Deserialize)]
struct Metadata {
    input: Option<Vec<u8>>,
    owner: Option<CommandResult>,
    #[serde(default)]
    directory: bool,
    #[serde(default)]
    leading_spaces: usize,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    gpus: Vec<Gpu>,
    known_pids: Vec<i32>,
    query: Option<CommandResult>,
    ss: Option<CommandResult>,
    metadata: HashMap<i32, Metadata>,
    selected: Vec<i32>,
    rust_owners: Vec<i32>,
    rows: Option<Value>,
    #[serde(default)]
    missing_stat: bool,
    #[serde(default)]
    alias: bool,
    rust_error: Option<String>,
    error_pid: Option<i32>,
    error_bytes: Option<Vec<u8>>,
    source_error: Option<String>,
}

fn corpus() -> Vec<Case> {
    serde_json::from_str(include_str!("../fixtures/inventory_acquisition_cases.json")).unwrap()
}

fn fake(dir: &Path, name: &str) {
    let path = dir.join(name);
    fs::write(
        &path,
        include_bytes!("../fixtures/inventory_acquisition_command.sh"),
    )
    .unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn command_result(dir: &Path, name: &str, output: &[u8], status: i32) {
    fs::write(dir.join(format!("{name}.stdout")), output).unwrap();
    fs::write(dir.join(format!("{name}.status")), format!("{status}\n")).unwrap();
}

fn prepare(dir: &Path, case: &Case) {
    fs::create_dir(dir).unwrap();
    for (name, result) in [("nvidia-smi", &case.query), ("ss", &case.ss)] {
        if let Some(result) = result {
            fake(dir, name);
            command_result(dir, name, result.output.as_bytes(), result.exit_code);
        }
    }
    if !case.missing_stat {
        fake(dir, "stat");
    }
    for (pid, metadata) in &case.metadata {
        let path = dir.join(format!("cmdline-{pid}"));
        if metadata.directory {
            fs::create_dir(path).unwrap();
        } else if let Some(input) = &metadata.input {
            let mut bytes = vec![b' '; metadata.leading_spaces];
            bytes.extend(input);
            fs::write(path, bytes).unwrap();
        }
        if let Some(owner) = &metadata.owner {
            command_result(
                dir,
                &format!("owner-{pid}"),
                owner.output.as_bytes(),
                owner.exit_code,
            );
        }
    }
}

const NVIDIA_LOG: &str = "nvidia-smi\n--query-compute-apps=pid,process_name,used_memory,gpu_uuid\n--format=csv,noheader,nounits\n";
const SS_LOG: &str = "ss\n-Hltnp\n";

fn check_samples(root: &Path, source: Option<&Value>) {
    let cases = corpus();
    assert_eq!(cases.len(), 16);
    if let Some(source) = source {
        assert_eq!(source.as_object().unwrap().len(), cases.len());
    }
    for (index, case) in cases.into_iter().enumerate() {
        let name = &case.name;
        let dir = root.join(index.to_string());
        prepare(&dir, &case);
        let paths: HashMap<_, _> = case
            .selected
            .iter()
            .map(|&pid| (pid, dir.join(format!("cmdline-{pid}"))))
            .collect();
        let gpus: Vec<_> = case
            .gpus
            .iter()
            .map(|gpu| Some((gpu.uuid.as_str(), gpu.index)))
            .collect();
        let mut selected = Vec::new();
        let result = acquire_unmanaged_inventory(
            &dir.join("nvidia-smi"),
            &dir.join("ss"),
            &dir.join("stat"),
            &gpus,
            &case.known_pids,
            |pid| {
                selected.push(pid);
                paths
                    .get(&pid)
                    .unwrap_or_else(|| panic!("{name}: unexpected PID {pid}"))
                    .as_path()
            },
        );
        assert_eq!(selected, case.selected, "{name}");
        let mut expected_log = String::new();
        if !gpus.is_empty() && case.query.is_some() {
            expected_log.push_str(NVIDIA_LOG);
            if case
                .query
                .as_ref()
                .is_some_and(|q| q.exit_code == 0 && !q.output.is_empty())
                && case.ss.is_some()
            {
                expected_log.push_str(SS_LOG);
            }
        }
        for pid in &case.rust_owners {
            expected_log.push_str(&format!("stat\n-c\n%U %u\n/proc/{pid}\n"));
        }
        let log = dir.join("commands");
        if expected_log.is_empty() {
            assert!(!log.exists(), "{name}");
        } else {
            assert_eq!(fs::read_to_string(&log).unwrap(), expected_log, "{name}");
        }
        let observed = source.map(|source| &source[name]);
        if let Some(error) = &case.source_error
            && let Some(observed) = observed
        {
            assert_eq!(observed["probe_error"], *error, "{name}");
        }
        match case.rust_error.as_deref() {
            Some("text") => {
                let Some(InventoryAcquisitionError::Batch(UnmanagedBatchError::Metadata {
                    pid,
                    source:
                        ProcessMetadataError::CmdlineText(CmdlineTextError::UnsupportedUtf8(error)),
                })) = result.err()
                else {
                    panic!("{name}: expected text error");
                };
                assert_eq!(Some(pid), case.error_pid, "{name}");
                assert_eq!(error.into_bytes(), case.error_bytes.unwrap(), "{name}");
                if let Some(observed) = observed {
                    let full: Vec<u8> = serde_json::from_value(observed["full"].clone()).unwrap();
                    assert!(std::str::from_utf8(&full).is_err(), "{name}");
                }
            }
            Some("limit") => {
                assert_eq!(
                    result.err(),
                    Some(InventoryAcquisitionError::Batch(
                        UnmanagedBatchError::Metadata {
                            pid: case.error_pid.unwrap(),
                            source: ProcessMetadataError::CmdlineRead(CmdlineReadError::InputLimit),
                        }
                    )),
                    "{name}"
                );
                if let Some(observed) = observed {
                    let full: Vec<u8> = serde_json::from_value(observed["full"].clone()).unwrap();
                    assert_eq!(
                        serde_json::from_slice::<Value>(&full).unwrap()[1]["cmdline"],
                        "x"
                    );
                }
            }
            Some("ss") => assert_eq!(
                result.err(),
                Some(InventoryAcquisitionError::ListeningPorts(
                    ListeningPortsError::Parse(PortParseError {
                        line: 1,
                        kind: PortErrorKind::InvalidOctal
                    })
                )),
                "{name}"
            ),
            Some("parse") => assert_eq!(
                result.err(),
                Some(InventoryAcquisitionError::Batch(
                    UnmanagedBatchError::Parse(UnmanagedParseError {
                        line: 2,
                        field: UnmanagedField::Pid,
                        kind: UnmanagedErrorKind::InvalidNumber
                    })
                )),
                "{name}"
            ),
            Some("port") => assert_eq!(
                result.expect(name).parse().unwrap_err(),
                UnmanagedParseError {
                    line: 2,
                    field: UnmanagedField::CommandPort,
                    kind: UnmanagedErrorKind::InvalidNumber
                },
                "{name}"
            ),
            None => {
                let batch = result.expect(name);
                let rows = batch.parse().expect(name);
                let full = serde_json::to_vec(&rows).unwrap();
                assert_eq!(
                    serde_json::from_slice::<Value>(&full).unwrap(),
                    case.rows.unwrap(),
                    "{name}"
                );
                if let Some(observed) = observed {
                    let individual: Vec<Vec<u8>> =
                        serde_json::from_value(observed["rows"].clone()).unwrap();
                    assert_eq!(individual.len(), rows.len(), "{name}");
                    for (row, actual) in rows.iter().zip(individual) {
                        assert_eq!(serde_json::to_vec(row).unwrap(), actual, "{name}");
                    }
                    if case.alias {
                        assert!(observed["full"].is_null(), "{name}");
                        assert_eq!(
                            observed["full_error"],
                            "JSON stringify error: serialize() detected circular reference",
                            "{name}"
                        );
                    } else {
                        assert!(observed["full_error"].is_null(), "{name}");
                        let actual: Vec<u8> =
                            serde_json::from_value(observed["full"].clone()).unwrap();
                        assert_eq!(full, actual, "{name}");
                    }
                }
            }
            Some(error) => panic!("Unknown error {error}"),
        }
    }
}

#[test]
fn acquisition_fixture_samples() {
    let _lock = super::GPU_FIXTURE_LOCK.lock().unwrap();
    let fixture = FixtureDir::new("samples");
    check_samples(&fixture.0, None);
}

#[test]
fn acquisition_propagates_capture_and_path_errors() {
    let _lock = super::GPU_FIXTURE_LOCK.lock().unwrap();
    let fixture = FixtureDir::new("errors");
    let dir = &fixture.0;
    for command in ["nvidia-smi", "ss", "stat"] {
        fake(dir, command);
    }
    command_result(dir, "nvidia-smi", b"1,first,1,A\n2,second,2,A", 0);
    command_result(dir, "ss", b"", 0);
    command_result(dir, "owner-1", b"root 0", 0);
    command_result(dir, "owner-2", b"bad\xff 1", 0);
    let nvidia = dir.join("nvidia-smi");
    let ss = dir.join("ss");
    let stat = dir.join("stat");
    let cmdline = dir.join("cmdline");
    let relative = Path::new("relative");
    let gpus = [Some(("A", 0))];
    let mut selected = Vec::new();
    let result = acquire_unmanaged_inventory(&nvidia, &ss, &stat, &gpus, &[], |pid| {
        selected.push(pid);
        &cmdline
    });
    assert_eq!(selected, [1, 2]);
    assert_eq!(
        result.err(),
        Some(InventoryAcquisitionError::Batch(
            UnmanagedBatchError::Owner {
                pid: 2,
                source: GpuCaptureError::InvalidUtf8,
            }
        ))
    );
    let result = acquire_unmanaged_inventory(&nvidia, &ss, &stat, &gpus, &[], |pid| {
        assert_eq!(pid, 1);
        relative
    });
    assert_eq!(
        result.err(),
        Some(InventoryAcquisitionError::Batch(
            UnmanagedBatchError::Metadata {
                pid: 1,
                source: ProcessMetadataError::CmdlineRead(CmdlineReadError::RelativePath),
            }
        ))
    );
    for (nvidia, ss, expected) in [
        (
            relative,
            ss.as_path(),
            InventoryAcquisitionError::Batch(UnmanagedBatchError::Capture(
                GpuCaptureError::RelativeExecutable,
            )),
        ),
        (
            nvidia.as_path(),
            relative,
            InventoryAcquisitionError::ListeningPorts(ListeningPortsError::Capture(
                GpuCaptureError::RelativeExecutable,
            )),
        ),
    ] {
        assert_eq!(
            acquire_unmanaged_inventory(nvidia, ss, &stat, &gpus, &[], |_| panic!(
                "unexpected PID"
            ))
            .err(),
            Some(expected)
        );
    }
    assert_eq!(
        acquire_unmanaged_inventory(&nvidia, &ss, relative, &gpus, &[], |pid| {
            assert_eq!(pid, 1);
            &cmdline
        })
        .err(),
        Some(InventoryAcquisitionError::Batch(
            UnmanagedBatchError::Owner {
                pid: 1,
                source: GpuCaptureError::RelativeExecutable,
            }
        ))
    );
    command_result(dir, "ss", &vec![b'x'; 65537], 0);
    assert_eq!(
        acquire_unmanaged_inventory(&nvidia, &ss, &stat, &gpus, &[], |_| panic!(
            "unexpected PID"
        ))
        .err(),
        Some(InventoryAcquisitionError::ListeningPorts(
            ListeningPortsError::Capture(GpuCaptureError::StdoutLimit)
        ))
    );
    command_result(dir, "nvidia-smi", b"\xff", 0);
    assert_eq!(
        acquire_unmanaged_inventory(&nvidia, &ss, &stat, &gpus, &[], |_| panic!(
            "unexpected PID"
        ))
        .err(),
        Some(InventoryAcquisitionError::Batch(
            UnmanagedBatchError::Capture(GpuCaptureError::InvalidUtf8)
        ))
    );
}

#[test]
#[ignore = "run_acquisition_source.py supplies actual array/row bytes from pinned private commands"]
fn acquisition_matches_pinned_source() {
    let _lock = super::GPU_FIXTURE_LOCK.lock().unwrap();
    let observed = serde_json::from_reader(io::stdin().lock()).unwrap();
    let fixture = FixtureDir::new("source");
    check_samples(&fixture.0, Some(&observed));
}
