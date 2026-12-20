//! `witchgrid-inspect <path-to-model.gguf>`: v0.9.7 `cp/inspect.hml`.

use std::io::Write;
use witchgrid_rust_agent::catalog::inspect;

fn main() {
    let args: Vec<_> = std::env::args_os().collect();
    let outcome = inspect::run(&args);
    // Like the release, stdout is complete before the exception is reported.
    let _ = std::io::stdout().lock().write_all(&outcome.stdout);
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().lock().write_all(&outcome.stderr);
    std::process::exit(outcome.status);
}
