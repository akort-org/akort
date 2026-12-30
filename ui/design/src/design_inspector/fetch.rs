//! Fetches a design bundle by its digest and loads it, or says why the design cannot be shown.

use std::sync::Arc;

use akort_client::{ArtifactStream, Rpc};
use akort_design_host::{DesignHostError, MAX_BUNDLE_BYTES};
use akort_ui_session::session::DesktopSession;
use tokio::runtime::Runtime;
use tokio::task::{JoinError, JoinHandle};

use super::loader::{DesignLoadError, LoadedDesign, load_design};
use super::steer::collect_artifact_bytes;

/// Work on the session's runtime that stops with whoever waits for it.
///
/// A design job that has started runs to its end, but one that waits for its slot never starts.
pub(super) struct Job<T>(JoinHandle<T>);

impl<T: Send + 'static> Job<T> {
    pub fn spawn(rt: &Runtime, work: impl Future<Output = T> + Send + 'static) -> Self {
        Self(rt.spawn(work))
    }

    pub async fn join(mut self) -> Result<T, JoinError> {
        (&mut self.0).await
    }
}

impl<T> Drop for Job<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProblemKind {
    /// This platform cannot draw designs, so trying again never helps.
    Unsupported,
    /// The one design slot is taken.
    Busy,
    Failed,
}

/// Why a design cannot be shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesignProblem {
    pub kind: ProblemKind,
    pub code: &'static str,
    pub message: String,
}

impl DesignProblem {
    pub(super) fn failed(code: &'static str, message: impl Into<String>) -> Self {
        let message = message.into();
        tracing::warn!(code, %message, "design cannot be shown");
        Self {
            kind: ProblemKind::Failed,
            code,
            message,
        }
    }

    pub fn is_unsupported(&self) -> bool {
        self.kind == ProblemKind::Unsupported
    }

    pub fn heading(&self) -> &'static str {
        match self.kind {
            ProblemKind::Unsupported => "Designs can't be shown on Windows yet",
            ProblemKind::Busy => "Another design is still being drawn",
            ProblemKind::Failed => "This design could not be opened",
        }
    }

    pub fn detail(&self) -> String {
        format!("{} ({})", self.message, self.code)
    }
}

impl From<&DesignLoadError> for DesignProblem {
    fn from(error: &DesignLoadError) -> Self {
        let kind = match error {
            DesignLoadError::UnsupportedPlatform { .. } => ProblemKind::Unsupported,
            DesignLoadError::Failed(DesignHostError::Busy | DesignHostError::Stalled) => {
                ProblemKind::Busy
            }
            _ => ProblemKind::Failed,
        };
        Self {
            kind,
            code: error.code(),
            message: error.to_string(),
        }
    }
}

/// Collects the bundle behind `rpc`, checks it against `sha256` and loads it on the session's runtime.
pub(super) fn fetch_design(
    session: &DesktopSession,
    rpc: Rpc<ArtifactStream>,
    sha256: String,
    preferred_artboard: Option<String>,
) -> impl Future<Output = Result<Arc<LoadedDesign>, DesignProblem>> + use<> {
    let job = Job::spawn(&session.rt, async move {
        let bytes = match rpc.await {
            Ok(stream) => collect_artifact_bytes(stream, MAX_BUNDLE_BYTES).await,
            Err(error) => Err(error),
        }
        .map_err(|error| DesignProblem::failed("FETCH_FAILED", error.to_string()))?;
        load_design(bytes, sha256, preferred_artboard)
            .await
            .map(Arc::new)
            .map_err(|error| DesignProblem::from(&error))
    });
    async move {
        job.join()
            .await
            .unwrap_or_else(|join| Err(DesignProblem::failed("TASK_FAILED", join.to_string())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_kind_of_problem_has_its_own_heading_and_shows_its_code() {
        let unsupported = DesignLoadError::UnsupportedPlatform {
            message: "no jail".to_owned(),
        };
        let cases = [
            (unsupported, ProblemKind::Unsupported),
            (DesignHostError::Busy.into(), ProblemKind::Busy),
            (DesignHostError::Stalled.into(), ProblemKind::Busy),
            (
                DesignHostError::DeadlineExceeded.into(),
                ProblemKind::Failed,
            ),
        ];
        for (error, kind) in cases {
            let problem = DesignProblem::from(&error);
            assert_eq!(problem.kind, kind);
            assert!(problem.detail().ends_with(&format!("({})", error.code())));
        }
    }
}
