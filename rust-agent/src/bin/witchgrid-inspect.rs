//! `witchgrid-inspect <path-to-model.gguf>`: v0.9.7 `cp/inspect.hml`.
//! `witchgrid-inspect --version` prints `witchgrid-inspect <crate version>`
//! (Rust only; the release reads `--version` as a path and fails).

use std::io::Write;
use witchgrid_rust_agent::catalog::inspect;

fn main() {
    let args: Vec<_> = std::env::args_os().collect();
    if witchgrid_rust_agent::wants_version(&args) {
        print!(
            "{}",
            witchgrid_rust_agent::version_line("witchgrid-inspect")
        );
        return;
    }
    let outcome = inspect::run(&args);
    // Like the release, stdout is complete before the exception is reported.
    let _ = std::io::stdout().lock().write_all(&outcome.stdout);
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().lock().write_all(&outcome.stderr);
    std::process::exit(outcome.status);
}
