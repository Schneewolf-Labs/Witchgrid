//! The CP binary reports this crate's version (C30 reversed, issue #72):
//! `--version` and the startup log. The HTTP surfaces (`/healthz`,
//! `/api/config`, MCP `serverInfo`, `witchgrid_build_info`) are asserted in
//! cp_integration.rs.

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_witchgrid-cp");

#[test]
fn version_flag_prints_name_and_crate_version_and_exits_zero() {
    let out = Command::new(BIN)
        .arg("--version")
        .env_clear()
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        format!("witchgrid-cp {}\n", env!("CARGO_PKG_VERSION"))
    );
    assert!(out.stderr.is_empty());
}

#[test]
fn startup_log_names_the_crate_version() {
    let dir = std::env::temp_dir().join(format!("witchgrid-cp-version-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut child = Command::new(BIN)
        .env_clear()
        .env("WITCHGRID_DATA_DIR", &dir)
        .env("WITCHGRID_CP_HOST", "127.0.0.1")
        .env("WITCHGRID_CP_PORT", "0")
        .current_dir(&dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let want = format!(
        "[cp] witchgrid control plane {} (rust)",
        env!("CARGO_PKG_VERSION")
    );
    let mut seen = Vec::new();
    for line in BufReader::new(child.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        let done = line == want || line.starts_with("[http] listening");
        seen.push(line);
        if done {
            break;
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(seen.contains(&want), "{seen:?}");
}

#[test]
fn workspace_version_is_single_source_of_truth() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let workspace_toml = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
    let expected_line = format!("version = \"{}\"", env!("CARGO_PKG_VERSION"));
    assert!(
        workspace_toml.contains("[workspace.package]") && workspace_toml.contains(&expected_line),
        "root Cargo.toml must define [workspace.package] {expected_line}"
    );
    for member in ["agent/Cargo.toml", "cp/Cargo.toml"] {
        let toml = std::fs::read_to_string(root.join(member)).unwrap();
        assert!(
            toml.contains("version.workspace = true"),
            "{member} must inherit version from workspace"
        );
    }
    let dash_js = std::fs::read_to_string(root.join("dashboard/dashboard.js")).unwrap();
    assert!(
        dash_js.contains("fetch('/healthz')") && dash_js.contains("fetch('/api/config')"),
        "dashboard.js must fetch version dynamically from backend"
    );
    for page in [
        "index.html",
        "catalog.html",
        "profiles.html",
        "bench.html",
        "deploy.html",
        "settings.html",
        "transfers.html",
    ] {
        let html = std::fs::read_to_string(root.join("dashboard").join(page)).unwrap();
        assert!(
            html.contains("id=\"wg-version\""),
            "{page} missing #wg-version"
        );
        assert!(
            html.contains("id=\"wg-footer-info\""),
            "{page} missing #wg-footer-info"
        );
    }
}
