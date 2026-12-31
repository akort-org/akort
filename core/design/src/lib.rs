//! Runs `akort-design` on a verified copy of a design: bundle, capture, bounded jobs and private folder.

mod bundle;
mod capture;
mod check;
mod error;
mod job;
mod limits;
mod stage;

pub use bundle::{
    BundleError, DesignBundle, INLINE_ENTRY, MAX_BUNDLE_BYTES, MAX_BUNDLE_FILES,
    MAX_BUNDLE_PATH_BYTES,
};
pub use capture::{
    CapturedDesign, Companions, FileStamp, ProbedKind, SourceWitness, WitnessMismatch, capture,
};
pub use check::{CheckItem, check_items};
pub use error::{CaptureLimit, DesignHostError};
pub use job::DesignJobs;
pub use limits::{EffectiveLimits, effective_limits, engine_config};
pub use stage::{ArtboardPicture, DesignStage, StageMode, StagedDocument, scratch_outside};
