pub mod capabilities;
pub mod catalog;
pub mod command;
pub mod engine_install;
pub mod inventory;
pub mod macos;
#[cfg(test)]
mod test_exe;

/// The crate's real version (C30 reversed, issue #72): the one source for
/// every version this crate reports (`--version` of both binaries, the
/// registration's `agent_version`, the startup log).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// `agent_version` as the agent reports it at `/register`:
/// `witchgrid-rust-agent/<VERSION>`. The name prefix keeps a Rust build from
/// reading as the Hemlock release of the same number (there was a v0.1.0).
pub fn agent_version() -> String {
    format!("{}/{VERSION}", env!("CARGO_PKG_NAME"))
}

/// `--version` output: `<binary> <VERSION>`, newline-terminated.
pub fn version_line(binary: &str) -> String {
    format!("{binary} {VERSION}\n")
}

/// Whether argv asks for `--version` (exactly one argument, `--version`).
pub fn wants_version<S: AsRef<std::ffi::OsStr>>(args: &[S]) -> bool {
    args.len() == 2 && args[1].as_ref() == "--version"
}

#[cfg(test)]
mod version_tests {
    use super::*;

    #[test]
    fn every_reported_version_is_the_crate_version() {
        assert_eq!(VERSION, env!("CARGO_PKG_VERSION"));
        assert_eq!(
            agent_version(),
            format!("witchgrid-rust-agent/{}", env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(
            version_line("witchgrid-inspect"),
            format!("witchgrid-inspect {}\n", env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn only_a_lone_version_flag_asks_for_the_version() {
        assert!(wants_version(&["bin", "--version"]));
        assert!(!wants_version(&["bin"]));
        assert!(!wants_version(&["bin", "--version", "x"]));
        assert!(!wants_version(&["bin", "model.gguf"]));
        assert!(!wants_version(&["bin", "-V"]));
    }
}
