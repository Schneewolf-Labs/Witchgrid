//! Both binaries report this crate's version (C30 reversed, issue #72):
//! `--version` and the agent's startup log. The registration's
//! `agent_version` is asserted in supervisor_tests.rs.

use std::process::Command;

fn version(bin: &str, name: &str) {
    let out = Command::new(bin)
        .arg("--version")
        .env_clear()
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{name}");
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        format!("{name} {}\n", env!("CARGO_PKG_VERSION"))
    );
    assert!(out.stderr.is_empty(), "{name}");
}

#[test]
fn agent_version_flag_prints_name_and_crate_version_and_exits_zero() {
    version(
        env!("CARGO_BIN_EXE_witchgrid-rust-agent"),
        "witchgrid-rust-agent",
    );
}

#[test]
fn inspect_version_flag_prints_name_and_crate_version_and_exits_zero() {
    version(env!("CARGO_BIN_EXE_witchgrid-inspect"), "witchgrid-inspect");
}

#[test]
fn inspect_without_the_lone_flag_still_reads_a_path() {
    // `--version` plus another argument takes the v0.9.7 path: argv[1] is
    // the model path, which fails to stat before anything is printed.
    let out = Command::new(env!("CARGO_BIN_EXE_witchgrid-inspect"))
        .args(["--version", "extra"])
        .env_clear()
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty(), "{out:?}");
    assert_eq!(
        String::from_utf8(out.stderr).unwrap(),
        "Uncaught exception: Failed to stat '--version': No such file or directory\n"
    );
}

#[test]
fn agent_startup_log_names_the_crate_version() {
    // The version line comes before config validation, so an empty
    // environment logs it and then exits on the missing variable.
    let out = Command::new(env!("CARGO_BIN_EXE_witchgrid-rust-agent"))
        .env_clear()
        .output()
        .unwrap();
    assert_ne!(out.status.code(), Some(0));
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(
        stderr.lines().next(),
        Some(
            format!(
                "[agent] witchgrid agent witchgrid-rust-agent/{}",
                env!("CARGO_PKG_VERSION")
            )
            .as_str()
        ),
        "{stderr}"
    );
}
