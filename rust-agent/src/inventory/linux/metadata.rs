use std::path::Path;

use super::super::{
    cmdline::{CmdlineTextError, decode_cmdline},
    unmanaged::{OwnerOutput, ProcessMetadata},
};
use super::cmdline::{CmdlineReadError, read_cmdline};

#[derive(Debug, PartialEq, Eq)]
pub enum ProcessMetadataError {
    CmdlineRead(CmdlineReadError),
    CmdlineText(CmdlineTextError),
}

/// Build metadata for one PID from a caller-supplied absolute path in a
/// trusted, static private fixture tree and the caller's ports and owner result.
/// Reader safeguards and unsupported UTF-8 are returned to the caller.
/// Missing files and read failures retain the reader's empty-byte behavior.
pub fn read_process_metadata(
    cmdline_path: &Path,
    ports: Vec<i32>,
    owner: Option<OwnerOutput>,
) -> Result<ProcessMetadata, ProcessMetadataError> {
    let bytes = read_cmdline(cmdline_path).map_err(ProcessMetadataError::CmdlineRead)?;
    let cmdline = decode_cmdline(bytes).map_err(ProcessMetadataError::CmdlineText)?;
    Ok(ProcessMetadata {
        ports,
        cmdline,
        owner,
    })
}
