// SPDX-License-Identifier: AGPL-3.0-only
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use akort_daemon_workspace::artifacts::{
    MAX_FETCH_ARTIFACT_BYTES, read_artifact_blob, write_artifact_blob,
};
use akort_daemon_workspace::design::source::RootedFs;
use akort_design::fs::WorkspaceFs as _;
use akort_design::text_icons::CosmicTextShaper;
use akort_design::{DesignError, ParseMode, parse_source};
use akort_design_host::{
    Companions, DesignBundle, DesignHostError, DesignStage, StageMode, capture, scratch_outside,
};
use tonic::Code;

use super::attachment::AttachedDesign;
use super::cache::{Drawing, RenderCache, render_key};
use super::emoji::uses_emoji;
use super::report::{Failure, Report};
use super::source::{PreviewSource, RenderOptions};

#[derive(Debug, Clone)]
pub(super) struct StoredBlob {
    pub(super) sha256: String,
    pub(super) size_bytes: u64,
}

pub(super) enum Outcome {
    /// The root or the path itself is refused, which is an error of the request.
    Refused { code: Code, message: String },
    /// The design uses something that cannot be read, parsed or linked, so it has no bundle.
    NotCaptured(Failure),
    Captured {
        bundle: StoredBlob,
        /// The drawing, and whether it came from the cache.
        drawn: Result<(Arc<Drawing>, bool), Failure>,
    },
}

enum Stop {
    Refused(Code, String),
    Design(DesignHostError),
}

struct Picture {
    png: Vec<u8>,
    width: u32,
    height: u32,
    font_fingerprint: Option<String>,
    is_repeatable: bool,
}

const USES_OTHER_FILES: &str = "This design uses other files. Open it from the project instead.";

/// A message carries one file, so a design that names others cannot be drawn from it.
fn attached(design: &AttachedDesign) -> Result<DesignBundle, Stop> {
    if !design.file.ends_with(".fig") {
        let source = std::str::from_utf8(&design.bytes).map_err(|_| {
            Stop::Refused(
                Code::InvalidArgument,
                "the attached design is not UTF-8 text".to_owned(),
            )
        })?;
        // A design that does not parse goes on, and the drawing reports why.
        let parsed = parse_source(source, Some(design.file), ParseMode::LosslessImport);
        if parsed.is_ok_and(|module| !module.uses.is_empty()) {
            return Err(Stop::Refused(
                Code::FailedPrecondition,
                USES_OTHER_FILES.to_owned(),
            ));
        }
    }
    let files = BTreeMap::from([(design.file.to_owned(), design.bytes.clone())]);
    DesignBundle::new(design.file, files).map_err(|error| Stop::Design(error.into()))
}

/// One preview from the first read to the stored picture; runs on a design thread.
pub(super) struct PreviewJob {
    pub(super) state_dir: PathBuf,
    pub(super) cache: Arc<RenderCache>,
    pub(super) options: RenderOptions,
    pub(super) source: PreviewSource,
}

impl PreviewJob {
    /// An error here means that the daemon could not store a blob, not that the design is bad.
    pub(super) fn run(self) -> Result<Outcome, DesignHostError> {
        let (bundle, root) = match self.capture() {
            Ok(captured) => captured,
            Err(Stop::Refused(code, message)) => return Ok(Outcome::Refused { code, message }),
            Err(Stop::Design(error)) => {
                tracing::warn!(code = error.code(), %error, "design preview could not be captured");
                return Ok(Outcome::NotCaptured(Failure::new(
                    &error,
                    Report::default(),
                )));
            }
        };
        let encoded = bundle.encode();
        let digest = bundle.digest();
        let fonts = CosmicTextShaper::with_font_dirs();
        let key = render_key(&digest, &self.options, fonts.font_fingerprint());
        drop(fonts);
        if let Some(drawing) = self.cache.get(&key)
            && self.is_stored(&digest)
            && self.is_stored(&drawing.png.sha256)
        {
            let size_bytes = encoded.len() as u64;
            let sha256 = digest;
            return Ok(Outcome::Captured {
                bundle: StoredBlob { sha256, size_bytes },
                drawn: Ok((drawing, true)),
            });
        }

        let stored = self.store(&encoded)?;
        drop(encoded);
        let mut report = Report::default();
        let drawn = match self.draw(&bundle, root.as_deref(), &mut report) {
            Ok(picture) => Ok((self.keep(&digest, picture, report)?, false)),
            Err(error) => {
                tracing::warn!(code = error.code(), %error, bundle = %digest, "design preview was not rendered");
                Err(Failure::new(&error, report))
            }
        };
        Ok(Outcome::Captured {
            bundle: stored,
            drawn,
        })
    }

    /// The bundle, and the workspace root it was read from.
    fn capture(&self) -> Result<(DesignBundle, Option<PathBuf>), Stop> {
        let (workspace, path) = match &self.source {
            PreviewSource::Inline(text) => {
                return DesignBundle::inline(text)
                    .map(|bundle| (bundle, None))
                    .map_err(|error| Stop::Design(error.into()));
            }
            PreviewSource::Workspace { workspace, path } => (workspace, path),
            PreviewSource::Attachment(design) => return attached(design).map(|made| (made, None)),
        };
        let root = workspace
            .resolve()
            .map_err(|error| Stop::Refused(Code::FailedPrecondition, error.to_string()))?;
        let fs = RootedFs::open(&root).map_err(|error| {
            Stop::Refused(
                Code::FailedPrecondition,
                format!("workspace root refused: {error}"),
            )
        })?;
        // Opened once on its own, to tell a bad request from a design that uses a bad file.
        fs.open_stream(path).map_err(|error| match error {
            DesignError::NotFound(_) => {
                Stop::Refused(Code::NotFound, "workspace design file not found".to_owned())
            }
            refused => Stop::Refused(
                Code::InvalidArgument,
                format!("workspace_path refused: {refused}"),
            ),
        })?;
        capture(&fs, path, Companions::default())
            .map(|captured| (captured.bundle, Some(root)))
            .map_err(Stop::Design)
    }

    /// What was learned before a failure stays in `report`.
    fn draw(
        &self,
        bundle: &DesignBundle,
        root: Option<&Path>,
        report: &mut Report,
    ) -> Result<Picture, DesignHostError> {
        let scratch = scratch_outside(root)?;
        let stage = DesignStage::open(bundle, StageMode::Preview, &scratch)?;
        let has_check = match stage.check() {
            Ok(check) => {
                report.add_check(&check);
                true
            }
            Err(error) => {
                tracing::warn!(code = error.code(), %error, "design check failed");
                report.add_failure(&error);
                false
            }
        };
        let RenderOptions {
            node,
            scale,
            max_edge,
        } = &self.options;
        let rendered = stage.render(node.as_deref(), *scale, Some(*max_edge));
        let output = match rendered {
            Ok(rendered) => rendered.output,
            Err(error) => {
                report.add_notes(stage.notes());
                return Err(error);
            }
        };
        report.add_notes(&output.diagnostics);
        report.add_notes(stage.notes());
        let actual = output.png_bytes.len() as u64;
        if actual > MAX_FETCH_ARTIFACT_BYTES {
            return Err(DesignError::LimitExceeded {
                limit: "MAX_FETCH_ARTIFACT_BYTES",
                actual,
                max: MAX_FETCH_ARTIFACT_BYTES,
            }
            .into());
        }
        // Emoji come from installed fonts, which no key covers.
        let reports_emoji = output
            .diagnostics
            .iter()
            .chain(stage.notes())
            .any(|diagnostic| diagnostic.code.starts_with("Emoji"));
        let is_repeatable = has_check
            && !reports_emoji
            && match stage.document() {
                Ok(document) => !uses_emoji(&document),
                Err(error) => {
                    tracing::warn!(code = error.code(), %error, "design preview is not cached: its text could not be searched for emoji");
                    false
                }
            };
        Ok(Picture {
            width: output.image.width,
            height: output.image.height,
            png: output.png_bytes,
            font_fingerprint: stage
                .engine()
                .shaper()
                .font_fingerprint()
                .map(str::to_owned),
            is_repeatable,
        })
    }

    /// Stores the picture; the key takes the fonts it was really drawn with.
    fn keep(
        &self,
        bundle_sha256: &str,
        picture: Picture,
        report: Report,
    ) -> Result<Arc<Drawing>, DesignHostError> {
        let drawing = Arc::new(Drawing {
            png: self.store(&picture.png)?,
            width: picture.width,
            height: picture.height,
            report: report.bounded(),
        });
        if picture.is_repeatable {
            let fonts = picture.font_fingerprint.as_deref();
            let key = render_key(bundle_sha256, &self.options, fonts);
            self.cache.put(key, Arc::clone(&drawing));
        }
        Ok(drawing)
    }

    fn store(&self, bytes: &[u8]) -> Result<StoredBlob, DesignHostError> {
        Ok(StoredBlob {
            sha256: write_artifact_blob(&self.state_dir, bytes)?,
            size_bytes: bytes.len() as u64,
        })
    }

    fn is_stored(&self, sha256: &str) -> bool {
        match read_artifact_blob(&self.state_dir, sha256) {
            Ok(_) => true,
            Err(error) => {
                tracing::warn!(%sha256, %error, "blob of a cached design preview is gone; rendering again");
                false
            }
        }
    }
}
