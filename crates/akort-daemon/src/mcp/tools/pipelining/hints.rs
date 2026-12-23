//! What a speculative lane needs next, in the words the reconciler recorded.

use super::*;
use crate::plan_engine::pipelining::MAX_DETAIL_BYTES;

/// The rail cuts hints at this size, so they are built to fit.
pub(super) const MAX_HINT_BYTES: usize = 280;
/// Leaves room for the recorded action after the contract names.
const MAX_BUMP_PREFIX_BYTES: usize = 100;
const MAX_LISTED: usize = 5;
const RERUN: &str = "rerun reconcile_upstream";
const UNSHOWN: &str = "follow the detail in pipelining.upstreams, then rerun reconcile_upstream";

/// The hint while rerunning `reconcile_upstream` is what the lane needs.
pub(super) fn owed(state: &DaemonState, node_id: &str) -> Option<String> {
    let pipelining = &state.internal.pipelining;
    let deps: Vec<_> = pipelining.deps_of(node_id).collect();
    if deps.is_empty() || state.internal.nodes.get(node_id)?.done {
        return None;
    }
    if pipelining.moves.contains_key(node_id) {
        return Some(clip(format!(
            "lane {node_id} has an unfinished reconcile move: rerun to settle it"
        )));
    }
    let blocked = |unread: bool| {
        deps.iter().find_map(|(upstream, dep)| {
            let needs = needs_of(dep).filter(|needs| {
                needs.reason != ReconcileReason::ContractBumped && lane_unread(needs) == unread
            })?;
            let mark = pipelining.mark(upstream).map(|mark| mark.sha.as_str());
            Some(needs_hint(node_id, upstream, dep, mark, needs))
        })
    };
    let bumped = || {
        deps.iter().find_map(|(_, dep)| {
            let bumps = bumps_of(state, node_id, dep);
            let recorded =
                needs_of(dep).is_some_and(|needs| needs.reason == ReconcileReason::ContractBumped);
            (recorded || !bumps.is_empty()).then(|| bump_hint(node_id, dep, &bumps))
        })
    };
    // Any new commit acknowledges a bump on rerun, so the contract is named before another reason to commit.
    if let Some(hint) = blocked(true).or_else(bumped).or_else(|| blocked(false)) {
        return Some(hint);
    }
    deps.iter()
        .filter(|(_, dep)| !dep.state.settled())
        .find_map(|(upstream, dep)| {
            let final_sha = dep.final_sha.as_ref()?;
            Some(clip(format!(
                "{upstream} finished at {final_sha}: rerun to reconcile lane {node_id} with it"
            )))
        })
}

/// Whether the reconciler could not judge the lane at all, so no commit in it helps yet.
fn lane_unread(needs: &NeedsReconcile) -> bool {
    use ReconcileReason as R;
    matches!(
        needs.reason,
        R::WorktreeUnresolved
            | R::WorktreeDetached
            | R::RemoteWorktree
            | R::GitUnsupported
            | R::GitFailed
            | R::MoveInterrupted
    )
}

/// The verification of a reconciled lane without evidence; no call while it would be refused as it stands.
pub(super) fn verification(
    state: &DaemonState,
    node_id: &str,
    marked_tip: Option<&str>,
) -> Option<(String, Option<Value>)> {
    let meta = state.internal.nodes.get(node_id)?;
    if meta.done || meta.attestation.is_some() {
        return None;
    }
    let mut deps = state.internal.pipelining.deps_of(node_id);
    let reconciled = deps.find_map(|(_, dep)| {
        let moved_to = reconciled_sha(dep)?;
        Some(dep.proof.as_ref().map_or(moved_to, |proof| &proof.tip))
    })?;
    let tip = marked_tip.unwrap_or(reconciled);
    let Ok(bound) = plan_engine::review_gates::bound_pr(state, node_id) else {
        let hint = crate::mcp::tools::next_step::current_pr_unknown_hint(node_id);
        return Some((clip(hint), None));
    };
    let pr_head = bound
        .map(|pr| pr.head_sha.as_str())
        .filter(|head| !head.is_empty() && *head != tip);
    if let Some(pr_head) = pr_head {
        let hint = format!(
            "lane {node_id} is at {tip}, its PR still at {pr_head}: push the branch, then lane_verify with that head_sha, then request_review"
        );
        return Some((clip(hint), None));
    }
    if verify_baseline(state, node_id).is_none() {
        let hint = format!(
            "lane {node_id} is at {tip} without a computed baseline: lane_verify with that head_sha and baseline_ref=<commit its own changes start from>, then request_review"
        );
        return Some((clip(hint), None));
    }
    let hint = format!(
        "lane {node_id} reconciled at {tip}: push its branch if it has a PR, then lane_verify, then request_review"
    );
    let args = json!({ "action": "verify", "node_id": node_id, "head_sha": tip });
    Some((clip(hint), Some(args)))
}

fn bump_hint(lane: &str, dep: &SpeculativeDep, bumps: &[ContractBump]) -> String {
    let named: Vec<String> = bumps
        .iter()
        .map(|bump| format!("{} v{}->v{}", bump.name, bump.consumed, bump.published))
        .collect();
    let prefix = fit(&named, named.len() as u64, MAX_BUMP_PREFIX_BYTES, |named| {
        format!("adapt lane {lane} to contract {named}: ")
    })
    .unwrap_or_else(|| {
        let count = named.len();
        format!("adapt lane {lane} to {count} contracts in pipelining.upstreams: ")
    });
    let current = needs_of(dep).filter(|needs| {
        needs.reason == ReconcileReason::ContractBumped && needs.bumped_contracts == bumps
    });
    let Some(needs) = current else {
        return clip(format!(
            "{prefix}commit (git commit --allow-empty if it is compatible), then {RERUN}"
        ));
    };
    // A dep that is blocked as well reports that once the contract is acknowledged.
    let Some((own, _)) = needs.detail.split_once("; also ") else {
        return with_paths(&prefix, needs);
    };
    let action = recorded(own, MAX_HINT_BYTES.saturating_sub(prefix.len()));
    clip(format!("{prefix}{action}"))
}

pub(super) fn needs_hint(
    lane: &str,
    upstream: &str,
    dep: &SpeculativeDep,
    mark: Option<&str>,
    needs: &NeedsReconcile,
) -> String {
    use ReconcileReason as R;
    let sha = dep.final_sha.as_deref().or(mark).unwrap_or(&dep.base_sha);
    let short = truncate_utf8(sha, 12);
    let said = needs.detail.contains(RERUN);
    let render = |paths: &str| match needs.reason {
        R::Conflict => format!(
            "lane {lane} conflicts with {upstream} in {paths}: in its worktree run git merge {sha}, resolve only those paths, commit, then rerun"
        ),
        R::ContentFilter => format!(
            "a git content filter covers {paths}: in lane {lane}'s worktree run git merge {sha}, commit, then rerun"
        ),
        R::WorktreeCollision => {
            format!("untracked or ignored files block lane {lane}: move {paths} away, then rerun")
        }
        R::WorktreeDirty if !said => {
            format!("lane {lane}'s worktree is dirty: commit or move {paths}, then rerun")
        }
        // While the upstream is unfinished its current mark is newer than what the record may name.
        R::UpstreamNotContained if dep.final_sha.is_none() => format!(
            "lane {lane} does not contain {upstream}@{short}: in its worktree run git merge {sha}, commit, then rerun"
        ),
        R::FinalShaUnavailable => format!(
            "{upstream}'s final commit is not in the bound repository: run git fetch origin {sha}, then rerun for lane {lane}"
        ),
        R::WorktreeDetached => format!(
            "lane {lane}'s worktree has a detached HEAD: git switch to the lane's branch, then rerun"
        ),
        R::RemoteWorktree => {
            format!("lane {lane} is dispatched to another host: rerun after the dispatch settles")
        }
        R::GitUnsupported => format!(
            "the git on akortd's host is too old to reconcile lane {lane}: upgrade it to 2.40.0 or later, then rerun"
        ),
        R::GitFailed if !said => format!(
            "reconciling lane {lane} failed: rerun; if it fails again run git merge {sha} in its worktree, commit, rerun"
        ),
        R::ContractBumped
        | R::NoSafeBase
        | R::UpstreamNotContained
        | R::WorktreeUnresolved
        | R::WorktreeDirty
        | R::MoveInterrupted
        | R::GitFailed => with_paths(&format!("lane {lane}, {upstream}: "), needs),
    };
    let named = shown_paths(needs);
    fit(&named, needs.paths_total, MAX_HINT_BYTES, render)
        .unwrap_or_else(|| clip(render("the paths listed in pipelining.upstreams")))
}

/// `prefix`, the recorded way out, and as many of the recorded paths as still fit.
fn with_paths(prefix: &str, needs: &NeedsReconcile) -> String {
    let action = recorded(&needs.detail, MAX_HINT_BYTES.saturating_sub(prefix.len()));
    let rerun = if action.contains("rerun") {
        ""
    } else {
        ", then rerun"
    };
    let hint = format!("{prefix}{action}{rerun}");
    let named = shown_paths(needs);
    fit(&named, needs.paths_total, MAX_HINT_BYTES, |paths| {
        format!("{hint} (paths: {paths})")
    })
    .unwrap_or_else(|| clip(hint))
}

/// The record itself, else its last clauses that fit `room` and still say what to do.
fn recorded(detail: &str, room: usize) -> &str {
    // A record this long was cut, and its end is the part that says what to do.
    let whole = detail.len() + 3 < MAX_DETAIL_BYTES;
    if !whole {
        return UNSHOWN;
    }
    let clauses = ["; ", ": "]
        .into_iter()
        .flat_map(|end| detail.match_indices(end))
        .map(|(at, end)| &detail[at + end.len()..])
        .filter(|rest| rest.contains(RERUN) || rest.contains("edit_node("));
    std::iter::once(detail)
        .chain(clauses)
        .filter(|rest| rest.len() <= room)
        .max_by_key(|rest| rest.len())
        .unwrap_or(UNSHOWN)
}

fn shown_paths(needs: &NeedsReconcile) -> Vec<String> {
    needs.paths.iter().map(|path| shown(path)).collect()
}

/// Quotes a path that would otherwise be misread in a comma-separated line.
fn shown(path: &str) -> String {
    let misread = |c: char| c.is_whitespace() || c.is_control() || c == ',';
    if path.contains(misread) {
        format!("{path:?}")
    } else {
        path.to_owned()
    }
}

/// Renders with as many whole names as fit `limit`; a name is never cut.
pub(super) fn fit(
    names: &[String],
    total: u64,
    limit: usize,
    render: impl Fn(&str) -> String,
) -> Option<String> {
    (1..=names.len().min(MAX_LISTED)).rev().find_map(|count| {
        let mut list = names[..count].join(", ");
        let more = total.saturating_sub(count as u64);
        if more > 0 {
            list.push_str(&format!(" (+{more} more)"));
        }
        Some(render(&list)).filter(|hint| hint.len() <= limit)
    })
}

pub(super) fn clip(hint: String) -> String {
    truncate_utf8(&hint, MAX_HINT_BYTES).to_owned()
}

#[cfg(test)]
#[path = "hints_tests.rs"]
mod tests;
