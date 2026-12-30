use std::path::{Path, PathBuf};

use akort_design::assets::store::WorkspaceAssetStore;
use akort_design::assets::validate::ValidationMode;
use akort_design::engine::ListCacheMode;
use akort_design::ir::{CapabilityDiagnostic, ResolvedView};
use akort_design::limits::RequestMemoryBudget;
use akort_design::linker::{
    LinkedProject, link_project_with_limits, load_project_graph_with_limits,
};
use akort_design::{
    AkDesignParser, CheckReport, DesignEngine, ErrorCode, NodeId, ParseMode, RenderBackend,
    RenderRequest, RenderResult,
};

use crate::bundle::DesignBundle;
use crate::error::DesignHostError;

mod picture;
#[cfg(all(test, unix))]
mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageMode {
    /// Imports a `.fig` first, so that outlines lie on the pixels.
    Preview,
    /// Keeps a `.fig` as it is.
    Raw,
}

/// The temp folder for stages; an error if it lies inside `workspace`.
pub fn scratch_outside(workspace: Option<&Path>) -> Result<PathBuf, DesignHostError> {
    folder_outside(&std::env::temp_dir(), workspace)
}

fn folder_outside(folder: &Path, workspace: Option<&Path>) -> Result<PathBuf, DesignHostError> {
    let folder = folder.canonicalize()?;
    if let Some(workspace) = workspace {
        let workspace = workspace.canonicalize()?;
        if folder.starts_with(&workspace) {
            return Err(DesignHostError::Engine {
                code: ErrorCode::InvalidParams,
                message: format!(
                    "the temp folder {} lies inside the workspace {}",
                    folder.display(),
                    workspace.display()
                ),
            });
        }
    }
    Ok(folder)
}

/// One bundle, unpacked into a private folder with an engine jailed to it.
pub struct DesignStage {
    engine: DesignEngine,
    /// Declared after `engine`, so that the engine is dropped before its folder.
    #[cfg(unix)]
    _folder: private::PrivateFolder,
    entry: String,
    check_mode: ValidationMode,
    notes: Vec<CapabilityDiagnostic>,
}

pub struct StagedDocument {
    pub linked: LinkedProject,
    pub resolved: ResolvedView,
    pub assets: WorkspaceAssetStore,
    /// Holds what the document reserved; its pictures draw from what is left.
    budget: RequestMemoryBudget,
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

impl DesignStage {
    #[cfg(unix)]
    pub fn open(
        bundle: &DesignBundle,
        mode: StageMode,
        scratch: &Path,
    ) -> Result<Self, DesignHostError> {
        private::open(bundle, mode, scratch)
    }

    #[cfg(not(unix))]
    pub fn open(
        _bundle: &DesignBundle,
        _mode: StageMode,
        _scratch: &Path,
    ) -> Result<Self, DesignHostError> {
        Err(akort_design::DesignError::UnsupportedPlatformJail.into())
    }

    /// Draws `node`, or the first page, on the CPU.
    pub fn render(
        &self,
        node: Option<&str>,
        scale: f32,
        max_edge: Option<u32>,
    ) -> Result<RenderResult, DesignHostError> {
        let request = RenderRequest {
            scale,
            max_edge,
            backend: RenderBackend::Cpu,
            list_cache: ListCacheMode::Off,
            ..RenderRequest::default()
        };
        Ok(self.engine.render_direct(&self.entry, node, &request)?)
    }

    pub fn check(&self) -> Result<CheckReport, DesignHostError> {
        Ok(self.engine.check(&self.entry, self.check_mode)?)
    }

    /// Links and lays out the entry; a `.fig` needs [`StageMode::Preview`].
    pub fn document(&self) -> Result<StagedDocument, DesignHostError> {
        let limits = self.engine.limits();
        let budget = RequestMemoryBudget::new(limits.max_peak_request_bytes);
        let graph = load_project_graph_with_limits(
            self.engine.fs(),
            &AkDesignParser::new(),
            &self.entry,
            ParseMode::LosslessImport,
            Some(&budget),
            limits,
            None,
        )?;
        let linked = link_project_with_limits(graph, limits)?;
        let resolved = self
            .engine
            .resolve_linked_view(&linked.document, None, None)?;
        let assets = WorkspaceAssetStore::open_referenced_lazy(
            self.engine.fs(),
            &linked.document,
            limits,
            &budget,
        )?;
        Ok(StagedDocument {
            linked,
            resolved,
            assets,
            budget,
        })
    }

    pub fn picture(
        &self,
        doc: &StagedDocument,
        artboard: &NodeId,
        scale: f32,
    ) -> Result<ArtboardPicture, DesignHostError> {
        picture::draw(&self.engine, doc, artboard, scale)
    }

    pub fn notes(&self) -> &[CapabilityDiagnostic] {
        &self.notes
    }

    pub fn engine(&self) -> &DesignEngine {
        &self.engine
    }

    /// The file the engine works on; for an imported `.fig` that is the imported source.
    pub fn entry(&self) -> &str {
        &self.entry
    }
}

#[cfg(unix)]
mod private {
    use std::fs::{DirBuilder, OpenOptions};
    use std::io::Write as _;
    use std::os::fd::OwnedFd;
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
    use std::path::{Path, PathBuf};

    use akort_design::linker::{LoadedManifest, MANIFEST_FILE, parse_manifest_toml};
    use akort_design::{DesignEngineConfig, DesignError};
    use rustix::fs::{Mode, OFlags};

    use super::{
        CapabilityDiagnostic, DesignBundle, DesignEngine, DesignHostError, DesignStage, ErrorCode,
        StageMode, ValidationMode,
    };
    use crate::bundle::BundleError;
    use crate::limits::{effective_limits, engine_config};

    const FIG_SOURCE: &str = "source.fig";
    const IMPORT_STEM: &str = "imported";
    const IMPORTED_ENTRY: &str = "imported.akd";

    /// Deletes the folder and all in it when dropped.
    pub(super) struct PrivateFolder(PathBuf);

    impl PrivateFolder {
        fn create(scratch: &Path) -> Result<Self, DesignHostError> {
            let name = format!("akort-design-{:032x}", rand::random::<u128>());
            let path = scratch.join(name);
            DirBuilder::new().mode(0o700).create(&path)?;
            Ok(Self(path))
        }

        /// `path` was checked by the bundle: relative and without `..`.
        fn write(&self, path: &str, data: &[u8]) -> Result<(), DesignHostError> {
            if let Some((parent, _)) = path.rsplit_once('/') {
                DirBuilder::new()
                    .mode(0o700)
                    .recursive(true)
                    .create(self.0.join(parent))?;
            }
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(self.0.join(path))?;
            Ok(file.write_all(data)?)
        }

        fn descriptor(&self) -> Result<OwnedFd, DesignHostError> {
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let opened = rustix::fs::open(&self.0, flags, Mode::empty());
            Ok(opened.map_err(std::io::Error::from)?)
        }
    }

    impl Drop for PrivateFolder {
        fn drop(&mut self) {
            if let Err(error) = std::fs::remove_dir_all(&self.0) {
                tracing::warn!(path = %self.0.display(), %error, "could not delete a design folder");
            }
        }
    }

    pub(super) fn open(
        bundle: &DesignBundle,
        mode: StageMode,
        scratch: &Path,
    ) -> Result<DesignStage, DesignHostError> {
        let effective = effective_limits(manifest(bundle)?.as_ref())?;
        let is_import = mode == StageMode::Preview && bundle.entry().ends_with(".fig");
        let folder = PrivateFolder::create(scratch)?;
        if is_import {
            // Alone and under a fixed name: an import takes no folders, and a project only takes its own.
            let entry = bundle.entry();
            let data = (bundle.files().get(entry))
                .ok_or_else(|| BundleError::MissingEntry(entry.to_owned()))?;
            folder.write(FIG_SOURCE, data)?;
        } else {
            for (path, data) in bundle.files() {
                folder.write(path, data)?;
            }
        }

        // The limits already include the manifest, because `resolve_linked_view` does not read it.
        let config = DesignEngineConfig {
            limits: effective.limits,
            ..engine_config()
        };
        let root = folder.0.display().to_string();
        let engine = DesignEngine::from_verified_root_fd(root, folder.descriptor()?, config)?;
        let mut notes = Vec::new();
        if effective.manifest_ignored {
            notes.push(manifest_note());
        }
        notes.extend(engine.shaper().font_fingerprint().map(font_note));
        let (entry, check_mode) = if is_import {
            notes.extend(engine.import(FIG_SOURCE, IMPORT_STEM)?.diagnostics);
            (IMPORTED_ENTRY, ValidationMode::LosslessImport)
        } else {
            (bundle.entry(), ValidationMode::StrictAuthoring)
        };
        Ok(DesignStage {
            engine,
            _folder: folder,
            entry: entry.to_owned(),
            check_mode,
            notes,
        })
    }

    fn manifest(bundle: &DesignBundle) -> Result<Option<LoadedManifest>, DesignHostError> {
        let Some(bytes) = bundle.files().get(MANIFEST_FILE) else {
            return Ok(None);
        };
        let max = engine_config().limits.max_source_bytes;
        if bytes.len() > max {
            let (actual, max) = (bytes.len() as u64, max as u64);
            let limit = "MAX_SOURCE_BYTES";
            return Err(DesignError::LimitExceeded { limit, actual, max }.into());
        }
        let text = std::str::from_utf8(bytes).map_err(|error| DesignHostError::Engine {
            code: ErrorCode::ParseError,
            message: format!("{MANIFEST_FILE} is not UTF-8: {error}"),
        })?;
        Ok(Some(parse_manifest_toml(text)?))
    }

    fn manifest_note() -> CapabilityDiagnostic {
        CapabilityDiagnostic {
            code: "ManifestLimitsIgnored".to_owned(),
            node_id: None,
            message: format!("{MANIFEST_FILE} asks for higher limits than are allowed here"),
        }
    }

    fn font_note(fingerprint: &str) -> CapabilityDiagnostic {
        CapabilityDiagnostic {
            code: "FontsFromEnvironment".to_owned(),
            node_id: None,
            message: format!("OPENPENCIL_FONT_DIRS changes the fonts (fingerprint {fingerprint})"),
        }
    }
}

#[cfg(all(test, not(unix)))]
mod unsupported_tests {
    use super::*;

    #[test]
    fn a_stage_is_refused_with_the_code_of_the_engine() {
        let bundle = DesignBundle::inline("design \"D\" version=1 {}\n").unwrap();
        let refused = DesignStage::open(&bundle, StageMode::Preview, &std::env::temp_dir());
        assert_eq!(refused.err().unwrap().code(), "UNSUPPORTED_PLATFORM_JAIL");
    }
}
