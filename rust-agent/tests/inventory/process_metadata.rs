use std::{
    collections::HashMap,
    env, fs, io,
    os::unix::fs::{DirBuilderExt, symlink},
    path::{Path, PathBuf},
};

use serde::Deserialize;
use serde_json::{Value, json};
use witchgrid_rust_agent::inventory::{
    cmdline::CmdlineTextError,
    linux::{CmdlineReadError, MAX_CMDLINE_BYTES, ProcessMetadataError, read_process_metadata},
    nvidia::NvidiaOutput,
    unmanaged::{OwnerOutput, parse_unmanaged_procs},
};

struct FixtureDir(PathBuf);

impl FixtureDir {
    fn new(name: &str) -> Self {
        let path =
            env::temp_dir().join(format!("witchgrid-metadata-{}-{name}", std::process::id()));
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
struct Case {
    name: String,
    input: Option<Vec<u8>>,
    #[serde(default)]
    directory: bool,
    #[serde(default)]
    leading_spaces: usize,
    #[serde(default)]
    overflow: bool,
    #[serde(default)]
    unsupported_utf8: bool,
    cmdline: Vec<u8>,
    ports: Vec<i32>,
    owner: Option<OwnerOutput>,
    expected_ports: Vec<i32>,
    expected_owner_name: String,
    expected_owner_uid: i32,
}

fn corpus() -> Vec<Case> {
    serde_json::from_str(include_str!(
        "../fixtures/inventory_process_metadata_cases.json"
    ))
    .unwrap()
}

fn check_samples(root: &Path, source: Option<&Value>) {
    let cases = corpus();
    assert!(!cases.is_empty());
    if let Some(source) = source {
        assert_eq!(source.as_object().unwrap().len(), cases.len());
    }
    for (index, case) in cases.into_iter().enumerate() {
        let name = &case.name;
        let path = root.join(index.to_string()).join("cmdline.bin");
        // The oracle creates the files. The ignored test reads those exact
        // files, while the ordinary test creates the same corpus itself.
        if let Some(input) = &case.input {
            let size = case.leading_spaces + input.len();
            assert_eq!(fs::metadata(&path).unwrap().len(), size as u64, "{name}");
            assert_eq!(size > MAX_CMDLINE_BYTES, case.overflow, "{name}");
        }
        let source_row = source.map(|source| {
            let observed = &source[name];
            assert_eq!(observed["cmdline"], json!(case.cmdline), "{name}");
            serde_json::from_value::<Vec<u8>>(observed["row"].clone()).unwrap()
        });

        let expected_owner = case
            .owner
            .as_ref()
            .map(|owner| (owner.exit_code, owner.output.clone()));
        let result = read_process_metadata(&path, case.ports.clone(), case.owner);
        if case.overflow {
            assert_eq!(
                result.unwrap_err(),
                ProcessMetadataError::CmdlineRead(CmdlineReadError::InputLimit),
                "{name}"
            );
            if let Some(row) = source_row {
                assert!(std::str::from_utf8(&row).is_ok(), "{name}");
            }
            continue;
        }
        if case.unsupported_utf8 {
            let ProcessMetadataError::CmdlineText(CmdlineTextError::UnsupportedUtf8(error)) =
                result.expect_err(name)
            else {
                panic!("Expected unsupported UTF-8: {name}");
            };
            assert_eq!(error.into_bytes(), case.cmdline, "{name}");
            if let Some(row) = source_row {
                assert!(std::str::from_utf8(&row).is_err(), "{name}");
            }
            continue;
        }

        let metadata = result.expect(name);
        assert_eq!(metadata.cmdline.as_bytes(), case.cmdline, "{name}");
        assert_eq!(metadata.ports, case.ports, "{name}");
        assert_eq!(
            metadata
                .owner
                .as_ref()
                .map(|owner| (owner.exit_code, owner.output.clone())),
            expected_owner,
            "{name}"
        );
        let metadata = HashMap::from([(42, metadata)]);
        let rows = parse_unmanaged_procs(
            &[Some(("GPU-test", 2))],
            &[],
            Some(NvidiaOutput {
                exit_code: 0,
                stdout: "42, server, 128, GPU-test",
            }),
            &metadata,
        )
        .expect(name);
        assert_eq!(rows.len(), 1, "{name}");
        let serialized = serde_json::to_vec(&rows[0]).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&serialized).unwrap(),
            json!({
                "pid": 42, "process_name": "server", "vram_mb": 128, "gpu_index": 2,
                "owner_name": case.expected_owner_name, "owner_uid": case.expected_owner_uid,
                "ports": case.expected_ports, "cmdline": metadata[&42].cmdline,
            }),
            "{name}"
        );
        if let Some(row) = source_row {
            assert_eq!(serialized, row, "{name}");
        }
    }
}

#[test]
fn metadata_file_samples() {
    let fixture = FixtureDir::new("samples");
    for (index, case) in corpus().into_iter().enumerate() {
        let dir = fixture.0.join(index.to_string());
        fs::create_dir(&dir).unwrap();
        let path = dir.join("cmdline.bin");
        if case.directory {
            fs::create_dir(&path).unwrap();
        } else if let Some(input) = case.input {
            let mut bytes = vec![b' '; case.leading_spaces];
            bytes.extend(input);
            fs::write(&path, bytes).unwrap();
        }
    }
    check_samples(&fixture.0, None);
}

#[test]
fn metadata_propagates_path_errors() {
    let fixture = FixtureDir::new("paths");
    assert_eq!(
        read_process_metadata(Path::new("cmdline.bin"), vec![9000], None).unwrap_err(),
        ProcessMetadataError::CmdlineRead(CmdlineReadError::RelativePath)
    );
    let regular = fixture.0.join("regular");
    fs::write(&regular, b"server\0").unwrap();
    let link = fixture.0.join("link");
    symlink(&regular, &link).unwrap();
    assert_eq!(
        read_process_metadata(&link, vec![9000], None).unwrap_err(),
        ProcessMetadataError::CmdlineRead(CmdlineReadError::UnsupportedFileType)
    );
}

#[test]
#[ignore = "run_process_metadata_source.py supplies actual row bytes and private command-line files"]
fn metadata_files_match_pinned_source() {
    let observed = serde_json::from_reader(io::stdin().lock()).unwrap();
    check_samples(&env::current_dir().unwrap(), Some(&observed));
}
