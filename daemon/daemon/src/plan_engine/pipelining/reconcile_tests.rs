use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::super::BaselineChange;
use super::super::git::test_support::Repo;
use super::*;

#[path = "reconcile/baseline_tests.rs"]
mod baseline_cases;
#[path = "reconcile/bump_tests.rs"]
mod bump_cases;
#[path = "reconcile/refusal_tests.rs"]
mod refusal_cases;

/// A new branch and worktree at `start`.
fn lane_at(repo: &Repo, branch: &str, start: &str) -> PathBuf {
    let path = repo.dir().join(format!("lane {branch}"));
    let shown = path.to_str().expect("utf8");
    let args = ["worktree", "add", "-q", "-b", branch, shown, start];
    repo.git(repo.main(), &args);
    path
}

fn dep(id: &str, base_sha: &str, final_sha: Option<&str>) -> DepFacts {
    DepFacts {
        prerequisite_id: id.into(),
        dep: SpeculativeDep {
            base_sha: base_sha.into(),
            consumed_contracts: BTreeMap::new(),
            final_sha: final_sha.map(str::to_owned),
            proof: None,
            bump: None,
            state: ReconcileState::None,
        },
        current_mark: None,
        bumps: Vec::new(),
    }
}

/// A background run for the lane on `branch`.
fn facts(repo: &Repo, branch: &str, deps: Vec<DepFacts>) -> Facts {
    Facts {
        node_id: "n".into(),
        explicit: None,
        remote: false,
        repo: Some(RepoBinding {
            project_id: "project".into(),
            repo_root: repo.main().to_owned(),
        }),
        locator: Some(Locator::Branch(branch.into())),
        evidence_head: None,
        adopted_at: None,
        baseline: None,
        deps,
    }
}

/// Runs the engine and checks that it touched no branch, index or file.
async fn run(repo: &Repo, facts: &Facts) -> Outcome {
    let look = || {
        let main = repo.main();
        let mut seen = repo.git(main, &["for-each-ref"]);
        for line in repo.git(main, &["worktree", "list", "--porcelain"]).lines() {
            if let Some(path) = line.strip_prefix("worktree ") {
                let path = Path::new(path);
                seen += &repo.git(path, &["rev-parse", "HEAD"]);
                seen += &repo.git(path, &["status", "--porcelain", "--ignored"]);
                seen += &repo.git(path, &["diff", "HEAD"]);
            }
        }
        seen
    };
    let before = look();
    let outcome = reconcile(facts, &repo.open().await).await;
    assert_eq!(before, look(), "the engine changed a ref or a worktree");
    let ids = |deps: &mut dyn Iterator<Item = &String>| deps.cloned().collect::<Vec<_>>();
    assert_eq!(
        ids(&mut facts.deps.iter().map(|dep| &dep.prerequisite_id)),
        ids(&mut outcome.plan.updates.iter().map(|up| &up.prerequisite_id)),
    );
    outcome
}

/// What the worker does with a planned move.
fn apply(repo: &Repo, lane: &Path, facts: &mut Facts, outcome: &Outcome) {
    let tip = outcome.tip.as_deref().expect("tip");
    if let Some(from) = &outcome.move_from {
        assert_eq!(from.worktree.as_deref(), Some(lane));
        assert_eq!(repo.git(lane, &["rev-parse", "HEAD"]), from.tip);
        repo.git(lane, &["merge", "-q", "--ff-only", tip]);
    }
    for (dep, update) in facts.deps.iter_mut().zip(&outcome.plan.updates) {
        dep.dep.state = update.state.clone();
        dep.dep.proof = update.proof.clone();
        if let Some(answered) = &update.acknowledged {
            let taken = answered.bumps.iter().cloned();
            dep.dep
                .consumed_contracts
                .extend(taken.map(|bump| (bump.name, bump.published)));
            dep.dep.bump = None;
            dep.bumps.clear();
        }
    }
    match &outcome.plan.baseline {
        Some(BaselineChange::Set(baseline)) => facts.baseline = Some(baseline.clone()),
        Some(BaselineChange::Drop) => facts.baseline = None,
        None => {}
    }
}

/// The baseline `outcome` computes.
fn built(outcome: &Outcome) -> ReconcileBaseline {
    match &outcome.plan.baseline {
        Some(BaselineChange::Set(baseline)) => baseline.clone(),
        other => panic!("no baseline was computed: {other:?}"),
    }
}

fn refusal(outcome: &Outcome, index: usize) -> &NeedsReconcile {
    match &outcome.plan.updates[index].state {
        ReconcileState::NeedsReconcile(record) => record,
        state => panic!("expected a refusal, got {state:?}"),
    }
}

fn proof(upstream: &str, tip: &str) -> Option<Proof> {
    Some(Proof {
        upstream_sha: upstream.into(),
        tip: tip.into(),
    })
}

fn reconciled(tip: &str) -> ReconcileState {
    ReconcileState::Reconciled {
        reconciled_sha: tip.into(),
    }
}

fn parents(repo: &Repo, commit: &str) -> String {
    repo.git(repo.main(), &["show", "-s", "--format=%P", commit])
}

/// Every file of `commit` with its contents.
fn tree(repo: &Repo, commit: &str) -> BTreeMap<String, String> {
    let listed = repo.git(repo.main(), &["ls-tree", "-r", "--name-only", commit]);
    let read = |path: &str| repo.git(repo.main(), &["show", &format!("{commit}:{path}")]);
    listed
        .lines()
        .map(|path| (path.to_owned(), read(path)))
        .collect()
}

fn files(expected: &[(&str, &str)]) -> BTreeMap<String, String> {
    let owned = |(path, text): &(&str, &str)| (path.to_string(), text.to_string());
    expected.iter().map(owned).collect()
}

fn changed(repo: &Repo, from: &str, to: &str) -> Vec<String> {
    let args = ["diff", "--name-only", "--no-renames", from, to];
    let listed = repo.git(repo.main(), &args);
    listed.lines().map(str::to_owned).collect()
}

fn assert_unmoved(outcome: &Outcome, tip: &str) {
    assert_eq!(outcome.tip.as_deref(), Some(tip));
    assert_eq!(outcome.move_from, None);
}

const A: (&str, &str) = ("a.txt", "one\ntwo\nthree");

#[tokio::test]
async fn an_unchanged_upstream_settles_at_the_evidence_head() {
    let repo = Repo::new();
    let c1 = repo.commit(&repo.worktree("p"), &[("p.txt", "p\n")]);
    let lane = lane_at(&repo, "n", &c1);
    let head = repo.commit(&lane, &[("n.txt", "n\n")]);
    let ahead = repo.commit(&lane, &[("n.txt", "later\n")]);
    let mut facts = facts(&repo, "n", vec![dep("p", &c1, Some(&c1))]);
    facts.evidence_head = Some(head.clone());

    let outcome = run(&repo, &facts).await;
    assert_unmoved(&outcome, &head);
    assert_eq!(outcome.plan.updates[0].state, ReconcileState::Clean);
    assert_eq!(outcome.plan.updates[0].proof, proof(&c1, &head));
    assert_eq!(outcome.plan.baseline, None);

    // An explicit call asks about the branch as it is now.
    facts.explicit = Some(ExplicitRequest {
        tip: Some(ahead.clone()),
        bumps: BTreeMap::new(),
    });
    assert_unmoved(&run(&repo, &facts).await, &ahead);
}

#[tokio::test]
async fn a_disjoint_final_is_merged_once_even_after_an_interrupted_run() {
    let repo = Repo::new();
    let upstream = repo.worktree("p");
    let c1 = repo.commit(&upstream, &[("p.txt", "p\n")]);
    let lane = lane_at(&repo, "n", &c1);
    let c2 = repo.commit(&lane, &[("n.txt", "n\n")]);
    let f1 = repo.commit(&upstream, &[("p.txt", "final\n")]);
    let mut facts = facts(&repo, "n", vec![dep("p", &c1, Some(&f1))]);
    facts.evidence_head = Some(c2.clone());

    // The first plan is dropped, as if the daemon died before its journal.
    run(&repo, &facts).await;
    let outcome = run(&repo, &facts).await;
    let tip = outcome.tip.clone().expect("tip");
    let from = outcome.move_from.as_ref().expect("move");
    assert_eq!((from.branch.as_str(), from.tip.as_str()), ("n", &*c2));
    assert_eq!(parents(&repo, &tip), format!("{c2} {f1}"));
    let merged = files(&[A, ("n.txt", "n"), ("p.txt", "final")]);
    assert_eq!(tree(&repo, &tip), merged);
    let subject = repo.git(repo.main(), &["show", "-s", "--format=%s", &tip]);
    assert_eq!(subject, format!("akort: reconcile n onto p@{f1}"));
    assert_eq!(outcome.plan.updates[0].state, reconciled(&tip));
    assert_eq!(outcome.plan.updates[0].proof, proof(&f1, &tip));
    let baseline = built(&outcome);
    assert_eq!((&baseline.sha, baseline.conflicts.len()), (&f1, 0));

    // The ref moved but nothing was settled: the next run finds F1 contained.
    repo.git(&lane, &["merge", "-q", "--ff-only", &tip]);
    let again = run(&repo, &facts).await;
    assert_unmoved(&again, &tip);
    assert_eq!(again.plan, outcome.plan);
    apply(&repo, &lane, &mut facts, &again);
    let settled = run(&repo, &facts).await;
    assert_unmoved(&settled, &tip);
    assert_eq!(settled.plan.baseline, None);
}

#[tokio::test]
async fn a_same_line_conflict_names_its_path_and_a_manual_merge_settles_it() {
    let repo = Repo::new();
    let upstream = repo.worktree("p");
    let c1 = repo.commit(&upstream, &[("d ir/é.txt", "base\n"), ("b.txt", "b\n")]);
    let lane = lane_at(&repo, "n", &c1);
    let c2 = repo.commit(&lane, &[("d ir/é.txt", "mine\n")]);
    let f1 = repo.commit(&upstream, &[("d ir/é.txt", "theirs\n"), ("b.txt", "b2\n")]);
    let facts = facts(&repo, "n", vec![dep("p", &c1, Some(&f1))]);

    let outcome = run(&repo, &facts).await;
    assert_unmoved(&outcome, &c2);
    let record = refusal(&outcome, 0);
    assert_eq!(record.reason, ReconcileReason::Conflict);
    assert_eq!(record.paths, ["d ir/é.txt"]);
    assert_eq!(record.paths_total, 1);
    assert!(record.detail.contains(&format!("git merge {f1}")));
    assert_eq!(outcome.plan.baseline, None);

    repo.git(&lane, &["merge", "-q", "-s", "ours", &f1]);
    let head = repo.git(&lane, &["rev-parse", "HEAD"]);
    let outcome = run(&repo, &facts).await;
    assert_unmoved(&outcome, &head);
    assert_eq!(outcome.plan.updates[0].state, reconciled(&head));
}

#[tokio::test]
async fn an_amended_upstream_does_not_resurrect_what_it_dropped() {
    let repo = Repo::new();
    let upstream = repo.worktree("p");
    let c1 = repo.commit(&upstream, &[("dropped.txt", "x\n"), ("p.txt", "p\n")]);
    let lane = lane_at(&repo, "n", &c1);
    let c2 = repo.commit(&lane, &[("n.txt", "n\n")]);
    repo.git(&upstream, &["reset", "-q", "--hard", "main"]);
    let f1 = repo.commit(&upstream, &[("p.txt", "p\n")]);

    let outcome = run(&repo, &facts(&repo, "n", vec![dep("p", &c1, Some(&f1))])).await;
    let tip = outcome.tip.clone().expect("tip");
    assert_eq!(parents(&repo, &tip), format!("{c2} {f1}"));
    assert_eq!(
        tree(&repo, &tip),
        files(&[A, ("n.txt", "n"), ("p.txt", "p")])
    );
    assert_eq!(built(&outcome).sha, f1);
}

#[tokio::test]
async fn a_resynced_lane_keeps_what_upstream_restored() {
    let repo = Repo::new();
    let upstream = repo.worktree("p");
    let c1 = repo.commit(&upstream, &[("p.txt", "p\n")]);
    let lane = lane_at(&repo, "n", &c1);
    repo.commit(&lane, &[("n.txt", "n\n")]);
    repo.git(&upstream, &["rm", "-q", "p.txt"]);
    let reverted = repo.commit(&upstream, &[]);
    repo.git(&lane, &["merge", "-q", "--no-edit", &reverted]);
    let f1 = repo.commit(&upstream, &[("p.txt", "p\n")]);

    let outcome = run(&repo, &facts(&repo, "n", vec![dep("p", &c1, Some(&f1))])).await;
    assert!(outcome.move_from.is_some());
    assert_eq!(
        tree(&repo, outcome.tip.as_deref().expect("tip")),
        files(&[A, ("n.txt", "n"), ("p.txt", "p")])
    );
}

#[tokio::test]
async fn an_unproven_base_is_refused_until_the_lane_merges_by_hand() {
    let repo = Repo::new();
    let side = repo.commit(&repo.worktree("side"), &[("side.txt", "s\n")]);
    let upstream = repo.worktree("p");
    let c1 = repo.commit(&upstream, &[("p.txt", "p\n")]);
    let lane = lane_at(&repo, "n", &c1);
    repo.git(&lane, &["merge", "-q", "--no-edit", &side]);
    let c2 = repo.commit(&lane, &[("n.txt", "n\n")]);
    repo.git(&upstream, &["reset", "-q", "--hard", &side]);
    let f1 = repo.commit(&upstream, &[("q.txt", "q\n")]);
    let incomparable = facts(&repo, "n", vec![dep("p", &c1, Some(&f1))]);

    let outcome = run(&repo, &incomparable).await;
    assert_unmoved(&outcome, &c2);
    let record = refusal(&outcome, 0);
    assert_eq!(record.reason, ReconcileReason::NoSafeBase);
    assert!(record.detail.contains("bring back files upstream deleted"));
    assert!(record.detail.contains(&format!("git diff {f1} HEAD")));

    repo.git(&lane, &["merge", "-q", "--no-edit", &f1]);
    let head = repo.git(&lane, &["rev-parse", "HEAD"]);
    let outcome = run(&repo, &incomparable).await;
    assert_unmoved(&outcome, &head);
    assert_eq!(outcome.plan.updates[0].state, reconciled(&head));

    // A lane that never contained C1 would read C1's files as deleted.
    let stranger = lane_at(&repo, "stranger", "main");
    let tip = repo.commit(&stranger, &[("n.txt", "n\n")]);
    for upstream in [&c1, &f1] {
        let deps = vec![dep("p", &c1, Some(upstream))];
        let outcome = run(&repo, &facts(&repo, "stranger", deps)).await;
        assert_unmoved(&outcome, &tip);
        assert_eq!(refusal(&outcome, 0).reason, ReconcileReason::NoSafeBase);
    }
}

#[tokio::test]
async fn two_upstreams_settle_together_or_not_at_all() {
    let repo = Repo::new();
    let (p, q) = (repo.worktree("p"), repo.worktree("q"));
    let p1 = repo.commit(&p, &[("p.txt", "p\n")]);
    let q1 = repo.commit(&q, &[("q.txt", "q\n")]);
    let lane = lane_at(&repo, "n", &p1);
    repo.git(&lane, &["merge", "-q", "--no-edit", &q1]);
    let c2 = repo.commit(&lane, &[("n.txt", "n\n")]);
    let pf = repo.commit(&p, &[("p.txt", "p2\n")]);
    let qf = repo.commit(&q, &[("q.txt", "q2\n")]);
    let both = |q_final: &str| vec![dep("p", &p1, Some(&pf)), dep("q", &q1, Some(q_final))];

    let good = facts(&repo, "n", both(&qf));
    let outcome = run(&repo, &good).await;
    let tip = outcome.tip.clone().expect("tip");
    let first = repo.tip(&format!("{tip}^1"));
    assert_eq!(parents(&repo, &tip), format!("{first} {qf}"));
    assert_eq!(parents(&repo, &first), format!("{c2} {pf}"));
    let merged = files(&[A, ("n.txt", "n"), ("p.txt", "p2"), ("q.txt", "q2")]);
    assert_eq!(tree(&repo, &tip), merged);
    for (update, upstream) in outcome.plan.updates.iter().zip([&pf, &qf]) {
        assert_eq!(update.state, reconciled(&tip));
        assert_eq!(update.proof, proof(upstream, &tip));
    }
    let baseline = built(&outcome).sha;
    assert_eq!(changed(&repo, &baseline, &tip), ["n.txt"]);

    // Q conflicts: P merges cleanly but must wait.
    let bad = repo.commit(&q, &[("n.txt", "clash\n")]);
    let blocked = facts(&repo, "n", both(&bad));
    let outcome = run(&repo, &blocked).await;
    assert_unmoved(&outcome, &c2);
    assert_eq!(outcome.plan.updates[0].state, ReconcileState::None);
    assert_eq!(refusal(&outcome, 1).paths, ["n.txt"]);
    assert_eq!(outcome.plan.baseline, None);

    // P is merged by hand: it settles alone and only its change is absorbed.
    repo.git(&lane, &["merge", "-q", "--no-edit", &pf]);
    let head = repo.git(&lane, &["rev-parse", "HEAD"]);
    let outcome = run(&repo, &blocked).await;
    assert_unmoved(&outcome, &head);
    assert_eq!(outcome.plan.updates[0].state, reconciled(&head));
    assert_eq!(refusal(&outcome, 1).reason, ReconcileReason::Conflict);
    let baseline = built(&outcome).sha;
    assert_eq!(
        tree(&repo, &baseline),
        files(&[A, ("p.txt", "p2"), ("q.txt", "q")])
    );
}

#[tokio::test]
async fn a_chain_of_three_settles_edge_by_edge() {
    let repo = Repo::new();
    let one = repo.worktree("w1");
    let c1 = repo.commit(&one, &[("1.txt", "1\n")]);
    let two = lane_at(&repo, "w2", &c1);
    let c2 = repo.commit(&two, &[("2.txt", "2\n")]);
    let three = lane_at(&repo, "w3", &c2);
    let c3 = repo.commit(&three, &[("3.txt", "3\n")]);
    let f1 = repo.commit(&one, &[("1.txt", "one\n")]);

    let mut second = facts(&repo, "w2", vec![dep("w1", &c1, Some(&f1))]);
    let outcome = run(&repo, &second).await;
    apply(&repo, &two, &mut second, &outcome);
    let f2 = repo.commit(&two, &[("2.txt", "two\n")]);

    // While W2 is unfinished W3 owes only its launch base.
    let waiting = run(&repo, &facts(&repo, "w3", vec![dep("w2", &c2, None)])).await;
    assert_unmoved(&waiting, &c3);
    assert_eq!(waiting.plan.updates[0].state, ReconcileState::None);
    assert_eq!(waiting.plan.updates[0].proof, proof(&c2, &c3));

    let outcome = run(&repo, &facts(&repo, "w3", vec![dep("w2", &c2, Some(&f2))])).await;
    let tip = outcome.tip.clone().expect("tip");
    assert_eq!(parents(&repo, &tip), format!("{c3} {f2}"));
    let merged = files(&[A, ("1.txt", "one"), ("2.txt", "two"), ("3.txt", "3")]);
    assert_eq!(tree(&repo, &tip), merged);
    repo.git(repo.main(), &["merge-base", "--is-ancestor", &f1, &tip]);
    assert_eq!(built(&outcome).sha, f2);
}
