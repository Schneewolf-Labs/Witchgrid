use std::{
    collections::HashMap,
    env, fs, io,
    os::unix::fs::{DirBuilderExt, symlink},
    path::{Path, PathBuf},
};

use serde::Deserialize;
use serde_json::Value;
use witchgrid_rust_agent::inventory::{
    cmdline::CmdlineTextError,
    linux::{
        CmdlineReadError, GpuCaptureError, ProcessMetadataError, ProcessMetadataInput,
        UnmanagedBatchError, read_unmanaged_batch,
    },
    nvidia::NvidiaOutput,
    unmanaged::{OwnerOutput, UnmanagedErrorKind, UnmanagedField},
};

struct FixtureDir(PathBuf);

impl FixtureDir {
    fn new(name: &str) -> Self {
        let path = env::temp_dir().join(format!("witchgrid-batch-{}-{name}", std::process::id()));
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
struct Query {
    exit_code: i32,
    output: String,
}

#[derive(Deserialize)]
struct Metadata {
    input: Option<Vec<u8>>,
    ports: Option<Vec<i32>>,
    owner: Option<OwnerOutput>,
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
    query: Option<Query>,
    metadata: HashMap<i32, Metadata>,
    selected: Vec<i32>,
    rows: Option<Value>,
    #[serde(default)]
    alias: bool,
    rust_error: Option<String>,
    error_pid: Option<i32>,
    error_bytes: Option<Vec<u8>>,
    source_error: Option<String>,
}

fn corpus() -> Vec<Case> {
    serde_json::from_str(include_str!(
        "../fixtures/inventory_unmanaged_batch_cases.json"
    ))
    .unwrap()
}

fn check_samples(root: &Path, source: Option<&Value>) {
    let cases = corpus();
    assert!(!cases.is_empty());
    if let Some(source) = source {
        assert_eq!(source.as_object().unwrap().len(), cases.len());
    }
    for (index, mut case) in cases.into_iter().enumerate() {
        let name = &case.name;
        let dir = root.join(index.to_string());
        let paths: HashMap<_, _> = case
            .metadata
            .keys()
            .map(|&pid| (pid, dir.join(format!("cmdline-{pid}"))))
            .collect();
        let gpus: Vec<_> = case
            .gpus
            .iter()
            .map(|g| Some((g.uuid.as_str(), g.index)))
            .collect();
        let query = case.query.as_ref().map(|query| NvidiaOutput {
            exit_code: query.exit_code,
            stdout: &query.output,
        });
        let mut selected = Vec::new();
        let result = read_unmanaged_batch(&gpus, &case.known_pids, Ok(query), |pid| {
            selected.push(pid);
            case.metadata.remove(&pid).map(|meta| ProcessMetadataInput {
                cmdline_path: &paths[&pid],
                ports: meta.ports.unwrap_or_default(),
                owner: meta.owner,
            })
        });
        assert_eq!(selected, case.selected, "{name}");
        let observed = source.map(|source| &source[name]);
        match case.rust_error.as_deref() {
            Some("text") => {
                let Some(UnmanagedBatchError::Metadata {
                    pid,
                    source:
                        ProcessMetadataError::CmdlineText(CmdlineTextError::UnsupportedUtf8(error)),
                }) = result.err()
                else {
                    panic!("Expected text error: {name}");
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
                    Some(UnmanagedBatchError::Metadata {
                        pid: case.error_pid.unwrap(),
                        source: ProcessMetadataError::CmdlineRead(CmdlineReadError::InputLimit),
                    }),
                    "{name}"
                );
                if let Some(observed) = observed {
                    let full: Vec<u8> = serde_json::from_value(observed["full"].clone()).unwrap();
                    assert!(serde_json::from_slice::<Value>(&full).is_ok(), "{name}");
                }
            }
            Some("parse") | Some("port") => {
                let error = if case.rust_error.as_deref() == Some("parse") {
                    let Some(UnmanagedBatchError::Parse(error)) = result.err() else {
                        panic!("Expected query parse error: {name}");
                    };
                    assert_eq!(error.field, UnmanagedField::Pid, "{name}");
                    error
                } else {
                    let batch = result.expect(name);
                    let error = batch.parse().unwrap_err();
                    assert_eq!(error.field, UnmanagedField::CommandPort, "{name}");
                    error
                };
                assert_eq!(error.line, 2, "{name}");
                assert_eq!(error.kind, UnmanagedErrorKind::InvalidNumber, "{name}");
                if let Some(observed) = observed {
                    assert_eq!(
                        observed["probe_error"],
                        case.source_error.unwrap(),
                        "{name}"
                    );
                }
            }
            None => {
                let batch = result.expect(name);
                let rows = batch.parse().expect(name);
                let serialized = serde_json::to_vec(&rows).unwrap();
                assert_eq!(
                    serde_json::from_slice::<Value>(&serialized).unwrap(),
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
                        let full: Vec<u8> =
                            serde_json::from_value(observed["full"].clone()).unwrap();
                        assert_eq!(serialized, full, "{name}");
                    }
                }
            }
            Some(other) => panic!("Unknown error {other}"),
        }
    }
}

#[test]
fn batch_fixture_samples() {
    let fixture = FixtureDir::new("samples");
    for (index, case) in corpus().into_iter().enumerate() {
        let dir = fixture.0.join(index.to_string());
        fs::create_dir(&dir).unwrap();
        for (pid, meta) in case.metadata {
            let path = dir.join(format!("cmdline-{pid}"));
            if meta.directory {
                fs::create_dir(path).unwrap();
            } else if let Some(input) = meta.input {
                let mut bytes = vec![b' '; meta.leading_spaces];
                bytes.extend(input);
                fs::write(path, bytes).unwrap();
            }
        }
    }
    check_samples(&fixture.0, None);
}

#[test]
fn batch_propagates_acquisition_errors() {
    let gpus = [Some(("A", 2))];
    let fixture = FixtureDir::new("paths");
    let regular = fixture.0.join("regular");
    fs::write(&regular, b"ok\0").unwrap();
    let link = fixture.0.join("link");
    symlink(&regular, &link).unwrap();
    for (path, source) in [
        (Path::new("relative"), CmdlineReadError::RelativePath),
        (link.as_path(), CmdlineReadError::UnsupportedFileType),
    ] {
        let result = read_unmanaged_batch(
            &gpus,
            &[42],
            Ok(Some(NvidiaOutput {
                exit_code: 0,
                stdout: "42,known,bad,A\n1,first,1,A\n2,second,2,A\n3,unread,3,A",
            })),
            |pid| {
                let cmdline_path = match pid {
                    1 => regular.as_path(),
                    2 => path,
                    _ => panic!("unexpected metadata lookup {pid}"),
                };
                Some(ProcessMetadataInput {
                    cmdline_path,
                    ports: vec![],
                    owner: None,
                })
            },
        );
        assert_eq!(
            result.err(),
            Some(UnmanagedBatchError::Metadata {
                pid: 2,
                source: ProcessMetadataError::CmdlineRead(source),
            })
        );
    }
    for error in [
        GpuCaptureError::RelativeExecutable,
        GpuCaptureError::Io,
        GpuCaptureError::Deadline,
        GpuCaptureError::StdoutLimit,
        GpuCaptureError::InvalidUtf8,
    ] {
        let result =
            read_unmanaged_batch(&gpus, &[], Err(error), |_| panic!("unexpected metadata"));
        assert_eq!(result.err(), Some(UnmanagedBatchError::Capture(error)));
    }
}

#[test]
#[ignore = "run_unmanaged_batch_source.py supplies actual array/row bytes and private files"]
fn batch_matches_pinned_source() {
    let observed = serde_json::from_reader(io::stdin().lock()).unwrap();
    check_samples(&env::current_dir().unwrap(), Some(&observed));
}
