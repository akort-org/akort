use std::fs;

use super::*;

/// P with a final commit that merges cleanly into the checked-out lane `n`.
struct Pending {
    repo: Repo,
    lane: PathBuf,
    upstream: PathBuf,
    c1: String,
    c2: String,
    f1: String,
}

impl Pending {
    fn new() -> Self {
        let repo = Repo::new();
        let upstream = repo.worktree("p");
        let c1 = repo.commit(&upstream, &[("p.txt", "p\n")]);
        let lane = lane_at(&repo, "n", &c1);
        let c2 = repo.commit(&lane, &[("n.txt", "n\n")]);
        let f1 = repo.commit(&upstream, &[("p.txt", "p2\n")]);
        Self {
            repo,
            lane,
            upstream,
            c1,
            c2,
            f1,
        }
    }

    fn facts(&self) -> Facts {
        let deps = vec![dep("p", &self.c1, Some(&self.f1))];
        facts(&self.repo, "n", deps)
    }

    /// Runs `facts`, expects nothing to move, and returns the record.
    async fn refused(&self, facts: &Facts) -> NeedsReconcile {
        let outcome = run(&self.repo, facts).await;
        assert_eq!(outcome.move_from, None);
        assert_eq!(outcome.plan.baseline, None);
        refusal(&outcome, 0).clone()
    }
}

#[tokio::test]
async fn a_run_that_cannot_start_refuses_every_dep_and_keeps_its_proof() {
    let case = Pending::new();
    let mut known = case.facts();
    known.deps.push(dep("q", &case.c1, None));
    known.deps[1].dep.proof = proof(&case.c1, &case.c2);
    let remote = Facts {
        remote: true,
        ..known.clone()
    };
    let unbound = Facts {
        repo: None,
        ..known.clone()
    };
    let lost = Facts {
        locator: None,
        ..known.clone()
    };
    let broken = Facts {
        evidence_head: Some("-broken".into()),
        ..known.clone()
    };
    for (facts, reason) in [
        (remote, ReconcileReason::RemoteWorktree),
        (unbound, ReconcileReason::WorktreeUnresolved),
        (lost, ReconcileReason::WorktreeUnresolved),
        (broken, ReconcileReason::GitFailed),
    ] {
        let outcome = run(&case.repo, &facts).await;
        assert_eq!((&outcome.tip, &outcome.move_from), (&None, &None));
        for index in [0, 1] {
            assert_eq!(refusal(&outcome, index).reason, reason);
        }
        assert_eq!(outcome.plan.updates[1].proof, proof(&case.c1, &case.c2));
    }
    assert_eq!(preflight(&known), None);
}

#[tokio::test]
async fn a_lost_branch_falls_back_to_the_evidence_head() {
    let case = Pending::new();
    let mut facts = case.facts();
    facts.locator = Some(Locator::Branch("gone".into()));
    facts.evidence_head = Some(case.c2.clone());
    let record = case.refused(&facts).await;
    assert_eq!(record.reason, ReconcileReason::WorktreeUnresolved);
    assert!(record.detail.contains("gone"));

    // The head holds C1, which is all an unfinished upstream asks for.
    facts.deps = vec![dep("p", &case.c1, None)];
    facts.explicit = Some(ExplicitRequest {
        tip: None,
        bumps: BTreeMap::new(),
    });
    let outcome = run(&case.repo, &facts).await;
    assert_unmoved(&outcome, &case.c2);
    assert_eq!(outcome.plan.updates[0].proof, proof(&case.c1, &case.c2));
}

#[tokio::test]
async fn an_unusable_evidence_head_gives_way_to_the_branch() {
    let case = Pending::new();
    let mut facts = case.facts();
    for head in ["1".repeat(40), case.c1.clone()] {
        facts.evidence_head = Some(head);
        let outcome = run(&case.repo, &facts).await;
        assert_eq!(outcome.move_from.expect("move").tip, case.c2);
    }
}

#[tokio::test]
async fn an_unfinished_upstream_needs_its_base_or_its_mark() {
    let case = Pending::new();
    let lane = lane_at(&case.repo, "m", "main");
    let tip = case.repo.commit(&lane, &[("p.txt", "amended\n")]);
    let mut facts = facts(&case.repo, "m", vec![dep("p", &case.c1, None)]);
    facts.deps[0].current_mark = Some(tip.clone());
    let outcome = run(&case.repo, &facts).await;
    assert_unmoved(&outcome, &tip);
    assert_eq!(outcome.plan.updates[0].state, ReconcileState::None);
    assert_eq!(outcome.plan.updates[0].proof, proof(&tip, &tip));

    facts.deps[0].current_mark = Some(case.f1.clone());
    facts.deps[0].dep.proof = proof(&case.c1, &case.c2);
    let outcome = run(&case.repo, &facts).await;
    let record = refusal(&outcome, 0);
    assert_eq!(record.reason, ReconcileReason::UpstreamNotContained);
    assert!(record.detail.contains(&format!("git merge {}", case.f1)));
    assert_eq!(outcome.plan.updates[0].proof, None);
}

#[test]
fn a_proof_of_a_superseded_mark_leaves_an_unfinished_upstream_owed() {
    let [c1, marked, remarked, tip] = ["1", "2", "3", "4"].map(|digit| digit.repeat(40));
    let mut unfinished = dep("p", &c1, None);
    unfinished.dep.proof = proof(&marked, &tip);
    unfinished.current_mark = Some(marked);
    assert!(unfinished.fulfilled_at(&tip));
    unfinished.current_mark = Some(remarked);
    assert!(!unfinished.fulfilled_at(&tip));
    unfinished.dep.proof = proof(&c1, &tip);
    assert!(unfinished.fulfilled_at(&tip), "C1 is what it launched on");
}

#[tokio::test]
async fn one_blocked_dep_holds_back_a_clean_merge() {
    let case = Pending::new();
    let missing = "2".repeat(40);
    for (blocker, reason) in [
        (
            dep("q", &missing, None),
            ReconcileReason::UpstreamNotContained,
        ),
        (
            dep("q", &case.c1, Some(&missing)),
            ReconcileReason::FinalShaUnavailable,
        ),
        (dep("q", "-broken", None), ReconcileReason::GitFailed),
    ] {
        let mut facts = case.facts();
        facts.deps.push(blocker);
        let outcome = run(&case.repo, &facts).await;
        assert_unmoved(&outcome, &case.c2);
        assert_eq!(outcome.plan.updates[0].state, ReconcileState::None);
        assert_eq!(refusal(&outcome, 1).reason, reason);
        assert_eq!(outcome.plan.baseline, None);
    }
}

#[tokio::test]
async fn a_move_needs_a_checked_out_clean_worktree() {
    let case = Pending::new();
    let facts = case.facts();
    fs::write(case.lane.join("n.txt"), "edited\n").expect("edit");
    fs::write(case.lane.join("new é.txt"), "new\n").expect("untracked");
    let record = case.refused(&facts).await;
    assert_eq!(record.reason, ReconcileReason::WorktreeDirty);
    assert_eq!(record.paths, ["n.txt", "new é.txt"]);
    assert_eq!(record.paths_total, 2);

    case.repo.git(&case.lane, &["stash", "-q", "-u"]);
    assert!(run(&case.repo, &facts).await.move_from.is_some());
    case.repo.git(&case.lane, &["switch", "-q", "--detach"]);
    let record = case.refused(&facts).await;
    assert_eq!(record.reason, ReconcileReason::WorktreeUnresolved);
    assert!(record.detail.contains("git switch"));
}

#[tokio::test]
async fn upstream_files_with_a_content_filter_are_left_to_the_lane() {
    let mut case = Pending::new();
    let files = [(".gitattributes", "*.bin filter=lfs\n"), ("x.bin", "x\n")];
    case.f1 = case.repo.commit(&case.upstream, &files);
    let record = case.refused(&case.facts()).await;
    assert_eq!(record.reason, ReconcileReason::ContentFilter);
    assert_eq!(record.paths, ["x.bin"]);
}

#[tokio::test]
async fn a_branch_reset_below_its_upstream_is_merged_again() {
    let case = Pending::new();
    let mut facts = case.facts();
    let outcome = run(&case.repo, &facts).await;
    apply(&case.repo, &case.lane, &mut facts, &outcome);
    case.repo
        .git(&case.lane, &["reset", "-q", "--hard", &case.c2]);
    facts.evidence_head = Some(case.c2.clone());
    let outcome = run(&case.repo, &facts).await;
    let tip = outcome.tip.expect("tip");
    assert_eq!(
        parents(&case.repo, &tip),
        format!("{} {}", case.c2, case.f1)
    );
    assert_eq!(outcome.plan.updates[0].state, reconciled(&tip));
    assert_eq!(outcome.plan.baseline, None, "already absorbed");
}
