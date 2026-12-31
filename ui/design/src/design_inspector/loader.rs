//! Turns the collected bytes of a design bundle into a checked, drawn [`LoadedDesign`].

use std::fmt;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use akort_design::ir::CapabilityDiagnostic;
use akort_design::{DesignLimits, ErrorCode, NodeId};
use akort_design_host::{
    ArtboardPicture, CheckItem, DesignBundle, DesignHostError, DesignJobs, DesignStage, StageMode,
    StagedDocument, check_items, scratch_outside,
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

/// The longest edge of a picture: the image decoder and common graphics cards take twice as much.
const MAX_PICTURE_EDGE: u32 = 4_096;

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
    /// The window could not take the decoded picture.
    Paint(String),
    /// The task around the job ended without a result.
    Task(String),
}

impl DesignLoadError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::UnsupportedPlatform { .. } => "UNSUPPORTED_PLATFORM_JAIL",
            Self::Failed(error) => error.code(),
            Self::Picture(_) => "PICTURE_UNREADABLE",
            Self::Paint(_) => "PICTURE_NOT_PAINTED",
            Self::Task(_) => "TASK_FAILED",
        }
    }
}

impl fmt::Display for DesignLoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedPlatform { message }
            | Self::Picture(message)
            | Self::Paint(message)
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

/// How many pixels a picture has for one page unit, unless [`PictureLimits`] ask for fewer.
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

/// What one picture may measure in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PictureLimits {
    pub edge: u32,
    pub pixels: u64,
}

impl PictureLimits {
    /// The limits of a design whose project file asks for nothing tighter.
    #[cfg(test)]
    pub fn of_viewer() -> Self {
        Self::within(&akort_design_host::engine_config().limits)
    }

    fn within(limits: &DesignLimits) -> Self {
        Self {
            edge: limits.max_render_edge.min(MAX_PICTURE_EDGE),
            pixels: limits.max_render_pixels,
        }
    }

    /// The largest scale up to `wanted` that keeps a page of this size within the limits.
    pub fn fit(self, page_size: [f64; 2], wanted: f64) -> f64 {
        let [width, height] = page_size.map(|side| side.max(1.0));
        let scale = wanted.min(f64::from(self.edge) / width.max(height));
        let pixels = self.pixels as f64;
        if (width * scale).ceil() * (height * scale).ceil() <= pixels {
            return scale;
        }
        // Each side rounds up by less than a pixel: solves (width * s + 1) * (height * s + 1) = pixels.
        let (sides, area) = (width + height, width * height);
        let root = (sides * sides + 4.0 * area * (pixels - 1.0)).sqrt();
        // A picture whose longer side is one pixel always fits.
        let by_pixels = (root - sides) / (2.0 * area);
        scale.min(by_pixels.max(1.0 / width.max(height)))
    }

    pub fn allow(self, page_size: [f64; 2], step: PictureStep) -> bool {
        let wanted = f64::from(step.scale());
        self.fit(page_size, wanted) >= wanted
    }
}

/// The picture that was drawn while loading, always at [`PictureStep::X1`].
#[derive(Debug, Clone)]
pub struct FirstPicture {
    pub artboard: String,
    /// An artboard that cannot be drawn does not hide the layers and tokens.
    pub result: Result<ArtboardPicture, DesignLoadError>,
}

/// What the engine says about a whole design; either half can fail without the other.
#[derive(Debug, Clone)]
pub struct DocumentReport {
    /// Library parts, tokens, styles and reduced images that the design names but does not hold.
    pub notes: Result<Vec<CapabilityDiagnostic>, DesignLoadError>,
    pub checks: Result<Vec<CheckItem>, DesignLoadError>,
}

impl DocumentReport {
    pub fn is_whole(&self) -> bool {
        self.notes.is_ok() && self.checks.is_ok()
    }
}

/// The document is first, because it reads its assets from the folder that the stage deletes.
struct StagedDesign {
    document: StagedDocument,
    stage: DesignStage,
    sha256: String,
}

impl StagedDesign {
    fn picture_limits(&self) -> PictureLimits {
        PictureLimits::within(self.stage.engine().limits())
    }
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
    /// The engine limits of this design, which its project file may tighten, within those of the viewer.
    pub fn picture_limits(&self) -> PictureLimits {
        self.staged.picture_limits()
    }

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

    /// Runs the checks and collects the notes on the whole design.
    ///
    /// The notes depend neither on the size nor on what is visible, so a tiny render tells them. Must run on the session's tokio runtime.
    pub fn document_report(
        &self,
    ) -> impl Future<Output = Result<DocumentReport, DesignLoadError>> + Send + use<> {
        let staged = Arc::clone(&self.staged);
        let artboard = self.scene.artboards.first().map(|board| board.id.clone());
        async move {
            let key = staged.sha256.clone();
            let job = move || {
                let edge = Some(DOCUMENT_NOTES_EDGE);
                let drawn = staged.stage.render(artboard.as_deref(), 1.0, edge);
                let notes = drawn.map(|drawn| {
                    let mut notes = drawn.output.diagnostics;
                    notes.retain(|note| DOCUMENT_CODES.contains(&note.code.as_str()));
                    notes
                });
                let checks = staged.stage.check().map(|report| check_items(&report));
                Ok(DocumentReport {
                    notes: notes.map_err(DesignLoadError::from),
                    checks: checks.map_err(DesignLoadError::from),
                })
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

/// Draws at the scale of `step`, or smaller if the picture would go over the limits of the viewer.
fn picture(
    staged: &StagedDesign,
    artboard: &str,
    step: PictureStep,
) -> Result<ArtboardPicture, DesignHostError> {
    let (stage, document) = (&staged.stage, &staged.document);
    let artboard = NodeId::from(artboard);
    let extent = stage.picture_extent(document, &artboard)?.map(f64::from);
    let scale = staged.picture_limits().fit(extent, f64::from(step.scale()));
    stage.picture(document, &artboard, scale as f32)
}
