use std::path::{Path, PathBuf};

use akort_design::assets::store::WorkspaceAssetStore;
use akort_design::ir::{CapabilityDiagnostic, ResolvedView};
use akort_design::linker::LinkedProject;
use akort_design::{CheckReport, DesignEngine, NodeId, RenderResult};

use crate::bundle::DesignBundle;
use crate::error::DesignHostError;

mod picture;
#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageMode {
    /// Imports a `.fig` first, so that outlines lie on the pixels.
    Preview,
    /// Keeps a `.fig` as it is.
    Raw,
}

/// The temp folder for stages; an error if it lies inside `workspace`.
#[expect(unused_variables, reason = "lane C2 writes the body")]
pub fn scratch_outside(workspace: Option<&Path>) -> Result<PathBuf, DesignHostError> {
    Err(DesignHostError::not_implemented(
        "the design scratch folder",
    ))
}

/// One bundle, unpacked into a private folder with an engine jailed to it.
pub struct DesignStage {
    engine: DesignEngine,
    entry: String,
    notes: Vec<CapabilityDiagnostic>,
}

pub struct StagedDocument {
    pub linked: LinkedProject,
    pub resolved: ResolvedView,
    pub assets: WorkspaceAssetStore,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ArtboardPicture {
    pub png: Vec<u8>,
    pub size: [u32; 2],
    pub scale: f32,
    /// Page point of the top left pixel; `None` turns outlines and hit tests off.
    pub origin: Option<[f32; 2]>,
    pub diagnostics: Vec<CapabilityDiagnostic>,
}

#[expect(unused_variables, reason = "lane C2 writes the bodies")]
impl DesignStage {
    pub fn open(
        bundle: &DesignBundle,
        mode: StageMode,
        scratch: &Path,
    ) -> Result<Self, DesignHostError> {
        Err(DesignHostError::not_implemented("the design stage"))
    }

    pub fn render(
        &self,
        node: Option<&str>,
        scale: f32,
        max_edge: Option<u32>,
    ) -> Result<RenderResult, DesignHostError> {
        Err(DesignHostError::not_implemented("design rendering"))
    }

    pub fn check(&self) -> Result<CheckReport, DesignHostError> {
        Err(DesignHostError::not_implemented("the design check"))
    }

    pub fn document(&self) -> Result<StagedDocument, DesignHostError> {
        Err(DesignHostError::not_implemented("the staged document"))
    }

    pub fn picture(
        &self,
        doc: &StagedDocument,
        artboard: &NodeId,
        scale: f32,
    ) -> Result<ArtboardPicture, DesignHostError> {
        Err(DesignHostError::not_implemented("the artboard picture"))
    }

    pub fn notes(&self) -> &[CapabilityDiagnostic] {
        &self.notes
    }

    pub fn engine(&self) -> &DesignEngine {
        &self.engine
    }

    pub fn entry(&self) -> &str {
        &self.entry
    }
}
