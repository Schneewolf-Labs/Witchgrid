use std::{collections::HashMap, path::Path};

use super::{GpuCaptureError, ProcessMetadataError, read_process_metadata};
use crate::inventory::{
    nvidia::NvidiaOutput,
    unmanaged::{
        OwnerOutput, ProcessMetadata, UnmanagedParseError, UnmanagedProc, parse_unmanaged_procs,
    },
};

/// Caller-supplied metadata for one PID in a trusted static private fixture tree.
pub struct ProcessMetadataInput<'a> {
    pub cmdline_path: &'a Path,
    pub ports: Vec<i32>,
    pub owner: Option<OwnerOutput>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum UnmanagedBatchError {
    Capture(GpuCaptureError),
    Parse(UnmanagedParseError),
    Metadata {
        pid: i32,
        source: ProcessMetadataError,
    },
}

/// Own the fixed per-PID snapshot so parsed rows can borrow its text.
pub struct UnmanagedBatch<'a> {
    gpus: &'a [Option<(&'a str, i32)>],
    known_pids: &'a [i32],
    output: Option<NvidiaOutput<'a>>,
    metadata: HashMap<i32, ProcessMetadata>,
}

impl UnmanagedBatch<'_> {
    /// Compose complete rows from the supplied query and acquired snapshot.
    /// Metadata-dependent command-port conversion errors remain parse errors.
    pub fn parse(&self) -> Result<Vec<UnmanagedProc<'_>>, UnmanagedParseError> {
        parse_unmanaged_procs(self.gpus, self.known_pids, self.output(), &self.metadata)
    }

    fn output(&self) -> Option<NvidiaOutput<'_>> {
        self.output.as_ref().map(|output| NvidiaOutput {
            exit_code: output.exit_code,
            stdout: output.stdout,
        })
    }
}

/// Fixture-only composition. Validate the supplied query with the existing
/// parser before reading metadata, then read each selected PID once, in first
/// row order. Missing metadata uses the parser's existing empty defaults.
/// Any supplied capture error or metadata reader/text error is returned intact.
/// This two-stage fixture API leaves collection error disposition to the caller.
pub fn read_unmanaged_batch<'a, 'fixture>(
    gpus: &'a [Option<(&'a str, i32)>],
    known_pids: &'a [i32],
    output: Result<Option<NvidiaOutput<'a>>, GpuCaptureError>,
    mut metadata_for: impl FnMut(i32) -> Option<ProcessMetadataInput<'fixture>>,
) -> Result<UnmanagedBatch<'a>, UnmanagedBatchError> {
    let mut batch = UnmanagedBatch {
        gpus,
        known_pids,
        output: output.map_err(UnmanagedBatchError::Capture)?,
        metadata: HashMap::new(),
    };
    let empty = HashMap::new();
    let rows = parse_unmanaged_procs(gpus, known_pids, batch.output(), &empty)
        .map_err(UnmanagedBatchError::Parse)?;
    let mut metadata = HashMap::new();
    for row in rows {
        if let std::collections::hash_map::Entry::Vacant(entry) = metadata.entry(row.pid) {
            let value = match metadata_for(row.pid) {
                Some(input) => read_process_metadata(input.cmdline_path, input.ports, input.owner)
                    .map_err(|source| UnmanagedBatchError::Metadata {
                        pid: row.pid,
                        source,
                    })?,
                None => ProcessMetadata::default(),
            };
            entry.insert(value);
        }
    }
    batch.metadata = metadata;
    Ok(batch)
}
