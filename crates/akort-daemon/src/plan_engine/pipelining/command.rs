//! `mark_code_ready` and `reconcile_upstream`, and the off-lock tip read they share with `mark_done`.

use std::collections::{BTreeMap, BTreeSet};

use akort_proto::v1;
use tonic::Status;

use super::git::{GitError, RepoGit, needs};
use super::launch::LaunchKind;
use super::locate::{locator, resolve};
use super::{
    CodeReady, ContractBump, ExplicitRequest, Locator, NeedsReconcile, ReconcileReason,
    RepoBinding, gate, hooks, launch, store,
};
use crate::authz::CommandAction;
use crate::daemon::{
    Actor, Admission, AdmitFuture, AkortDaemon, Command, CommandIdentity, meta_identity,
};
use crate::error::{Rejection, gate_blocked, invalid, revision_conflict, unsupported};
use crate::mission::{expect_revision, meta};
use crate::plan_engine::review_gates::requires_pr;
use crate::plan_engine::{lane_pr, live_node, node_target, put_node};
use crate::state::DaemonState;
use crate::storage::{Accepted, Decision, Tx};

pub(crate) const COMMIT_MISSING: &str = "code_ready_commit_missing";
pub(crate) const BRANCH_MOVED: &str = "code_ready_branch_moved";
pub(crate) const BRANCH_UNRESOLVED: &str = "code_ready_branch_unresolved";
pub(crate) const GIT_FAILED: &str = "code_ready_git_failed";
/// Kind of the result ref of an accepted `reconcile_upstream`; its id is the intent key.
pub(crate) const RECONCILE_RESULT: &str = "plan_reconciles";

const NOT_BOUND: &str = "the node's project has no bound repository";

#[derive(Clone, PartialEq, prost::Message)]
pub struct MarkCodeReadyRequest {
    #[prost(message, optional, tag = "1")]
    pub meta: Option<v1::CommandMeta>,
    #[prost(string, tag = "2")]
    pub head_sha: String,
    #[prost(string, optional, tag = "3")]
    pub branch: Option<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ReconcileUpstreamRequest {
    #[prost(message, optional, tag = "1")]
    pub meta: Option<v1::CommandMeta>,
}

impl Command for MarkCodeReadyRequest {
    const METHOD: &'static str = "MarkCodeReadyRequest";

    fn identity(&self, env: &str) -> Result<CommandIdentity, Status> {
        meta_identity(self.meta.as_ref(), env)
    }

    fn decide(_tx: &mut Tx, _request: &Self) -> Decision {
        Err(unsupported())
    }

    fn auth_action(&self, _identity: &CommandIdentity) -> CommandAction {
        CommandAction::LaneComplete
    }

    fn admit<'a>(&'a self, daemon: &'a AkortDaemon, _actor: &'a Actor) -> Option<AdmitFuture<'a>> {
        Some(Box::pin(async move {
            Box::new(admit_code_ready(daemon, self).await) as Admission
        }))
    }

    fn decide_admitted(tx: &mut Tx, request: &Self, admission: Option<Admission>) -> Decision {
        match admission.and_then(|admission| admission.downcast().ok()) {
            Some(admitted) => decide_code_ready(tx, request, *admitted),
            None => Err(unsupported()),
        }
    }
}

impl Command for ReconcileUpstreamRequest {
    const METHOD: &'static str = "ReconcileUpstreamRequest";

    fn identity(&self, env: &str) -> Result<CommandIdentity, Status> {
        meta_identity(self.meta.as_ref(), env)
    }

    fn decide(_tx: &mut Tx, _request: &Self) -> Decision {
        Err(unsupported())
    }

    fn auth_action(&self, _identity: &CommandIdentity) -> CommandAction {
        CommandAction::LaneComplete
    }

    fn admit<'a>(&'a self, daemon: &'a AkortDaemon, _actor: &'a Actor) -> Option<AdmitFuture<'a>> {
        Some(Box::pin(async move {
            Box::new(read_tip(daemon, meta_node(&self.meta)).await) as Admission
        }))
    }

    fn decide_admitted(tx: &mut Tx, request: &Self, admission: Option<Admission>) -> Decision {
        match admission.and_then(|admission| admission.downcast().ok()) {
            Some(tip) => decide_reconcile(tx, request, *tip),
            None => Err(unsupported()),
        }
    }
}

/// The lane's branch tip read off-lock, with the binding and locator it was read, or failed to be read, through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TipAdmission {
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
    pub(super) fn is_current(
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

/// Why a commit cannot be marked; `kind` is the kind of the rejection's blocker ref.
#[derive(Debug, PartialEq, Eq)]
struct Refusal {
    kind: &'static str,
    detail: String,
}

impl From<NeedsReconcile> for Refusal {
    fn from(needs: NeedsReconcile) -> Self {
        let kind = match needs.reason {
            ReconcileReason::GitFailed | ReconcileReason::GitUnsupported => GIT_FAILED,
            _ => BRANCH_UNRESOLVED,
        };
        Self {
            kind,
            detail: needs.detail,
        }
    }
}

impl From<GitError> for Refusal {
    fn from(error: GitError) -> Self {
        NeedsReconcile::from(error).into()
    }
}

/// `branch` is `None` when only the linked PR can name it.
struct CodeReadyAdmission {
    repo: Option<RepoBinding>,
    branch: Result<Option<String>, Refusal>,
}

struct Inputs {
    repo: Option<RepoBinding>,
    locator: Option<Locator>,
    pr_branch: Option<String>,
}

/// An absent node reads as empty; `decide` then reports it.
fn meta_node(meta: &Option<v1::CommandMeta>) -> &str {
    meta.as_ref()
        .and_then(|meta| meta.target.as_ref())
        .and_then(|target| target.node_id.as_deref())
        .unwrap_or_default()
}

/// One consistent view of where the lane lives; writes nothing.
async fn inputs(daemon: &AkortDaemon, node_id: &str) -> Result<Inputs, String> {
    let node_id = node_id.to_owned();
    daemon
        .host(move |tx| {
            let state = tx.state();
            Ok(Inputs {
                repo: RepoBinding::current(tx, &node_id)?,
                locator: state
                    .get::<v1::PlanNode>(&node_id)
                    .and_then(|node| locator(state, node)),
                pr_branch: lane_pr(state, &node_id)
                    .map(|pr| pr.branch.clone())
                    .filter(|branch| !branch.is_empty()),
            })
        })
        .await
        .map_err(|status| status.to_string())?
        .map_err(|rejection| format!("{:?}", rejection.code()))
}

async fn admit_code_ready(
    daemon: &AkortDaemon,
    request: &MarkCodeReadyRequest,
) -> CodeReadyAdmission {
    let refused = |repo, kind, detail| CodeReadyAdmission {
        repo,
        branch: Err(Refusal { kind, detail }),
    };
    let inputs = match inputs(daemon, meta_node(&request.meta)).await {
        Ok(inputs) => inputs,
        Err(error) => {
            let detail = format!("cannot read the repository binding: {error}");
            return refused(None, GIT_FAILED, detail);
        }
    };
    let Some(repo) = inputs.repo else {
        return refused(None, COMMIT_MISSING, NOT_BOUND.to_owned());
    };
    let branch = match RepoGit::open(&repo.repo_root).await {
        Ok(git) => marked_branch(&git, request, inputs.pr_branch).await,
        Err(error) => Err(error.into()),
    };
    CodeReadyAdmission {
        repo: Some(repo),
        branch,
    }
}

/// Checks that the commit exists and finds the branch whose tip it is.
async fn marked_branch(
    git: &RepoGit,
    request: &MarkCodeReadyRequest,
    pr_branch: Option<String>,
) -> Result<Option<String>, Refusal> {
    let head = request.head_sha.as_str();
    // An abbreviated or tag id resolves to another id, so equality also demands the full commit id.
    if git.commit(head).await?.as_deref() != Some(head) {
        return Err(Refusal {
            kind: COMMIT_MISSING,
            detail: format!("the bound repository has no commit {head:?}"),
        });
    }
    if let Some(branch) = &request.branch {
        return branch_at(git, branch, head).await.map(Some);
    }
    let checked_out: BTreeSet<String> = git
        .worktrees()
        .await?
        .into_iter()
        .filter(|entry| entry.head == head)
        .filter_map(|entry| entry.branch)
        .collect();
    if checked_out.len() == 1 {
        return Ok(checked_out.into_iter().next());
    }
    let Some(branch) = pr_branch else {
        return Ok(None);
    };
    match branch_at(git, &branch, head).await {
        Err(refusal) if refusal.kind == BRANCH_UNRESOLVED => {
            tracing::warn!(%branch, detail = %refusal.detail,
                "the linked PR's branch is not in the bound repository; the mark records no branch");
            Ok(None)
        }
        found => found.map(Some),
    }
}

async fn branch_at(git: &RepoGit, branch: &str, head: &str) -> Result<String, Refusal> {
    let lane = resolve(git, Some(&Locator::Branch(branch.to_owned()))).await?;
    if lane.tip == head {
        return Ok(lane.branch);
    }
    Err(Refusal {
        kind: BRANCH_MOVED,
        detail: format!("branch {:?} is at {}, not {head}", lane.branch, lane.tip),
    })
}

/// The live, unfinished node, at the caller's revision when one is given.
fn open_node(
    tx: &Tx,
    request_meta: &Option<v1::CommandMeta>,
) -> Result<(String, v1::PlanNode), Rejection> {
    let node_id = node_target(request_meta)?;
    let node = live_node(tx, &node_id)?;
    let done = tx
        .internal_ref()
        .nodes
        .get(&node_id)
        .is_some_and(|meta| meta.done);
    if done {
        let blocking = tx.make_ref("plan_nodes", &node_id, node.revision);
        return Err(gate_blocked(blocking, 1));
    }
    if meta(request_meta)?.expected_revision != 0 {
        expect_revision(request_meta, node.revision)?;
    }
    Ok((node_id, node))
}

fn decide_code_ready(
    tx: &mut Tx,
    request: &MarkCodeReadyRequest,
    admission: CodeReadyAdmission,
) -> Decision {
    let (node_id, node) = open_node(tx, &request.meta)?;
    if akort_proto::validate_git_sha("head_sha", &request.head_sha).is_err() {
        return Err(invalid());
    }
    if RepoBinding::current(tx, &node_id)? != admission.repo {
        return Err(revision_conflict(node.revision));
    }
    let branch = admission.branch.and_then(|branch| {
        if branch.is_none() && !requires_pr(&node) {
            return Err(Refusal {
                kind: BRANCH_UNRESOLVED,
                detail: "no single worktree or linked PR branch is at head_sha".to_owned(),
            });
        }
        Ok(branch)
    });
    let branch = branch.map_err(|refusal| {
        tracing::warn!(node = %node_id, kind = refusal.kind, detail = %refusal.detail,
            "mark_code_ready refused");
        gate_blocked(tx.make_ref(refusal.kind, &node_id, node.revision), 1)
    })?;
    let mark = CodeReady {
        code_ready: true,
        sha: request.head_sha.clone(),
        branch,
        final_sha: None,
    };
    if tx.internal_ref().pipelining.mark(&node_id) == Some(&mark) {
        let result = tx.make_ref("plan_nodes", &node_id, node.revision);
        return Ok(Accepted::completed(node.revision, Some(result)));
    }
    store::put_mark(tx, &node_id, mark)?;
    let revision = put_node(tx, node);
    launch::record(tx, &node_id, LaunchKind::Late)?;
    if has_deps(tx.state(), &node_id) {
        hooks::enqueue(tx, &node_id, None);
    }
    let result = tx.make_ref("plan_nodes", &node_id, revision);
    Ok(Accepted::completed(revision, Some(result)))
}

fn has_deps(state: &DaemonState, node_id: &str) -> bool {
    let mut deps = state.internal.pipelining.deps_of(node_id);
    deps.next().is_some()
}

fn bump_vector(state: &DaemonState, node_id: &str) -> BTreeMap<String, Vec<ContractBump>> {
    let deps = state.internal.pipelining.deps_of(node_id);
    deps.map(|(id, dep)| (id.to_owned(), gate::live_bumps(state, node_id, dep)))
        .filter(|(_, bumps)| !bumps.is_empty())
        .collect()
}

fn decide_reconcile(
    tx: &mut Tx,
    request: &ReconcileUpstreamRequest,
    admission: TipAdmission,
) -> Decision {
    let (node_id, node) = open_node(tx, &request.meta)?;
    if admission == TipAdmission::NotNeeded {
        return Err(unsupported());
    }
    let repo = RepoBinding::current(tx, &node_id)?;
    if !admission.is_current(repo.as_ref(), locator(tx.state(), &node).as_ref()) {
        return Err(revision_conflict(node.revision));
    }
    let tip = match admission {
        TipAdmission::Tip { tip, .. } => Some(tip),
        TipAdmission::Unresolved { needs, .. } => {
            tracing::warn!(node = %node_id, reason = ?needs.reason, detail = %needs.detail,
                "reconcile_upstream could not read the lane's tip");
            None
        }
        TipAdmission::NotNeeded => return Err(unsupported()),
    };
    launch::record(tx, &node_id, LaunchKind::Late)?;
    if !has_deps(tx.state(), &node_id) {
        let result = tx.make_ref("plan_nodes", &node_id, node.revision);
        return Ok(Accepted::completed(node.revision, Some(result)));
    }
    let bumps = bump_vector(tx.state(), &node_id);
    let key = hooks::enqueue(tx, &node_id, Some(ExplicitRequest { tip, bumps }));
    let result = tx.make_ref(RECONCILE_RESULT, &key, 0);
    Ok(Accepted::intent(node.revision, Some(result)))
}

/// Shared by `mark_done` and `reconcile_upstream`.
pub(crate) async fn read_tip(daemon: &AkortDaemon, node_id: &str) -> TipAdmission {
    let Inputs { repo, locator, .. } = match inputs(daemon, node_id).await {
        Ok(inputs) => inputs,
        Err(error) => {
            tracing::warn!(node = %node_id, %error, "cannot read the repository binding");
            let detail = format!("cannot read the repository binding: {error}");
            return TipAdmission::Unresolved {
                repo: None,
                locator: None,
                needs: unresolved(&detail),
            };
        }
    };
    match lane_tip(repo.as_ref(), locator.as_ref()).await {
        Ok((repo, locator, tip)) => TipAdmission::Tip { repo, locator, tip },
        Err(needs) => TipAdmission::Unresolved {
            repo,
            locator,
            needs,
        },
    }
}

fn unresolved(detail: &str) -> NeedsReconcile {
    needs(ReconcileReason::WorktreeUnresolved, detail, Vec::new())
}

async fn lane_tip(
    repo: Option<&RepoBinding>,
    locator: Option<&Locator>,
) -> Result<(RepoBinding, Locator, String), NeedsReconcile> {
    let repo = repo.ok_or_else(|| unresolved(NOT_BOUND))?;
    let git = RepoGit::open(&repo.repo_root).await?;
    let lane = resolve(&git, locator).await?;
    let locator = locator.ok_or_else(|| unresolved("the lane has no locator"))?;
    Ok((repo.clone(), locator.clone(), lane.tip))
}

pub(crate) async fn admit_mark_done(
    daemon: &AkortDaemon,
    _actor: &Actor,
    request: &v1::MarkDoneRequest,
) -> TipAdmission {
    let node_id = meta_node(&request.meta);
    let needed = daemon.read(|state| {
        state
            .get::<v1::PlanNode>(node_id)
            .is_some_and(|node| gate::needs_local_tip(state, node))
    });
    if needed {
        read_tip(daemon, node_id).await
    } else {
        TipAdmission::NotNeeded
    }
}

#[cfg(test)]
#[path = "command_tests.rs"]
mod tests;
