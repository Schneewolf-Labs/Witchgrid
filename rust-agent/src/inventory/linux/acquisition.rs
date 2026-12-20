use std::{borrow::Cow, path::Path};

use crate::inventory::{
    cmdline::{CmdlineTextError, decode_cmdline},
    unmanaged::ProcessMetadata,
};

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
    cmdline_for: impl FnMut(i32) -> &'fixture Path,
) -> Result<UnmanagedBatch<'a>, InventoryAcquisitionError> {
    acquire_with_paths(nvidia, ss, stat, gpus, known_pids, cmdline_for)
}

/// Fixture-only variant with a caller-supplied absolute synthetic procfs root.
/// Trust the root and intermediate directories, including any links. Resolve
/// only selected PIDs, using their converted signed decimal representation.
/// The existing reader handles missing entries and rejects relative paths and
/// final symlinks. All three executables must still be private fakes.
pub fn acquire_unmanaged_inventory_from_proc_root<'a>(
    nvidia: &Path,
    ss: &Path,
    stat: &Path,
    gpus: &'a [Option<(&'a str, i32)>],
    known_pids: &'a [i32],
    proc_root: &Path,
) -> Result<UnmanagedBatch<'a>, InventoryAcquisitionError> {
    acquire_with_paths(nvidia, ss, stat, gpus, known_pids, |pid| {
        proc_root.join(pid.to_string()).join("cmdline")
    })
}

/// Production acquisition: the same query, `ss` and per-PID cmdline/owner
/// steps, against the native procfs root. Only the NVIDIA capture and the
/// query parse can fail the batch (the caller reports no unmanaged
/// processes then). Every per-PID failure degrades just that field, as
/// v0.9.7 does where it does not throw: `ss` failures give no ports, an
/// unreadable or over-limit cmdline is empty, a failed owner query gives no
/// owner. A cmdline that is not UTF-8 is decoded lossily (v0.9.7 emits
/// invalid JSON). Each degradation is appended to `degraded`.
pub fn acquire_unmanaged_inventory_degraded<'a>(
    nvidia: &Path,
    ss: &Path,
    stat: &Path,
    gpus: &'a [Option<(&'a str, i32)>],
    known_pids: &'a [i32],
    proc_root: &Path,
    degraded: &mut Vec<String>,
) -> Result<UnmanagedBatch<'a>, InventoryAcquisitionError> {
    let output = capture_unmanaged_query(nvidia, gpus)
        .map_err(|source| InventoryAcquisitionError::Batch(UnmanagedBatchError::Capture(source)))?;
    let mut ports = if output
        .as_ref()
        .is_some_and(|(_, stdout)| !stdout.is_empty())
    {
        run_listening_ports(ss).unwrap_or_else(|error| {
            degraded.push(format!("listening ports: {error:?}"));
            Default::default()
        })
    } else {
        Default::default()
    };
    acquire_batch(
        gpus,
        known_pids,
        output.map(|(status, stdout)| (status, Cow::Owned(stdout))),
        |pid| {
            let path = proc_root.join(pid.to_string()).join("cmdline");
            let pid_ports = ports.remove(&pid.to_string()).unwrap_or_default();
            let cmdline = match super::read_cmdline(&path) {
                Ok(bytes) => match decode_cmdline(bytes) {
                    Ok(text) => text,
                    Err(CmdlineTextError::UnsupportedUtf8(error)) => {
                        degraded.push(format!("pid {pid}: cmdline is not UTF-8"));
                        String::from_utf8_lossy(error.as_bytes()).into_owned()
                    }
                },
                Err(error) => {
                    degraded.push(format!("pid {pid}: cmdline {error:?}"));
                    String::new()
                }
            };
            let owner = run_owner_query(stat, pid).unwrap_or_else(|error| {
                degraded.push(format!("pid {pid}: owner {error:?}"));
                None
            });
            Ok(ProcessMetadata {
                ports: pid_ports,
                cmdline,
                owner,
            })
        },
    )
    .map_err(InventoryAcquisitionError::Batch)
}

fn acquire_with_paths<'a, P: AsRef<Path>>(
    nvidia: &Path,
    ss: &Path,
    stat: &Path,
    gpus: &'a [Option<(&'a str, i32)>],
    known_pids: &'a [i32],
    mut cmdline_for: impl FnMut(i32) -> P,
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
                path.as_ref(),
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
