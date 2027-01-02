//! The one decision which folder a new agent gets.

use std::path::{Component, Path, PathBuf};

use akort_daemon_workspace::docs;
use akort_proto::v1::{self, IssueCode};

use super::checkout::{self, folder_owner};
use super::completion::Cause;
use crate::authz::{CanonicalRole, canonical_node_mission, effective_role_class};
use crate::error::{Rejection, invalid, issue, not_found};
use crate::state::{AgentCheckout, CheckoutOrigin, DaemonState};
use crate::storage::Tx;

#[cfg(test)]
mod tests;

/// What the choice depends on.
#[derive(Debug, Clone, Copy)]
pub struct NewAgent<'a> {
    pub mission_id: &'a str,
    /// `None` for the mission's root.
    pub parent_id: Option<&'a str>,
    pub role_key: &'a str,
    /// The step it works on; never the plan a spec reviewer reads.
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
    /// The folder of another agent, which owns the checkout itself and never only shares it.
    Shared { owner_id: String },
    /// An existing worktree, used after verification; without a `branch` the worker reads it.
    Adopted {
        path: String,
        branch: Option<String>,
    },
}

impl Assignment {
    /// What `AgentMeta.checkout` and `AgentMeta.checkout_from` hold for it.
    pub fn stored(&self) -> (Option<AgentCheckout>, Option<String>) {
        match self {
            Self::ProjectFolder => (None, None),
            Self::Own { origin } => {
                let checkout = AgentCheckout {
                    origin: origin.clone(),
                    ..Default::default()
                };
                (Some(checkout), None)
            }
            Self::Shared { owner_id } => (None, Some(owner_id.clone())),
            Self::Adopted { path, branch } => {
                let checkout = AgentCheckout {
                    path: path.clone(),
                    branch: branch.clone().unwrap_or_default(),
                    adopted: true,
                    ..Default::default()
                };
                (Some(checkout), None)
            }
        }
    }

    /// Starts the worker on it after this transaction; a failed worktree it starts from is tried again first.
    pub fn request(&self, tx: &mut Tx) {
        match self {
            Self::ProjectFolder => return,
            Self::Own {
                origin: CheckoutOrigin::Agent(source),
            } => checkout::ask_again(tx, source, Cause::Message),
            Self::Own { .. } | Self::Shared { .. } | Self::Adopted { .. } => {}
        }
        tx.wake(checkout::CHECKOUT);
    }

    /// Whether `agent_id` already works in this folder; an own or adopted worktree is always one it does not have yet.
    pub fn is_folder_of(&self, state: &DaemonState, agent_id: &str) -> bool {
        match self {
            Self::ProjectFolder => folder_owner(state, agent_id).is_none(),
            Self::Shared { owner_id } => folder_owner(state, agent_id) == Some(owner_id.as_str()),
            Self::Own { .. } | Self::Adopted { .. } => false,
        }
    }
}

/// Decides from stored state alone; the worker checks on disk what this names.
pub fn assign(tx: &Tx, agent: &NewAgent<'_>) -> Result<Assignment, Rejection> {
    let lane = match agent.lane_id {
        Some(lane_id) => Some(lane_of(tx, agent.mission_id, lane_id)?),
        None => None,
    };
    if let Some(path) = named_worktree(agent, lane)? {
        return existing(tx, agent.mission_id, &path, lane);
    }
    if !is_isolated(tx, agent.mission_id) {
        return Ok(Assignment::ProjectFolder);
    }
    let from_project = Assignment::Own {
        origin: CheckoutOrigin::ProjectHead,
    };
    let Some(parent_id) = agent.parent_id else {
        return Ok(from_project);
    };
    Ok(match effective_role_class(tx.sql, agent.role_key) {
        Some(CanonicalRole::Root) => from_project,
        Some(
            CanonicalRole::Lead
            | CanonicalRole::Implementer
            | CanonicalRole::HighReasoningImplementer
            | CanonicalRole::Fanout,
        ) => match worktree_of(tx, parent_id) {
            Some(owner_id) => Assignment::Own {
                origin: CheckoutOrigin::Agent(owner_id),
            },
            None => from_project,
        },
        Some(CanonicalRole::Reviewer | CanonicalRole::Tester) => {
            let owner = lane.and_then(|lane| lane_owner(tx, agent.mission_id, lane));
            shared_with(tx, owner.unwrap_or(parent_id))
        }
        Some(
            CanonicalRole::SubCoordinator
            | CanonicalRole::Researcher
            | CanonicalRole::SpecReviewer
            | CanonicalRole::Watcher,
        ) => shared_with(tx, parent_id),
        None => {
            tracing::warn!(code = "checkout_role_unknown", role_key = %agent.role_key, %parent_id, "an agent of an unknown role works in its parent's folder");
            shared_with(tx, parent_id)
        }
    })
}

fn is_isolated(tx: &Tx, mission_id: &str) -> bool {
    let policy = tx
        .internal_ref()
        .missions
        .get(mission_id)
        .and_then(|meta| meta.worktree_policy);
    policy == Some(v1::WorktreePolicy::IsolatedPerLane as i32)
}

fn lane_of<'t>(tx: &'t Tx, mission_id: &str, lane_id: &str) -> Result<&'t v1::PlanNode, Rejection> {
    let is_here = canonical_node_mission(tx.state(), lane_id) == Some(mission_id);
    tx.get::<v1::PlanNode>(lane_id)
        .filter(|_| is_here)
        .ok_or_else(|| {
            not_found().with_reason(&format!("this mission's plan has no step {lane_id}"))
        })
}

/// The agent whose worktree `agent_id` works in. Without one it works in the project's folder, also in an isolated mission.
fn worktree_of(tx: &Tx, agent_id: &str) -> Option<String> {
    let owner = folder_owner(tx.state(), agent_id);
    if owner.is_none() {
        tracing::warn!(code = "checkout_source_without_one", %agent_id, "an agent of an isolated mission works in the project's folder, and a new agent starts from there");
    }
    owner.map(str::to_owned)
}

fn shared_with(tx: &Tx, agent_id: &str) -> Assignment {
    worktree_of(tx, agent_id).map_or(Assignment::ProjectFolder, |owner_id| Assignment::Shared {
        owner_id,
    })
}

fn lane_owner<'t>(tx: &Tx, mission_id: &str, lane: &'t v1::PlanNode) -> Option<&'t str> {
    let known = tx.internal_ref().agents.get(&lane.owner);
    if known.is_some_and(|meta| meta.mission_id == mission_id) {
        return Some(&lane.owner);
    }
    tracing::warn!(code = "checkout_lane_owner_missing", lane_id = %lane.id, owner = %lane.owner, "a lane has no owner in this mission; its reviewer or tester works in the parent's folder");
    None
}

/// The worktree the spawn or else the lane names; a lane's relative reference names no folder.
fn named_worktree(
    agent: &NewAgent<'_>,
    lane: Option<&v1::PlanNode>,
) -> Result<Option<PathBuf>, Rejection> {
    if let Some(path) = agent.worktree_path {
        return plain_path("worktree_path", path).map(Some);
    }
    lane.and_then(|lane| lane.worktree_ref.as_ref())
        .filter(|worktree| Path::new(&worktree.id).is_absolute())
        .map(|worktree| plain_path("the lane's worktree", &worktree.id))
        .transpose()
}

/// Without a trailing slash and `.` parts, so equal folders are stored alike.
fn plain_path(what: &str, raw: &str) -> Result<PathBuf, Rejection> {
    let path = Path::new(raw);
    let climbs = path
        .components()
        .any(|part| matches!(part, Component::ParentDir));
    if !path.is_absolute() || climbs {
        let reason = format!("{what} must be an absolute path without \"..\", not {raw:?}");
        return Err(invalid().with_reason(&reason));
    }
    Ok(path.components().collect())
}

fn existing(
    tx: &Tx,
    mission_id: &str,
    path: &Path,
    lane: Option<&v1::PlanNode>,
) -> Result<Assignment, Rejection> {
    let shown = path.display();
    // The project's own checkout would pass the worker's check, and no agent may own or lock that one.
    if is_project_folder(tx, mission_id, path)? {
        if !is_isolated(tx, mission_id) {
            return Ok(Assignment::ProjectFolder);
        }
        let reason = format!(
            "{shown} is the project's own folder, where agents of an isolated mission do not work; name another worktree or none"
        );
        return Err(invalid().with_reason(&reason));
    }
    let mut elsewhere = None;
    for (owner_id, meta) in &tx.internal_ref().agents {
        let Some(checkout) = &meta.checkout else {
            continue;
        };
        // Agents are told `cwd`, lanes name `path`; both are empty until the worker has stored its plan.
        if ![&checkout.path, &checkout.cwd]
            .iter()
            .any(|known| Path::new(known) == path)
        {
            continue;
        }
        if meta.mission_id == mission_id {
            return Ok(Assignment::Shared {
                owner_id: owner_id.clone(),
            });
        }
        // A person's worktree is free again once nobody there uses it; Akort's own one may still be removed.
        if !checkout.adopted || checkout::wanted(tx.state(), owner_id) {
            elsewhere = Some(owner_id);
        }
    }
    if let Some(owner) = elsewhere {
        tracing::warn!(code = "checkout_of_another_mission", %owner, %mission_id, path = %shown, "a spawn named the worktree of another mission and was refused");
        let reason = format!("the worktree {shown} belongs to an agent of another mission");
        return Err(issue(IssueCode::GateBlocked).with_reason(&reason));
    }
    Ok(Assignment::Adopted {
        path: shown.to_string(),
        branch: lane.and_then(|lane| marked_branch(tx, &lane.id)),
    })
}

/// Whether `path` is a target folder of the mission or the repository bound to its project.
fn is_project_folder(tx: &Tx, mission_id: &str, path: &Path) -> Result<bool, Rejection> {
    let Some(mission) = tx.get::<v1::Mission>(mission_id) else {
        return Ok(false);
    };
    if mission
        .target_folders
        .iter()
        .any(|folder| Path::new(folder) == path)
    {
        return Ok(true);
    }
    let bound = docs::bound_root(tx.sql, &mission.project_id).map_err(|error| {
        tracing::error!(code = "checkout_binding_unreadable", project_id = %mission.project_id, %error, "a worktree cannot be compared with the project's repository");
        issue(IssueCode::Unsupported).with_reason("the project's repository binding cannot be read")
    })?;
    Ok(bound.is_some_and(|bound| bound == path))
}

/// The short name of the branch that `mark_code_ready` recorded.
fn marked_branch(tx: &Tx, lane_id: &str) -> Option<String> {
    let mark = tx.internal_ref().pipelining.mark(lane_id)?;
    let branch = mark.branch.as_deref()?;
    let short = branch.strip_prefix("refs/heads/").unwrap_or(branch);
    (!short.is_empty()).then(|| short.to_owned())
}
