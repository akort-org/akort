//! The states of an agent's worktree: every change is one fenced transaction, with no git and no file access.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use akort_daemon_kernel::fsutil::strip_windows_verbatim;
use akort_daemon_kernel::session::{HandleState, list_for_agent};
use akort_daemon_mission::mission::checkout::{CHECKOUT, notice, wanted};
use akort_daemon_workspace::design::gate::roots_in_use;
use akort_proto::v1;

use crate::error::{Rejection, invalid};
use crate::plan_engine::put_node;
use crate::state::{AgentCheckout, AgentMeta, CheckoutOrigin, CheckoutState, agent_state};
use crate::storage::Tx;

#[cfg(test)]
mod tests;

/// How long an ended agent keeps its worktree while its mission is not archived.
const RETAIN_MS: i64 = 24 * 60 * 60 * 1000;

#[derive(Debug, Clone)]
pub(crate) struct Job {
    pub owner: String,
    pub mission_id: String,
    pub project_id: String,
    pub checkout: AgentCheckout,
}

pub(crate) struct Plan {
    pub path: PathBuf,
    pub cwd: PathBuf,
    pub bound_root: PathBuf,
    pub branch: String,
    pub base_sha: String,
    pub base_branch: Option<String>,
}

#[derive(Default)]
pub(crate) struct Created {
    pub uncommitted: usize,
    pub submodules: bool,
    pub filters: bool,
    /// The commit checked out in the new worktree; `None` when it could not be read.
    pub head: Option<String>,
}

/// Where the source HEAD is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Source {
    ProjectHead,
    Folder { path: PathBuf },
    Commit { sha: String, branch: String },
    Wait,
    Refused { reason: String },
}

/// `Removed` and wanted becomes `Provisioning`; then every Provisioning and Removing checkout, owner order.
pub(crate) fn due(tx: &mut Tx) -> Result<Vec<Job>, Rejection> {
    let wanted = wanted_owners(tx);
    let returning = jobs(tx, |owner, checkout| {
        checkout.state == CheckoutState::Removed && wanted.contains(owner)
    });
    for job in returning {
        let mut checkout = job.checkout;
        enter(&mut checkout, CheckoutState::Provisioning);
        store(tx, &job.owner, checkout);
    }
    Ok(jobs(tx, |_, checkout| {
        matches!(
            checkout.state,
            CheckoutState::Provisioning | CheckoutState::Removing
        )
    }))
}

/// Ready, not adopted, not wanted, and archived mission or ended >= 24 h ago. State only.
pub(crate) fn candidates(tx: &Tx) -> Vec<Job> {
    let wanted = wanted_owners(tx);
    jobs(tx, |owner, checkout| {
        why_it_stays(tx, owner, checkout, wanted.contains(owner)).is_none()
    })
}

/// Where the worktree of `job` starts from.
pub(crate) fn source(tx: &Tx, job: &Job) -> Source {
    let CheckoutOrigin::Agent(agent_id) = &job.checkout.origin else {
        return Source::ProjectHead;
    };
    let refused = |reason: String| Source::Refused { reason };
    let agents = &tx.internal_ref().agents;
    let Some(meta) = agents.get(agent_id) else {
        return refused(format!(
            "agent {agent_id}, whose folder it starts from, is unknown"
        ));
    };
    let folder_owner = match (&meta.checkout, &meta.checkout_from) {
        (Some(_), _) => agent_id,
        (None, Some(owner)) => owner,
        (None, None) => return Source::ProjectHead,
    };
    if *folder_owner == job.owner {
        return refused(format!(
            "agent {folder_owner} would start from its own worktree"
        ));
    }
    let Some(checkout) = checkout_of(tx, folder_owner) else {
        return refused(format!(
            "agent {folder_owner}, whose worktree it starts from, has none"
        ));
    };
    match checkout.state {
        CheckoutState::Ready => Source::Folder {
            path: PathBuf::from(&checkout.cwd),
        },
        CheckoutState::Provisioning | CheckoutState::Removing => Source::Wait,
        CheckoutState::Removed => match &checkout.tip_sha {
            Some(sha) => Source::Commit {
                sha: sha.clone(),
                branch: checkout.branch.clone(),
            },
            None => refused(format!(
                "the worktree of agent {folder_owner} was removed and its last commit is not recorded"
            )),
        },
        CheckoutState::Failed => refused(format!(
            "the worktree of agent {folder_owner} failed: {}",
            checkout.error.as_deref().unwrap_or("no reason was given")
        )),
    }
}

/// Stores where the worktree goes; the branch and the base are written once, so a later base never replaces them.
pub(crate) fn store_plan(
    tx: &mut Tx,
    owner: &str,
    generation: u64,
    plan: Plan,
) -> Result<bool, Rejection> {
    let Some(mut checkout) = current(tx, owner, generation, &[CheckoutState::Provisioning]) else {
        return Ok(false);
    };
    checkout.path = utf8(&plan.path)?;
    checkout.cwd = utf8(&plan.cwd)?;
    checkout.bound_root = utf8(&plan.bound_root)?;
    if checkout.branch.is_empty() {
        checkout.branch = plan.branch;
    }
    if checkout.base_sha.is_none() {
        checkout.base_sha = Some(plan.base_sha);
        checkout.base_branch = plan.base_branch;
    }
    store(tx, owner, checkout);
    Ok(true)
}

/// `Provisioning -> Ready`: its lanes, its waiting Sends, the agent and its parent hear of it.
pub(crate) fn ready(
    tx: &mut Tx,
    owner: &str,
    generation: u64,
    created: Created,
) -> Result<bool, Rejection> {
    let Some(mut checkout) = current(tx, owner, generation, &[CheckoutState::Provisioning]) else {
        return Ok(false);
    };
    if [&checkout.path, &checkout.cwd, &checkout.branch]
        .iter()
        .any(|stored| stored.is_empty())
        || checkout.base_sha.is_none()
    {
        tracing::error!(code = "checkout_plan_missing", %owner, generation, "a worktree without a stored plan cannot become ready");
        return Err(
            invalid().with_reason("the worktree has no stored folder, branch and base commit")
        );
    }
    let news = News::of(&checkout, &created);
    enter(&mut checkout, CheckoutState::Ready);
    checkout.was_ready = true;
    checkout.tip_sha = None;
    checkout.error = None;
    checkout.kept = None;
    let key = format!("checkout_ready:{owner}:{}", checkout.generation);
    let path = checkout.path.clone();
    store(tx, owner, checkout);
    name_on_lanes(tx, owner, &path);
    tx.wake_outbox();
    tx.wake(CHECKOUT);
    notice::tell(tx, owner, &key, &news.to_agent)?;
    if let Some(what) = news.to_parent {
        tell_parent(tx, owner, &key, &what)?;
    }
    Ok(true)
}

/// `Provisioning -> Failed`; the claim gate ends the agent, not this.
pub(crate) fn failed(
    tx: &mut Tx,
    owner: &str,
    generation: u64,
    error: &str,
) -> Result<bool, Rejection> {
    let Some(mut checkout) = current(tx, owner, generation, &[CheckoutState::Provisioning]) else {
        return Ok(false);
    };
    let error = notice::clean(error);
    tracing::warn!(code = "checkout_failed", %owner, generation, %error, "an agent has no worktree");
    enter(&mut checkout, CheckoutState::Failed);
    checkout.error = Some(error.clone());
    store(tx, owner, checkout);
    tx.wake_outbox();
    tx.wake(CHECKOUT);
    let label = format!("This agent has no worktree: {error}");
    notice::mark(tx, owner, &label)?;
    Ok(true)
}

/// Records why a Ready checkout stays, or returns a Removing one to Ready.
pub(crate) fn keep(
    tx: &mut Tx,
    owner: &str,
    generation: u64,
    reason: &str,
) -> Result<bool, Rejection> {
    let states = [CheckoutState::Ready, CheckoutState::Removing];
    let Some(mut checkout) = current(tx, owner, generation, &states) else {
        return Ok(false);
    };
    let reason = notice::clean(reason);
    let is_news = checkout.kept.as_deref() != Some(reason.as_str());
    let returns = checkout.state == CheckoutState::Removing;
    if returns {
        enter(&mut checkout, CheckoutState::Ready);
        checkout.tip_sha = None;
    }
    if is_news || returns {
        checkout.kept = Some(reason.clone());
        store(tx, owner, checkout);
    }
    if returns {
        tx.wake_outbox();
        tx.wake(CHECKOUT);
    }
    if is_news {
        notice::mark(tx, owner, &format!("The worktree was kept: {reason}"))?;
    }
    Ok(true)
}

/// `Ready -> Removing`; the new generation, or None when it may not go.
pub(crate) fn reserve(tx: &mut Tx, owner: &str, generation: u64) -> Result<Option<u64>, Rejection> {
    let Some(mut checkout) = current(tx, owner, generation, &[CheckoutState::Ready]) else {
        return Ok(None);
    };
    let is_wanted = still_wanted(tx, owner);
    let refusal = match why_it_stays(tx, owner, &checkout, is_wanted) {
        Some(why) => Some(why),
        None if session_open(tx, owner) => Some("a session of it is open or cannot be ruled out"),
        None if holds_a_root(&checkout, &roots_in_use(tx)?) => Some("a design needs the folder"),
        None => None,
    };
    if let Some(why) = refusal {
        tracing::info!(code = "checkout_not_reserved", %owner, generation, why, "the worktree stays");
        return Ok(None);
    }
    enter(&mut checkout, CheckoutState::Removing);
    let reserved = checkout.generation;
    store(tx, owner, checkout);
    Ok(Some(reserved))
}

/// Stores the commit the branch is at, before anything is deleted.
pub(crate) fn store_tip(
    tx: &mut Tx,
    owner: &str,
    generation: u64,
    tip: &str,
) -> Result<bool, Rejection> {
    let Some(mut checkout) = current(tx, owner, generation, &[CheckoutState::Removing]) else {
        return Ok(false);
    };
    checkout.tip_sha = Some(tip.to_owned());
    store(tx, owner, checkout);
    Ok(true)
}

pub(crate) fn still_wanted(tx: &Tx, owner: &str) -> bool {
    wanted(tx.state(), owner)
}

/// `Removed`, or `Provisioning` when wanted again. Keeps `tip_sha`, `base_sha`, `base_branch` and `branch`.
pub(crate) fn removed(tx: &mut Tx, owner: &str, generation: u64) -> Result<bool, Rejection> {
    let Some(mut checkout) = current(tx, owner, generation, &[CheckoutState::Removing]) else {
        return Ok(false);
    };
    if checkout.tip_sha.is_none() {
        tracing::error!(code = "checkout_tip_missing", %owner, generation, "a removal without its stored commit is not recorded; it starts over");
        return Ok(false);
    }
    let next = match still_wanted(tx, owner) {
        true => CheckoutState::Provisioning,
        false => CheckoutState::Removed,
    };
    enter(&mut checkout, next);
    checkout.kept = None;
    let gone = (next == CheckoutState::Removed).then(|| checkout.path.clone());
    store(tx, owner, checkout);
    tx.wake(CHECKOUT);
    if let Some(path) = gone {
        clear_on_lanes(tx, &path);
    }
    Ok(true)
}

fn checkout_of<'t>(tx: &'t Tx, owner: &str) -> Option<&'t AgentCheckout> {
    tx.internal_ref().agents.get(owner)?.checkout.as_ref()
}

/// The checkout while it is still what the worker started from.
fn current(
    tx: &Tx,
    owner: &str,
    generation: u64,
    states: &[CheckoutState],
) -> Option<AgentCheckout> {
    let found = checkout_of(tx, owner);
    let matching = found
        .filter(|checkout| checkout.generation == generation && states.contains(&checkout.state));
    if matching.is_none() {
        let now = found.map(|checkout| (checkout.state, checkout.generation));
        tracing::info!(code = "checkout_result_stale", %owner, generation, ?now, "the worktree has moved on; nothing is written");
    }
    matching.cloned()
}

fn enter(checkout: &mut AgentCheckout, state: CheckoutState) {
    checkout.state = state;
    checkout.generation += 1;
}

fn store(tx: &mut Tx, owner: &str, checkout: AgentCheckout) {
    if let Some(meta) = tx.internal().agents.get_mut(owner) {
        meta.checkout = Some(checkout);
    }
}

fn jobs(tx: &Tx, pick: impl Fn(&str, &AgentCheckout) -> bool) -> Vec<Job> {
    let agents = tx.internal_ref().agents.iter();
    agents
        .filter_map(|(owner, meta)| {
            let checkout = meta.checkout.as_ref()?;
            pick(owner, checkout).then(|| job(tx, owner, meta, checkout))
        })
        .collect()
}

fn job(tx: &Tx, owner: &str, meta: &AgentMeta, checkout: &AgentCheckout) -> Job {
    let mission = tx.get::<v1::Mission>(&meta.mission_id);
    if mission.is_none() {
        tracing::warn!(code = "checkout_mission_missing", %owner, mission_id = %meta.mission_id, "a worktree has no project");
    }
    Job {
        owner: owner.to_owned(),
        mission_id: meta.mission_id.clone(),
        project_id: mission.map_or_else(String::new, |mission| mission.project_id.clone()),
        checkout: checkout.clone(),
    }
}

/// `wanted` for every owner in one pass; asking it per checkout would read all agents each time.
fn wanted_owners(tx: &Tx) -> BTreeSet<String> {
    use v1::AgentState::{Done, Failed, Stopped};
    let agents = tx.internal_ref().agents.iter();
    let live = agents.filter(|(agent_id, _)| {
        tx.get::<v1::Agent>(agent_id)
            .is_some_and(|agent| !matches!(agent_state(agent), Some(Done | Failed | Stopped)))
    });
    live.flat_map(|(agent_id, meta)| [Some(agent_id), meta.checkout_from.as_ref()])
        .flatten()
        .cloned()
        .collect()
}

/// Why the stored state alone keeps this checkout; `None` makes it a candidate.
fn why_it_stays(
    tx: &Tx,
    owner: &str,
    checkout: &AgentCheckout,
    is_wanted: bool,
) -> Option<&'static str> {
    if checkout.state != CheckoutState::Ready {
        return Some("it is not ready");
    }
    if checkout.adopted {
        return Some("it was not created by Akort");
    }
    if is_wanted {
        return Some("an agent still uses it");
    }
    let Some(meta) = tx.internal_ref().agents.get(owner) else {
        return Some("its agent is unknown");
    };
    let mission = tx.get::<v1::Mission>(&meta.mission_id);
    if mission.is_some_and(|mission| mission.archived) {
        return None;
    }
    let Some(ended_at_ms) = meta.ended_at_ms else {
        tracing::warn!(code = "checkout_end_time_missing", %owner, "the worktree stays until its mission is archived");
        return Some("nobody recorded when its agent ended");
    };
    let ended_for = tx.now.timestamp_millis().saturating_sub(ended_at_ms);
    (ended_for < RETAIN_MS).then_some("its agent ended less than 24 hours ago")
}

/// Whether the owner or a sharer has a session that may run in the folder; one that cannot be read counts as open.
fn session_open(tx: &Tx, owner: &str) -> bool {
    let agents = tx.internal_ref().agents.iter();
    let mut users = agents
        .filter(|(id, meta)| *id == owner || meta.checkout_from.as_deref() == Some(owner))
        .map(|(id, _)| id);
    users.any(|agent_id| match list_for_agent(tx.sql(), agent_id) {
        Ok(handles) => handles.iter().any(|handle| may_run(handle.state)),
        Err(error) => {
            tracing::warn!(code = "checkout_sessions_unreadable", %owner, %agent_id, %error, "the worktree stays: its sessions cannot be read");
            true
        }
    })
}

fn may_run(state: HandleState) -> bool {
    match state {
        HandleState::Warm
        | HandleState::Hibernating
        | HandleState::Resuming
        | HandleState::RecoveryHold => true,
        HandleState::Hibernated | HandleState::Closed => false,
    }
}

fn holds_a_root(checkout: &AgentCheckout, roots: &BTreeSet<PathBuf>) -> bool {
    let path = strip_windows_verbatim(Path::new(&checkout.path));
    let cwd = strip_windows_verbatim(Path::new(&checkout.cwd));
    roots
        .iter()
        .any(|root| *root == cwd || root.starts_with(&path))
}

fn utf8(path: &Path) -> Result<String, Rejection> {
    path.to_str().map(str::to_owned).ok_or_else(|| {
        tracing::warn!(code = "checkout_path_not_utf8", path = %path.display(), "a worktree folder cannot be recorded");
        invalid().with_reason(&format!("the folder {} is not valid UTF-8", path.display()))
    })
}

/// Sets no `structural_revision`: the step is the same, and a new one would reopen its design and reviews.
fn name_on_lanes(tx: &mut Tx, owner: &str, path: &str) {
    let lanes: Vec<v1::PlanNode> = tx
        .rows::<v1::PlanNode>()
        .values()
        .filter(|node| {
            node.owner == owner
                && node.kind == Some(v1::PlanNodeKind::Lane as i32)
                && node.worktree_ref.is_none()
        })
        .cloned()
        .collect();
    for mut lane in lanes {
        lane.worktree_ref = Some(tx.make_ref("worktree", path, 0));
        put_node(tx, lane);
    }
}

/// Whoever owns the lane now: a folder that is gone must not hide its branch. No `structural_revision` here either.
fn clear_on_lanes(tx: &mut Tx, path: &str) {
    let lanes: Vec<v1::PlanNode> = tx
        .rows::<v1::PlanNode>()
        .values()
        .filter(|node| {
            let worktree = node.worktree_ref.as_ref();
            node.kind == Some(v1::PlanNodeKind::Lane as i32)
                && worktree
                    .is_some_and(|worktree| worktree.kind == "worktree" && worktree.id == path)
        })
        .cloned()
        .collect();
    for mut lane in lanes {
        lane.worktree_ref = None;
        put_node(tx, lane);
    }
}

fn tell_parent(tx: &mut Tx, owner: &str, key: &str, what: &str) -> Result<(), Rejection> {
    let Some(agent) = tx.get::<v1::Agent>(owner) else {
        return Ok(());
    };
    let Some(parent_id) = agent.parent_id.clone() else {
        return Ok(());
    };
    let text = format!("{} (agent {owner}): {what}", agent.title);
    notice::tell(tx, &parent_id, key, &text)
}

/// What a worktree that just became ready means for its agent and the parent.
struct News {
    to_agent: String,
    to_parent: Option<String>,
}

impl News {
    /// `checkout` as it was before it became ready.
    fn of(checkout: &AgentCheckout, created: &Created) -> Self {
        let AgentCheckout { cwd, branch, .. } = checkout;
        let left_out = left_out(created);
        let with = |text: String| match &left_out {
            Some(left_out) => format!("{text} {left_out}"),
            None => text,
        };
        if checkout.adopted {
            let text = format!("You work in the existing worktree {cwd} on branch {branch}.");
            return Self {
                to_agent: with(text),
                to_parent: None,
            };
        }
        match (checkout.was_ready, &checkout.tip_sha) {
            (true, Some(tip)) => Self {
                to_agent: with(format!(
                    "Your worktree {cwd} was removed after your work had ended, and was created again from branch {branch} at commit {tip}."
                )),
                to_parent: None,
            },
            (true, None) => {
                let at = match &created.head {
                    Some(head) => format!("at commit {head}"),
                    None => {
                        tracing::warn!(code = "checkout_head_unknown", %branch, "a worktree was created again and its commit could not be read");
                        "(its commit could not be read)".to_owned()
                    }
                };
                let text = format!(
                    "the worktree was deleted and was created again from branch {branch} {at}; uncommitted changes are lost."
                );
                Self {
                    to_agent: with(format!("{cwd}: {text}")),
                    to_parent: Some(text),
                }
            }
            (false, _) => {
                let base = checkout.base_sha.as_deref().unwrap_or_default();
                Self {
                    to_agent: with(format!(
                        "You work in your own worktree {cwd} on branch {branch}, created from commit {base}."
                    )),
                    to_parent: left_out
                        .as_ref()
                        .map(|left_out| format!("its new worktree is ready. {left_out}")),
                }
            }
        }
    }
}

fn left_out(created: &Created) -> Option<String> {
    let mut parts = Vec::new();
    match created.uncommitted {
        0 => {}
        1 => parts.push("1 uncommitted file of the source folder is not included.".to_owned()),
        count => parts.push(format!(
            "{count} uncommitted files of the source folder are not included."
        )),
    }
    if created.submodules {
        parts.push("The repository has submodules; their folders are empty.".to_owned());
    }
    if created.filters {
        parts.push(
            "The repository uses content filters such as Git LFS; those files are pointers."
                .to_owned(),
        );
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}
