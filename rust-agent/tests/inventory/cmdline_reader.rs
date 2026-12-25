use std::{
    env, fs, io,
    os::unix::fs::{DirBuilderExt, symlink},
    path::{Path, PathBuf},
    process::Command,
};

use serde_json::{Value, json};
use witchgrid_rust_agent::inventory::linux::{CmdlineReadError, MAX_CMDLINE_BYTES, read_cmdline};

struct FixtureDir(PathBuf);

impl FixtureDir {
    fn new(name: &str) -> Self {
        let path = env::temp_dir().join(format!("witchgrid-cmdline-{}-{name}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }
}

impl Drop for FixtureDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn corpus() -> Vec<Value> {
    serde_json::from_str(include_str!("../fixtures/inventory_cmdline_cases.json")).unwrap()
}

fn check_samples(root: &Path, source: Option<&Value>) {
    let cases = corpus();
    assert!(!cases.is_empty());
    if let Some(source) = source {
        assert_eq!(source.as_object().unwrap().len(), cases.len() + 2);
    }
    for (index, case) in cases.iter().enumerate() {
        let name = case["name"].as_str().unwrap();
        let expected = source.map_or(&case["source"], |source| &source[name]);
        assert_eq!(expected, &case["source"], "extracted source case {name}");
        let path = root.join(index.to_string()).join("cmdline.bin");
        assert_eq!(json!(read_cmdline(&path).unwrap()), *expected, "{name}");
    }

    for (extra, name) in ["exact_limit", "overflow"].into_iter().enumerate() {
        let path = root
            .join((cases.len() + extra).to_string())
            .join("cmdline.bin");
        assert_eq!(fs::metadata(&path).unwrap().len(), (65_536 + extra) as u64);
        // Both inputs produce these bytes in unbounded Hemlock. The overflow
        // case deliberately returns a typed Rust safeguard error instead.
        let expected = json!([97, 255]);
        if let Some(source) = source {
            assert_eq!(source[name], expected, "extracted source case {name}");
        }
        if extra == 0 {
            assert_eq!(json!(read_cmdline(&path).unwrap()), expected, "{name}");
        } else {
            assert_eq!(read_cmdline(&path), Err(CmdlineReadError::InputLimit));
        }
    }
}

#[test]
fn reader_samples_and_limits() {
    let fixture = FixtureDir::new("samples");
    let cases = corpus();
    for (index, case) in cases.iter().enumerate() {
        let dir = fixture.0.join(index.to_string());
        fs::create_dir(&dir).unwrap();
        let path = dir.join("cmdline.bin");
        if case["directory"] == true {
            fs::create_dir(&path).unwrap();
        } else if let Some(input) =
            serde_json::from_value::<Option<Vec<u8>>>(case["input"].clone()).unwrap()
        {
            fs::write(&path, input).unwrap();
        }
    }
    assert_eq!(MAX_CMDLINE_BYTES, 65_536);
    let mut input = vec![b' '; MAX_CMDLINE_BYTES - 3];
    input.extend_from_slice(b"a\xff\0");
    for extra in 0..=1 {
        let dir = fixture.0.join((cases.len() + extra).to_string());
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("cmdline.bin"), &input).unwrap();
        input.push(b'x');
    }
    check_samples(&fixture.0, None);
}

#[test]
fn reader_rejects_unsupported_paths() {
    let fixture = FixtureDir::new("paths");
    assert_eq!(
        read_cmdline(Path::new("cmdline.bin")),
        Err(CmdlineReadError::RelativePath)
    );
    let regular = fixture.0.join("regular");
    fs::write(&regular, b"argv\0").unwrap();
    let link = fixture.0.join("link");
    symlink(&regular, &link).unwrap();
    assert_eq!(
        read_cmdline(&link),
        Err(CmdlineReadError::UnsupportedFileType)
    );
    let fifo = fixture.0.join("fifo");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(
        read_cmdline(&fifo),
        Err(CmdlineReadError::UnsupportedFileType)
    );
}

#[test]
#[ignore = "run_cmdline_source.py supplies actual source outputs and private fixture directories"]
fn reader_samples_match_pinned_source() {
    let observed = serde_json::from_reader(io::stdin().lock()).unwrap();
    check_samples(&env::current_dir().unwrap(), Some(&observed));
}
