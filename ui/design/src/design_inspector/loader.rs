//! Turns the collected bytes of a design bundle into a checked, drawn [`LoadedDesign`].

use std::fmt;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use akort_design::ir::CapabilityDiagnostic;
use akort_design::{ErrorCode, NodeId};
use akort_design_host::{
    ArtboardPicture, DesignBundle, DesignHostError, DesignJobs, DesignStage, StageMode,
    StagedDocument, scratch_outside,
};

use super::scene::DesignScene;

#[cfg(test)]
mod tests;

const SLOTS: usize = 1;
const DEADLINE: Duration = Duration::from_secs(20);

/// What a render reports about the whole document and a picture does not; all from akort-design 1.2.0.
const DOCUMENT_CODES: [&str; 4] = [
    "ComponentNotInFile",
    "TokenNotInFile",
    "StyleNotInFile",
    "ReducedImagesNotImported",
];

/// The longest edge of the render that only asks for [`DOCUMENT_CODES`].
const DOCUMENT_NOTES_EDGE: u32 = 16;

/// One job at a time for the whole desktop process.
static JOBS: LazyLock<DesignJobs> = LazyLock::new(|| DesignJobs::new(SLOTS, DEADLINE));

#[derive(Debug, Clone, PartialEq)]
pub enum DesignLoadError {
    /// The engine cannot run here; the bundle itself may be fine.
    UnsupportedPlatform {
        message: String,
    },
    Failed(DesignHostError),
    /// The engine drew a picture that cannot be shown.
    Picture(String),
    /// The task around the job ended without a result.
    Task(String),
}

impl DesignLoadError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::UnsupportedPlatform { .. } => "UNSUPPORTED_PLATFORM_JAIL",
            Self::Failed(error) => error.code(),
            Self::Picture(_) => "PICTURE_UNREADABLE",
            Self::Task(_) => "TASK_FAILED",
        }
    }
}

impl fmt::Display for DesignLoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedPlatform { message }
            | Self::Picture(message)
            | Self::Task(message) => f.write_str(message),
            Self::Failed(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for DesignLoadError {}

impl From<DesignHostError> for DesignLoadError {
    fn from(error: DesignHostError) -> Self {
        match error {
            DesignHostError::Engine {
                code: ErrorCode::UnsupportedPlatformJail,
                message,
            } => Self::UnsupportedPlatform { message },
            other => Self::Failed(other),
        }
    }
}

/// How many pixels a picture has for one page unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PictureStep {
    X1,
    X2,
    X4,
}

impl PictureStep {
    pub const ALL: [Self; 3] = [Self::X1, Self::X2, Self::X4];

    pub const fn scale(self) -> f32 {
        match self {
            Self::X1 => 1.0,
            Self::X2 => 2.0,
            Self::X4 => 4.0,
        }
    }
}

/// The picture that was drawn while loading, always at [`PictureStep::X1`].
#[derive(Debug, Clone)]
pub struct FirstPicture {
    pub artboard: String,
    /// An artboard that cannot be drawn does not hide the layers and tokens.
    pub result: Result<ArtboardPicture, DesignLoadError>,
}

/// The document is first, because it reads its assets from the folder that the stage deletes.
struct StagedDesign {
    document: StagedDocument,
    stage: DesignStage,
    sha256: String,
}

/// A design whose bytes matched the expected digest.
pub struct LoadedDesign {
    pub scene: DesignScene,
    /// What staging, resolving and importing had to say.
    pub notes: Vec<CapabilityDiagnostic>,
    /// `None` when the design has no artboards.
    pub first: Option<FirstPicture>,
    staged: Arc<StagedDesign>,
}

impl fmt::Debug for LoadedDesign {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoadedDesign")
            .field("sha256", &self.staged.sha256)
            .field("artboards", &self.scene.artboards.len())
            .finish_non_exhaustive()
    }
}

impl LoadedDesign {
    pub fn sha256(&self) -> &str {
        &self.staged.sha256
    }

    /// Draws an artboard again. Like [`load_design`], it must run on the session's tokio runtime.
    pub fn draw(
        &self,
        artboard: &str,
        step: PictureStep,
    ) -> impl Future<Output = Result<ArtboardPicture, DesignLoadError>> + Send + use<> {
        let staged = Arc::clone(&self.staged);
        let artboard = artboard.to_owned();
        async move {
            let key = staged.sha256.clone();
            let job = move || picture(&staged, &artboard, step);
            Ok(JOBS.run(key, job).await?)
        }
    }

    /// Library parts, tokens, styles and reduced images that the design names but does not hold.
    ///
    /// They do not depend on the size, so a tiny render tells them. Must run on the session's tokio runtime.
    pub fn document_notes(
        &self,
    ) -> impl Future<Output = Result<Vec<CapabilityDiagnostic>, DesignLoadError>> + Send + use<>
    {
        let staged = Arc::clone(&self.staged);
        let artboard = self.scene.artboards.first().map(|board| board.id.clone());
        async move {
            let Some(artboard) = artboard else {
                return Ok(Vec::new());
            };
            let key = staged.sha256.clone();
            let job = move || {
                let edge = Some(DOCUMENT_NOTES_EDGE);
                let mut notes = staged
                    .stage
                    .render(Some(&artboard), 1.0, edge)?
                    .output
                    .diagnostics;
                notes.retain(|note| DOCUMENT_CODES.contains(&note.code.as_str()));
                Ok(notes)
            };
            Ok(JOBS.run(key, job).await?)
        }
    }
}

/// Checks, stages, resolves and draws a bundle in one job.
///
/// Spawn it on the session's tokio runtime, never on a GPUI executor. `sha256` is plain lowercase hex.
/// The first picture shows `preferred` if the design has that artboard, otherwise its first one.
pub async fn load_design(
    bytes: Vec<u8>,
    sha256: String,
    preferred: Option<String>,
) -> Result<LoadedDesign, DesignLoadError> {
    let key = sha256.clone();
    let loaded = JOBS
        .run(key, move || load(&bytes, sha256, preferred.as_deref()))
        .await;
    loaded.map_err(|error| {
        tracing::warn!(code = error.code(), %error, "design could not be loaded");
        error.into()
    })
}

fn load(
    bytes: &[u8],
    sha256: String,
    preferred: Option<&str>,
) -> Result<LoadedDesign, DesignHostError> {
    let bundle = DesignBundle::decode_expecting(bytes, &sha256)?;
    let stage = DesignStage::open(&bundle, StageMode::Preview, &scratch_outside(None)?)?;
    let document = stage.document()?;
    let scene = DesignScene::of(&document);
    let mut notes = stage.notes().to_vec();
    for note in &document.resolved.diagnostics {
        if !notes.contains(note) {
            notes.push(note.clone());
        }
    }
    let staged = Arc::new(StagedDesign {
        document,
        stage,
        sha256,
    });
    let board = preferred
        .and_then(|id| scene.artboard(id))
        .or_else(|| scene.artboards.first());
    let first = board.map(|board| FirstPicture {
        artboard: board.id.clone(),
        result: picture(&staged, &board.id, PictureStep::X1).map_err(|error| {
            tracing::warn!(
                code = error.code(), %error, artboard = %board.id,
                "first design picture could not be drawn"
            );
            error.into()
        }),
    });
    Ok(LoadedDesign {
        scene,
        notes,
        first,
        staged,
    })
}

fn picture(
    staged: &StagedDesign,
    artboard: &str,
    step: PictureStep,
) -> Result<ArtboardPicture, DesignHostError> {
    let artboard = NodeId::from(artboard);
    staged
        .stage
        .picture(&staged.document, &artboard, step.scale())
}
