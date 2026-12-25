use std::{
    fs::{self, File},
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

use super::super::cmdline::parse_cmdline;

pub const MAX_CMDLINE_BYTES: usize = 64 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub enum CmdlineReadError {
    RelativePath,
    UnsupportedFileType,
    InputLimit,
}

/// Read a caller-supplied, trusted, static private fixture at an absolute path.
/// Open/read failures yield empty bytes as in v0.9.7; directories also yield
/// empty bytes. Reject other nonregular entries (including final symlinks) and
/// input above 64 KiB. These are prototype safeguards for fixture reads.
pub fn read_cmdline(path: &Path) -> Result<Vec<u8>, CmdlineReadError> {
    if !path.is_absolute() {
        return Err(CmdlineReadError::RelativePath);
    }
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return Ok(Vec::new());
    };
    if !metadata.is_file() && !metadata.is_dir() {
        return Err(CmdlineReadError::UnsupportedFileType);
    }
    let Ok(file) = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    else {
        return Ok(Vec::new());
    };
    let Ok(metadata) = file.metadata() else {
        return Ok(Vec::new());
    };
    if !metadata.is_file() && !metadata.is_dir() {
        return Err(CmdlineReadError::UnsupportedFileType);
    }
    read_bytes(file)
}

fn read_bytes(reader: impl Read) -> Result<Vec<u8>, CmdlineReadError> {
    let mut input = Vec::new();
    if reader
        .take(MAX_CMDLINE_BYTES as u64 + 1)
        .read_to_end(&mut input)
        .is_err()
    {
        return Ok(Vec::new());
    }
    if input.len() > MAX_CMDLINE_BYTES {
        return Err(CmdlineReadError::InputLimit);
    }
    Ok(parse_cmdline(Some(&input)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    #[test]
    fn read_failure_discards_partial_input() {
        let reader = b"complete\0".as_slice().chain(FailingRead);
        assert_eq!(read_bytes(reader), Ok(Vec::new()));
    }

    struct FailingRead;

    impl Read for FailingRead {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("injected read failure"))
        }
    }
}
