use crate::pipelining::NeedsReconcile;
use crate::plan_engine::pipelining::{Locator, RepoBinding};

/// The lane's branch tip read off-lock, with the binding and locator it was read, or failed to be read, through.
#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub enum TipAdmission {
    NotNeeded,
    Tip {
        repo: RepoBinding,
        locator: Locator,
        tip: String,
    },
    Unresolved {
        repo: Option<RepoBinding>,
        locator: Option<Locator>,
        needs: NeedsReconcile,
    },
}

impl TipAdmission {
    /// Whether the read, even a failed one, went through the binding and locator in force now.
    #[doc(hidden)]
    pub fn is_current(
        &self,
        repo_now: Option<&RepoBinding>,
        locator_now: Option<&Locator>,
    ) -> bool {
        match self {
            Self::NotNeeded => false,
            Self::Tip { repo, locator, .. } => {
                Some(repo) == repo_now && Some(locator) == locator_now
            }
            Self::Unresolved { repo, locator, .. } => {
                repo.as_ref() == repo_now && locator.as_ref() == locator_now
            }
        }
    }
}
