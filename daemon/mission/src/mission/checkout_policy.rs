//! The one decision which folder a new agent gets.

use crate::error::Rejection;
use crate::state::CheckoutOrigin;
use crate::storage::Tx;

/// What the choice depends on.
#[derive(Debug, Clone, Copy)]
pub struct NewAgent<'a> {
    pub mission_id: &'a str,
    /// `None` for the mission's root.
    pub parent_id: Option<&'a str>,
    pub role_key: &'a str,
    pub lane_id: Option<&'a str>,
    /// An existing worktree the spawn asked for.
    pub worktree_path: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Assignment {
    /// The project's folder; no `checkout` is recorded.
    ProjectFolder,
    /// A worktree of its own, started from `origin`.
    Own { origin: CheckoutOrigin },
    /// The folder of another agent.
    Shared { owner_id: String },
    /// An existing worktree, used after verification.
    Adopted { path: String },
}

/// Always the project's folder until lane N12 fills it; N2 and N12 add the calls.
pub fn assign(_tx: &Tx, _agent: &NewAgent<'_>) -> Result<Assignment, Rejection> {
    Ok(Assignment::ProjectFolder)
}
