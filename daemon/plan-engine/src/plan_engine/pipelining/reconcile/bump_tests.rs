use std::fs;

use super::super::super::BumpObservation;
use super::*;

/// A lane at C1 whose unfinished upstream published `api` v2 over the consumed v1.
struct Bumped {
    repo: Repo,
    lane: PathBuf,
    upstream: PathBuf,
    c1: String,
    facts: Facts,
}

fn api(published: u64) -> Vec<ContractBump> {
    vec![ContractBump {
        name: "api".into(),
        consumed: 1,
        published,
    }]
}

impl Bumped {
    fn new() -> Self {
        let repo = Repo::new();
        let upstream = repo.worktree("p");
        let c1 = repo.commit(&upstream, &[("p.txt", "p\n")]);
        let lane = lane_at(&repo, "n", &c1);
        repo.commit(&lane, &[("n.txt", "n\n")]);
        let mut facts = facts(&repo, "n", vec![dep("p", &c1, None)]);
        let consumed = [("api".to_owned(), 1), ("other".to_owned(), 4)];
        facts.deps[0].dep.consumed_contracts = consumed.into();
        facts.deps[0].bumps = api(2);
        Self {
            repo,
            lane,
            upstream,
            c1,
            facts,
        }
    }

    fn tip(&self) -> String {
        self.repo.git(&self.lane, &["rev-parse", "HEAD"])
    }

    /// Runs and stores new observations, as a settle does.
    async fn run(&mut self) -> Outcome {
        let outcome = run(&self.repo, &self.facts).await;
        let git = self.repo.open().await;
        let seen = new_observations(&self.facts, &outcome, &git)
            .await
            .expect("observations");
        for dep in &mut self.facts.deps {
            if let Some(seen) = seen.get(&dep.prerequisite_id) {
                dep.dep.bump = Some(seen.clone());
            }
        }
        outcome
    }

    /// An explicit call that saw the current tip and `bumps`.
    async fn call(&mut self, bumps: Vec<ContractBump>) -> Outcome {
        self.call_at(Some(self.tip()), bumps).await
    }

    async fn call_at(&mut self, tip: Option<String>, bumps: Vec<ContractBump>) -> Outcome {
        self.facts.explicit = Some(ExplicitRequest {
            tip,
            bumps: [("p".to_owned(), bumps)].into(),
        });
        let outcome = self.run().await;
        self.facts.explicit = None;
        outcome
    }

    fn observed(&self) -> Option<&str> {
        let bump = self.facts.deps[0].dep.bump.as_ref();
        bump.map(|bump| bump.observed_tip.as_str())
    }

    fn assert_open(&self, outcome: &Outcome) -> NeedsReconcile {
        assert_unmoved(outcome, &self.tip());
        let record = refusal(outcome, 0);
        assert_eq!(record.reason, ReconcileReason::ContractBumped);
        assert_eq!(record.bumped_contracts, self.facts.deps[0].bumps);
        assert_eq!(outcome.plan.updates[0].acknowledged, None);
        record.clone()
    }
}

#[tokio::test]
async fn an_explicit_call_on_a_descending_commit_acknowledges() {
    let mut case = Bumped::new();
    let first = case.tip();
    let outcome = case.run().await;
    let record = case.assert_open(&outcome);
    assert!(record.detail.contains("api v1->v2"), "{}", record.detail);
    assert_eq!(outcome.plan.updates[0].proof, proof(&case.c1, &first));
    assert_eq!(case.observed(), Some(&*first));

    // The same tip never acknowledges, and a background run on a new commit does not either.
    let outcome = case.call(api(2)).await;
    case.assert_open(&outcome);
    let adapted = case.repo.commit(&case.lane, &[]);
    let outcome = case.run().await;
    case.assert_open(&outcome);
    assert_eq!(case.observed(), Some(&*first));

    let outcome = case.call(api(2)).await;
    assert_unmoved(&outcome, &adapted);
    let update = &outcome.plan.updates[0];
    assert_eq!(update.state, ReconcileState::None);
    assert_eq!(update.proof, proof(&case.c1, &adapted));
    let answered = BumpObservation {
        bumps: api(2),
        observed_tip: first,
    };
    assert_eq!(update.acknowledged, Some(answered));
}

#[tokio::test]
async fn a_first_sighting_never_acknowledges() {
    let mut case = Bumped::new();
    case.repo.commit(&case.lane, &[]);
    let outcome = case.call(api(2)).await;
    case.assert_open(&outcome);
    assert_eq!(case.observed(), Some(&*case.tip()));
}

#[tokio::test]
async fn an_overtaken_call_acknowledges_nothing_and_names_both_sides() {
    let mut case = Bumped::new();
    case.run().await;
    let first = case.tip();
    let adapted = case.repo.commit(&case.lane, &[]);

    for seen_tip in [Some(first.clone()), None] {
        let outcome = case.call_at(seen_tip.clone(), api(2)).await;
        let detail = case.assert_open(&outcome).detail;
        assert!(detail.contains(&adapted), "{detail}");
        assert!(detail.contains(seen_tip.as_deref().unwrap_or("unreadable")));
    }
    let outcome = case.call(Vec::new()).await;
    assert!(case.assert_open(&outcome).detail.contains("no bump"));
    assert_eq!(case.observed(), Some(&*first));

    // v3 replaces the observation, so v2's adaptation does not count for it.
    case.facts.deps[0].bumps = api(3);
    let outcome = case.call(api(2)).await;
    let detail = case.assert_open(&outcome).detail;
    assert!(detail.contains("v1->v2") && detail.contains("v1->v3"));
    assert_eq!(case.observed(), Some(&*adapted));
    let outcome = case.call(api(3)).await;
    case.assert_open(&outcome);
    case.repo.commit(&case.lane, &[]);
    let outcome = case.call(api(3)).await;
    let answered = outcome.plan.updates[0].acknowledged.as_ref();
    assert_eq!(answered.expect("acknowledged").bumps, api(3));
}

#[tokio::test]
async fn a_tip_must_descend_from_the_first_observed_one() {
    let mut case = Bumped::new();
    case.run().await;
    let first = case.tip();
    let back_to_base = ["reset", "-q", "--hard", &case.c1];
    case.repo.git(&case.lane, &back_to_base);
    let outcome = case.call(api(2)).await;
    case.assert_open(&outcome);
    case.repo.commit(&case.lane, &[("rewritten.txt", "r\n")]);
    let outcome = case.call(api(2)).await;
    let detail = case.assert_open(&outcome).detail;
    let hint = format!("git merge -s ours {first}");
    assert!(detail.contains(&hint), "{detail}");
    assert_eq!(case.observed(), Some(&*first));

    let restore = ["merge", "-q", "--no-edit", "-s", "ours", &first];
    case.repo.git(&case.lane, &restore);
    let outcome = case.call(api(2)).await;
    assert!(outcome.plan.updates[0].acknowledged.is_some());

    // The observed commit is gone: seen again at the current tip, one more commit is needed.
    case.facts.deps[0].dep.bump = Some(BumpObservation {
        bumps: api(2),
        observed_tip: "3".repeat(40),
    });
    let outcome = case.call(api(2)).await;
    case.assert_open(&outcome);
    assert_eq!(case.observed(), Some(&*case.tip()));
}

#[tokio::test]
async fn a_dirty_worktree_cannot_acknowledge_but_an_absent_one_can() {
    let mut case = Bumped::new();
    case.run().await;
    case.repo.commit(&case.lane, &[]);
    let stray = case.lane.join("stray.txt");
    fs::write(&stray, "x\n").expect("untracked");
    let outcome = case.call(api(2)).await;
    assert_eq!(case.assert_open(&outcome).paths, ["stray.txt"]);

    fs::remove_file(stray).expect("remove");
    case.repo.git(&case.lane, &["switch", "-q", "--detach"]);
    let outcome = case.call(api(2)).await;
    assert!(outcome.plan.updates[0].acknowledged.is_some());
}

#[tokio::test]
async fn an_open_bump_stops_every_move_and_carries_the_conflict() {
    let mut case = Bumped::new();
    let other = case.repo.worktree("q");
    let q1 = case.repo.git(&other, &["rev-parse", "HEAD"]);
    let qf = case.repo.commit(&other, &[("q.txt", "q\n")]);
    let clash = case.repo.commit(&case.upstream, &[("n.txt", "clash\n")]);
    case.facts.deps[0].dep.final_sha = Some(clash);
    case.facts.deps.push(dep("q", &q1, Some(&qf)));
    let outcome = case.run().await;
    let record = case.assert_open(&outcome);
    assert_eq!(
        (record.paths, record.paths_total),
        (vec!["n.txt".into()], 1)
    );
    assert!(record.detail.contains("conflicts"), "{}", record.detail);
    assert_eq!(outcome.plan.updates[1].state, ReconcileState::None);

    // Acknowledged with a clean final: one run settles both and moves.
    let clean = [("n.txt", "n\n"), ("p.txt", "p2\n")];
    let f1 = case.repo.commit(&case.upstream, &clean);
    case.facts.deps[0].dep.final_sha = Some(f1);
    let outcome = case.run().await;
    let detail = case.assert_open(&outcome).detail;
    assert!(!detail.contains("conflicts"), "{detail}");
    case.repo.commit(&case.lane, &[]);
    let outcome = case.call(api(2)).await;
    let tip = outcome.tip.clone().expect("tip");
    assert!(outcome.move_from.is_some());
    assert!(outcome.plan.updates[0].acknowledged.is_some());
    for update in &outcome.plan.updates {
        assert_eq!(update.state, reconciled(&tip));
    }
}

#[tokio::test]
async fn a_contained_final_is_proven_but_not_settled_while_a_bump_is_open() {
    let mut case = Bumped::new();
    let tip = case.tip();
    case.facts.deps[0].dep.final_sha = Some(case.c1.clone());
    let outcome = case.run().await;
    case.assert_open(&outcome);
    assert_eq!(outcome.plan.updates[0].proof, proof(&case.c1, &tip));
}

#[tokio::test]
async fn a_bump_on_an_unreadable_branch_is_not_observed() {
    let mut case = Bumped::new();
    case.facts.locator = Some(Locator::Branch("gone".into()));
    case.facts.evidence_head = Some(case.tip());
    let outcome = case.call_at(None, api(2)).await;
    let record = refusal(&outcome, 0);
    assert_eq!(record.reason, ReconcileReason::WorktreeUnresolved);
    assert_eq!(record.bumped_contracts, api(2));
    assert_eq!(outcome.plan.updates[0].acknowledged, None);
    assert_eq!(case.observed(), None);
}
