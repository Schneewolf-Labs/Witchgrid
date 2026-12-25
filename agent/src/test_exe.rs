//! Test-only helper for fake executables (shared by the lib, bin and
//! integration-test crates via `mod`/`#[path]`).
//!
//! Writing a script with `fs::write` and then executing it races with every
//! other test thread that spawns a child: `fork`/`posix_spawn` duplicates the
//! writable descriptor, and the child keeps it until its own `exec` (O_CLOEXEC
//! only closes it there). An `execve` of the script in that window fails with
//! ETXTBSY, which production code reports as "command absent". Renaming does
//! not help because the leaked descriptor refers to the same inode.
//!
//! So the test process never opens the target for writing: a short-lived
//! `/bin/sh` child writes a fresh temporary inode, makes it executable and
//! renames it over `path`. Only that child (which never forks a sibling of the
//! test threads) ever holds a writable descriptor, and it has exited before
//! this function returns.

use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

const WRITE_SCRIPT: &str =
    r#"umask 077 && tmp="$1.wg-tmp.$$" && cat > "$tmp" && chmod 700 "$tmp" && mv -f "$tmp" "$1""#;

/// Create or replace `path` as a mode-0700 executable holding `contents`.
pub fn write_executable(path: impl AsRef<Path>, contents: impl AsRef<[u8]>) {
    let path = path.as_ref();
    let mut child = Command::new("/bin/sh")
        .args(["-c", WRITE_SCRIPT, "write_executable"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .expect("spawn /bin/sh to write a fake executable");
    let mut stdin = child.stdin.take().expect("piped stdin");
    stdin
        .write_all(contents.as_ref())
        .expect("write fake executable");
    drop(stdin);
    let status = child.wait().expect("wait for the fake executable writer");
    assert!(
        status.success(),
        "writing {} failed: {status}",
        path.display()
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn writes_replaces_and_runs_without_leaving_temporaries() {
        let dir = std::env::temp_dir().join(format!("wg-test-exe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("tool with space");
        for word in ["first", "second"] {
            write_executable(&path, format!("#!/bin/sh\necho {word}\n"));
            let out = Command::new(&path).output().unwrap();
            assert_eq!(String::from_utf8(out.stdout).unwrap(), format!("{word}\n"));
        }
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
