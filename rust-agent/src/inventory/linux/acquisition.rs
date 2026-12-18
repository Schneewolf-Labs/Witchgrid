use std::{borrow::Cow, path::Path};

use super::{
    ListeningPortsError, UnmanagedBatch, UnmanagedBatchError, nvidia::capture_unmanaged_query,
    read_process_metadata, run_listening_ports, run_owner_query, unmanaged_batch::acquire_batch,
};

#[derive(Debug, PartialEq, Eq)]
pub enum InventoryAcquisitionError {
    ListeningPorts(ListeningPortsError),
    Batch(UnmanagedBatchError),
}

/// Fixture-only acquisition using trusted absolute fake executables and a
/// caller-supplied private cmdline path for each selected PID. Run NVIDIA first,
/// then ss only for a successful nonempty query. Validate the whole query before
/// acquiring one cmdline and owner result per selected PID in first-row order.
/// The returned batch performs metadata-dependent parsing separately.
pub fn acquire_unmanaged_inventory<'a, 'fixture>(
    nvidia: &Path,
    ss: &Path,
    stat: &Path,
    gpus: &'a [Option<(&'a str, i32)>],
    known_pids: &'a [i32],
    mut cmdline_for: impl FnMut(i32) -> &'fixture Path,
) -> Result<UnmanagedBatch<'a>, InventoryAcquisitionError> {
    let output = capture_unmanaged_query(nvidia, gpus)
        .map_err(|source| InventoryAcquisitionError::Batch(UnmanagedBatchError::Capture(source)))?;
    let mut ports = if output
        .as_ref()
        .is_some_and(|(_, stdout)| !stdout.is_empty())
    {
        run_listening_ports(ss).map_err(InventoryAcquisitionError::ListeningPorts)?
    } else {
        Default::default()
    };
    acquire_batch(
        gpus,
        known_pids,
        output.map(|(status, stdout)| (status, Cow::Owned(stdout))),
        |pid| {
            let path = cmdline_for(pid);
            let mut metadata = read_process_metadata(
                path,
                ports.remove(&pid.to_string()).unwrap_or_default(),
                None,
            )
            .map_err(|source| UnmanagedBatchError::Metadata { pid, source })?;
            metadata.owner = run_owner_query(stat, pid)
                .map_err(|source| UnmanagedBatchError::Owner { pid, source })?;
            Ok(metadata)
        },
    )
    .map_err(InventoryAcquisitionError::Batch)
}
