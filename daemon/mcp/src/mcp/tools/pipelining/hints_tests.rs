use akort_daemon_plan_engine::plan_engine::pipelining::{
    BumpObservation, CodeReady, Move, Plan, Proof,
};

use super::super::tests::{N, P, dep, needs, pipelining, sha, state_with};
use super::*;
use crate::state::{Attestation, NodeDesignAdoption};

/// Details as the reconciler writes them today.
fn rewritten(observed: &str) -> String {
    format!(
        "contract api v1->v2: lane commit {} does not descend from {observed}, where the bump was first seen; git merge -s ours {observed} restores that, then rerun reconcile_upstream",
        sha('6')
    )
}

fn unsafe_base(final_sha: &str) -> String {
    format!(
        "no safe merge base with {final_sha}, the final commit of {P}: git merge {final_sha} can silently bring back files upstream deleted; merge it in the lane, check git diff {final_sha} HEAD before committing further, then rerun reconcile_upstream"
    )
}

fn blocked(reason: ReconcileReason, detail: &str, paths: &[&str]) -> SpeculativeDep {
    let mut record = needs(reason, paths);
    if let ReconcileState::NeedsReconcile(needs) = &mut record {
        needs.detail = detail.to_owned();
        if reason != ReconcileReason::ContractBumped {
            needs.bumped_contracts.clear();
        }
    }
    dep(record, Some(sha('2')))
}

fn hint(state: &DaemonState) -> String {
    let (hint, args) = lane_step(state, N).expect("a step");
    let rerun = json!({ "action": "reconcile_upstream", "node_id": N });
    assert_eq!(args, rerun);
    assert!(hint.len() <= MAX_HINT_BYTES, "{hint}");
    hint
}

fn hint_of(dep: SpeculativeDep) -> String {
    hint(&state_with(N, vec![(P, dep)]))
}

#[test]
fn hints_name_exact_paths_commits_and_versions() {
    let paths = ["src/a.rs", "d ir/b.rs"];
    let conflict = hint_of(blocked(ReconcileReason::Conflict, "detail", &paths));
    assert!(conflict.contains(r#"src/a.rs, "d ir/b.rs""#), "{conflict}");
    assert!(conflict.contains(&format!("git merge {}", sha('2'))));
    let bumped = hint_of(blocked(ReconcileReason::ContractBumped, "detail", &[]));
    let named = "adapt lane lane-n to contract api v1->v2: ";
    assert!(bumped.starts_with(named), "{bumped}");
    let detail = unsafe_base(&sha('2'));
    let merge = hint_of(blocked(ReconcileReason::NoSafeBase, &detail, &[]));
    assert!(merge.contains("silently bring back files upstream deleted"));
    assert!(merge.contains(&format!("git diff {} HEAD", sha('2'))));

    let finished = dep(ReconcileState::None, Some(sha('2')));
    assert!(hint_of(finished).starts_with("lane-p finished at 2222"));
    let waiting = state_with(N, vec![(P, dep(ReconcileState::None, None))]);
    assert_eq!(lane_step(&waiting, N), None);
}

#[test]
fn a_rewritten_history_is_restored_not_committed_on_again() {
    let mut dep = blocked(ReconcileReason::ContractBumped, &rewritten(&sha('5')), &[]);
    dep.bump = Some(BumpObservation {
        bumps: Vec::new(),
        observed_tip: sha('5'),
    });
    let restore = hint_of(dep.clone());
    let merge = format!("git merge -s ours {}", sha('5'));
    assert!(restore.contains(&merge), "{restore}");
    assert!(restore.contains("contract api v1->v2"), "{restore}");
    assert!(!restore.contains("--allow-empty"), "{restore}");

    let ReconcileState::NeedsReconcile(needs) = &mut dep.state else {
        unreachable!()
    };
    needs.detail.push_str("; also the lane conflicts with it");
    needs.paths = vec!["src/a.rs".into()];
    let joined = hint_of(dep);
    assert!(joined.contains(&merge), "{joined}");
    assert!(
        !joined.contains("conflicts"),
        "one step at a time: {joined}"
    );
}

#[test]
fn a_record_overtaken_by_a_newer_contract_is_not_repeated() {
    let mut dep = blocked(ReconcileReason::ContractBumped, &rewritten(&sha('5')), &[]);
    let ReconcileState::NeedsReconcile(needs) = &dep.state else {
        unreachable!()
    };
    let newer = ContractBump {
        published: 3,
        ..needs.bumped_contracts[0].clone()
    };
    let current = bump_hint(N, &dep, &needs.bumped_contracts);
    assert!(current.contains("-s ours"), "{current}");
    let overtaken = bump_hint(N, &dep, std::slice::from_ref(&newer));
    assert!(overtaken.contains("api v1->v3"), "{overtaken}");
    assert!(!overtaken.contains("-s ours"), "{overtaken}");
    dep.state = ReconcileState::None;
    assert_eq!(bump_hint(N, &dep, &[newer]), overtaken);
}

#[test]
fn an_unfinished_upstream_is_merged_from_its_current_mark() {
    let mut gone = blocked(ReconcileReason::UpstreamNotContained, "detail", &[]);
    gone.final_sha = None;
    let mut state = state_with(N, vec![(P, gone)]);
    let unmarked = hint(&state);
    assert!(unmarked.contains(&format!("git merge {}", sha('1'))));
    let mark = CodeReady {
        code_ready: true,
        sha: sha('3'),
        branch: Some("p".into()),
        final_sha: None,
    };
    pipelining(&mut state).nodes.insert(P.into(), mark);
    let marked = hint(&state);
    assert!(marked.contains(&format!("git merge {}", sha('3'))));
    assert!(!marked.contains(&sha('1')[..12]), "{marked}");
}

#[test]
fn the_recorded_way_out_is_passed_on() {
    let adopt = format!(
        "the lane's verification baseline {} cannot absorb {}: it lacks {} and shares 2 merge bases with that commit instead of one; adopt the lane again at a commit that contains {}, then rerun reconcile_upstream",
        sha('7'),
        sha('2'),
        sha('1'),
        sha('2'),
    );
    let several = "branch \"n\" is not checked out in any worktree, so it cannot be moved; git switch to it in the lane's worktree, then rerun reconcile_upstream";
    let unbound =
        "the lane's project has no bound repository; bind one, then rerun reconcile_upstream";
    let missing = r#"/w is not a worktree of the bound repository; correct it with edit_node(patch_ref={kind:"worktree", id:"/absolute/path/of/the/worktree"})"#;
    let interrupted = "the lane's worktree has uncommitted or untracked files; commit them, or after an interrupted move run git restore --staged --worktree :/, then rerun reconcile_upstream";
    use ReconcileReason as R;
    for (reason, detail, way_out) in [
        (R::NoSafeBase, adopt.as_str(), "adopt the lane again at"),
        (R::WorktreeUnresolved, several, "git switch to it"),
        (R::WorktreeUnresolved, unbound, "bind one"),
        (R::WorktreeUnresolved, missing, "edit_node(patch_ref="),
        (R::WorktreeDirty, interrupted, "git restore --staged"),
    ] {
        let hint = hint_of(blocked(reason, detail, &["a.rs"]));
        assert!(hint.contains(way_out), "{reason:?}: {hint}");
        assert!(hint.contains("rerun"), "{reason:?}: {hint}");
        assert!(hint.contains("a.rs") || hint.len() > 250, "{hint}");
    }
    let cut = "x".repeat(MAX_DETAIL_BYTES);
    let hint = hint_of(blocked(R::NoSafeBase, &cut, &[]));
    assert!(hint.contains(UNSHOWN), "{hint}");
}

#[test]
fn a_contract_is_named_before_any_other_reason_to_commit() {
    let bumped = dep(needs(ReconcileReason::ContractBumped, &[]), None);
    let lane = |reason| {
        let first = blocked(reason, "detail", &["a.rs"]);
        hint(&state_with(N, vec![(P, first), ("lane-q", bumped.clone())]))
    };
    let conflict = lane(ReconcileReason::Conflict);
    assert!(conflict.contains("contract api v1->v2"), "{conflict}");
    let detached = lane(ReconcileReason::WorktreeDetached);
    assert!(detached.contains("detached HEAD"), "{detached}");
}

#[test]
fn a_finished_upstream_is_not_hidden_by_an_unfinished_one() {
    let waiting = dep(ReconcileState::None, None);
    let finished = dep(ReconcileState::None, Some(sha('2')));
    let state = state_with(N, vec![(P, waiting), ("lane-q", finished)]);
    assert!(hint(&state).starts_with("lane-q finished at 2222"));
}

fn reconciled() -> SpeculativeDep {
    let reconciled_sha = sha('4');
    let state = ReconcileState::Reconciled { reconciled_sha };
    let mut settled = dep(state, Some(sha('2')));
    settled.proof = Some(Proof {
        upstream_sha: sha('2'),
        tip: sha('5'),
    });
    settled
}

/// `reconciled` as a settle leaves it: with the baseline it computed.
fn settled_with_baseline() -> DaemonState {
    let mut state = state_with(N, vec![(P, reconciled())]);
    let computed = ReconcileBaseline {
        sha: sha('2'),
        conflicts: Vec::new(),
    };
    pipelining(&mut state).baselines.insert(N.into(), computed);
    state
}

fn verify_at(tip: char) -> Option<Value> {
    Some(json!({ "action": "verify", "node_id": N, "head_sha": sha(tip) }))
}

#[test]
fn a_reconciled_lane_is_sent_to_verification_until_it_has_evidence() {
    let mut state = settled_with_baseline();
    let (hint_text, args) = verification(&state, N, None).expect("a step");
    assert!(hint_text.contains(&sha('5')), "{hint_text}");
    assert_eq!(args, verify_at('5'));
    let (_, marked) = verification(&state, N, Some(&sha('6'))).expect("a step");
    assert_eq!(marked, verify_at('6'));
    assert_eq!(lane_step(&state, N), None, "the rail must not loop back");
    let mut meta = state.internal.nodes.get(N).expect("meta").clone();
    meta.attestation = Some(Attestation::default());
    state.internal.nodes.insert(N.into(), meta);
    assert_eq!(lane_step(&state, N), None);
    assert_eq!(verification(&state, N, None), None);

    let open = Move {
        repo_root: "/r".into(),
        worktree_path: "/w".into(),
        branch: "n".into(),
        old_tip: sha('4'),
        new_tip: sha('5'),
        plan: Plan {
            updates: Vec::new(),
            baseline: None,
        },
        intent: None,
    };
    pipelining(&mut state).moves.insert(N.into(), open);
    assert!(hint(&state).contains("unfinished reconcile move"));
}

#[test]
fn a_verification_that_would_be_refused_is_not_recommended() {
    let pr = |head: String| v1::PullRequest {
        lane_id: N.into(),
        head_sha: head,
        ..Default::default()
    };
    let mut state = settled_with_baseline();
    state.tables.prs.insert("pr-1".into(), pr(sha('8')));
    let (unpushed, args) = verification(&state, N, None).expect("a step");
    assert!(unpushed.contains("push the branch"), "{unpushed}");
    assert_eq!(args, None, "the PR head is behind");
    state.tables.prs.insert("pr-1".into(), pr(sha('5')));
    let (_, args) = verification(&state, N, None).expect("a step");
    assert_eq!(args, verify_at('5'));

    let node = v1::PlanNode {
        id: N.into(),
        requires_pr: Some(false),
        ..Default::default()
    };
    state.tables.plan_nodes.insert(N.into(), node);
    state.tables.prs.insert("pr-1".into(), pr(sha('8')));
    let (_, args) = verification(&state, N, None).expect("a step");
    assert_eq!(args, verify_at('5'), "judged at its local tip, not its PR");

    let waiting = dep(ReconcileState::None, None);
    let deps = vec![(P, reconciled()), ("lane-q", waiting)];
    let mut state = state_with(N, deps);
    let (bare, args) = verification(&state, N, None).expect("a step");
    assert!(bare.contains("baseline_ref="), "{bare}");
    assert_eq!(args, None, "no baseline can be selected");
    let stored = ReconcileBaseline {
        sha: sha('7'),
        conflicts: Vec::new(),
    };
    pipelining(&mut state).baselines.insert(N.into(), stored);
    let (_, args) = verification(&state, N, None).expect("a step");
    assert_eq!(
        args,
        verify_at('5'),
        "an unfinished upstream does not hide it"
    );
}

#[test]
fn the_reported_baseline_is_the_one_the_verifier_picks() {
    let mut state = state_with(N, vec![(P, dep(ReconcileState::None, None))]);
    let owner = "agent-n";
    let node = v1::PlanNode {
        id: N.into(),
        owner: owner.into(),
        ..Default::default()
    };
    state.tables.plan_nodes.insert(N.into(), node);
    let record = NodeDesignAdoption {
        adopted_at_sha: Some(sha('9')),
        adopted_by: Some(owner.into()),
        ..Default::default()
    };
    let adoptions = &mut state.internal.node_design_adoption;
    adoptions.insert(N.into(), record);
    let picked = plan_engine::verify::default_baseline(&state, N);
    assert_eq!(picked, Some(sha('9')));
    assert_eq!(verify_baseline(&state, N).map(|found| found.sha), picked);
}

#[test]
fn every_hint_fits_and_never_cuts_a_path() {
    use ReconcileReason as R;
    let node_id = "0198c0de-0000-7000-8000-00000000000n";
    let upstream = "0198c0de-0000-7000-8000-00000000000p";
    let long = format!("src/{}/end.rs", "deep".repeat(40));
    let paths = ["src/first.rs", &long, "src/c.rs", "d.rs", "e.rs", "f.rs"];
    let final_sha = "a".repeat(64);
    for reason in [
        R::Conflict,
        R::ContractBumped,
        R::UpstreamNotContained,
        R::NoSafeBase,
        R::FinalShaUnavailable,
        R::WorktreeUnresolved,
        R::WorktreeDirty,
        R::WorktreeDetached,
        R::WorktreeCollision,
        R::MoveInterrupted,
        R::RemoteWorktree,
        R::ContentFilter,
        R::GitUnsupported,
        R::GitFailed,
    ] {
        for detail in ["detail", &unsafe_base(&final_sha), &rewritten(&final_sha)] {
            let mut dep = blocked(reason, detail, &paths);
            dep.final_sha = Some(final_sha.clone());
            let record = needs_of(&dep).expect("record");
            let mut hints = vec![needs_hint(node_id, upstream, &dep, None, record)];
            hints.push(bump_hint(node_id, &dep, &record.bumped_contracts));
            for hint in hints {
                let size = hint.len();
                assert!(size < MAX_HINT_BYTES, "{reason:?} {size}: {hint}");
                assert!(!hint.contains("deepdeep") || hint.contains(&long), "{hint}");
            }
        }
    }
    let names: Vec<String> = (0..9).map(|n| format!("api-{n} v1->v2")).collect();
    let listed = fit(&names, 9, MAX_HINT_BYTES, |names| names.to_owned());
    let listed = listed.expect("it fits");
    assert!(listed.ends_with("api-4 v1->v2 (+4 more)"), "{listed}");
}
