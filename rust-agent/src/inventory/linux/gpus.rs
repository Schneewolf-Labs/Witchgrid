use std::path::Path;

use serde::Serialize;

use super::{AmdCommandOutput, NvidiaCommandOutput, run_nvidia_smi, run_rocm_smi};
use crate::inventory::{
    amd::{AmdGpu, AmdParseError},
    nvidia::{NvidiaGpu, NvidiaParseError},
};

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum Gpu<'a> {
    Nvidia(NvidiaGpu<'a>),
    Amd(AmdGpu),
}

#[derive(Debug, PartialEq, Eq)]
pub enum GpuParseError {
    Nvidia(NvidiaParseError),
    Amd(AmdParseError),
}

/// Owns the two bounded captures so NVIDIA names and UUIDs can borrow from stdout.
pub struct GpuCommandOutput {
    nvidia: NvidiaCommandOutput,
    amd: AmdCommandOutput,
}

impl GpuCommandOutput {
    /// Keep each vendor's order and number AMD cards from this sample's NVIDIA row count.
    pub fn parse(&self) -> Result<Vec<Gpu<'_>>, GpuParseError> {
        let nvidia = self.nvidia.parse().map_err(GpuParseError::Nvidia)?;
        let start_index = i32::try_from(nvidia.len()).expect("NVIDIA stdout is bounded to 64 KiB");
        let amd = self.amd.parse(start_index).map_err(GpuParseError::Amd)?;
        let mut gpus = Vec::with_capacity(nvidia.len() + amd.len());
        gpus.extend(nvidia.into_iter().map(Gpu::Nvidia));
        gpus.extend(amd.into_iter().map(Gpu::Amd));
        Ok(gpus)
    }
}

/// Query NVIDIA then AMD once each using trusted absolute executable paths.
pub fn run_gpu_commands(nvidia_smi: &Path, rocm_smi: &Path) -> GpuCommandOutput {
    GpuCommandOutput {
        nvidia: run_nvidia_smi(nvidia_smi),
        amd: run_rocm_smi(rocm_smi),
    }
}
