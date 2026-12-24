use super::*;

fn plain(sha: &str) -> ReconcileBaseline {
    ReconcileBaseline {
        sha: sha.into(),
        conflicts: Vec::new(),
    }
}

async fn absorbed(repo: &Repo, old: &str, c1: &str, f1: &str) -> ReconcileBaseline {
    let git = repo.open().await;
    absorb(&git, plain(old), c1, f1).await.expect("absorb")
}

#[tokio::test]
async fn an_ancestor_or_descendant_needs_no_merge() {
    let repo = Repo::new();
    let upstream = repo.worktree("p");
    let start = repo.tip("main");
    let c1 = repo.commit(&upstream, &[("p.txt", "p\n")]);
    let f1 = repo.commit(&upstream, &[("p.txt", "p2\n")]);
    let later = repo.commit(&upstream, &[("p.txt", "p3\n")]);
    repo.git(&upstream, &["reset", "-q", "--hard", &start]);
    let amended = repo.commit(&upstream, &[("q.txt", "q\n")]);
    for (old, base, final_sha, expected) in [
        (&f1, &c1, &f1, &f1),
        (&later, &c1, &f1, &later),
        (&c1, &c1, &f1, &f1),
        (&start, &c1, &f1, &f1),
        (&c1, &c1, &amended, &amended),
    ] {
        let found = absorbed(&repo, old, base, final_sha).await;
        assert_eq!(found, plain(expected));
    }
}

#[tokio::test]
async fn a_built_baseline_is_the_same_commit_every_time() {
    let repo = Repo::new();
    let upstream = repo.worktree("p");
    let c1 = repo.commit(&upstream, &[("p.txt", "p\n"), ("gone.txt", "g\n")]);
    let old = repo.commit(&lane_at(&repo, "n", &c1), &[("n.txt", "n\n")]);
    repo.git(&upstream, &["reset", "-q", "--hard", "main"]);
    let f1 = repo.commit(&upstream, &[("p.txt", "p2\n")]);

    let first = absorbed(&repo, &old, &c1, &f1).await;
    assert_eq!(first, absorbed(&repo, &old, &c1, &f1).await);
    assert_eq!(parents(&repo, &first.sha), format!("{old} {f1}"));
    let date = repo.git(repo.main(), &["show", "-s", "--format=%at %ct", &first.sha]);
    assert_eq!(date, "0 0");
    // The amended upstream dropped gone.txt, so base C1 drops it from the baseline too.
    let expected = files(&[A, ("n.txt", "n"), ("p.txt", "p2")]);
    assert_eq!(tree(&repo, &first.sha), expected);
    // Absorbing it again changes nothing.
    let git = repo.open().await;
    let again = absorb(&git, first.clone(), &c1, &f1).await;
    assert_eq!(again, Ok(first));
}

#[tokio::test]
async fn m3_a_later_natural_base_keeps_a_restored_file() {
    let repo = Repo::new();
    let upstream = repo.worktree("p");
    let c1 = repo.commit(&upstream, &[("p.txt", "p\n")]);
    repo.git(&upstream, &["rm", "-q", "p.txt"]);
    let removed = repo.commit(&upstream, &[]);
    let old = repo.commit(&lane_at(&repo, "n", &removed), &[("n.txt", "n\n")]);
    let f1 = repo.commit(&upstream, &[("p.txt", "p\n")]);
    let found = absorbed(&repo, &old, &c1, &f1).await;
    assert_eq!(
        tree(&repo, &found.sha),
        files(&[A, ("n.txt", "n"), ("p.txt", "p")])
    );
}

/// An adopted lane, adopted with or without C1 in its branch, then reconciled.
async fn adopted(with_c1: bool) {
    let repo = Repo::new();
    let upstream = repo.worktree("p");
    let c1 = repo.commit(&upstream, &[("p.txt", "p\n"), ("same.txt", "s\n")]);
    let lane = lane_at(&repo, "n", if with_c1 { &c1 } else { "main" });
    let adopted_at = repo.commit(&lane, &[("before.txt", "b\n")]);
    if !with_c1 {
        repo.git(&lane, &["merge", "-q", "--no-edit", &c1]);
    }
    repo.commit(&lane, &[("mine.txt", "m\n")]);
    let f1 = repo.commit(&upstream, &[("p.txt", "p2\n")]);
    let mut facts = facts(&repo, "n", vec![dep("p", &c1, Some(&f1))]);
    facts.adopted_at = Some(adopted_at.clone());

    let outcome = run(&repo, &facts).await;
    let tip = outcome.tip.clone().expect("tip");
    let baseline = built(&outcome);
    assert_eq!(baseline.conflicts, Vec::<String>::new());
    assert_eq!(parents(&repo, &baseline.sha), format!("{adopted_at} {f1}"));
    let expected = files(&[A, ("before.txt", "b"), ("p.txt", "p2"), ("same.txt", "s")]);
    assert_eq!(tree(&repo, &baseline.sha), expected);
    assert_eq!(changed(&repo, &baseline.sha, &tip), ["mine.txt"]);
}

#[tokio::test]
async fn an_adopted_lane_that_had_c1_absorbs_its_change() {
    adopted(true).await;
}

#[tokio::test]
async fn an_adopted_lane_that_lacked_c1_absorbs_all_of_upstream() {
    adopted(false).await;
}

#[tokio::test]
async fn a_stored_baseline_is_the_one_that_grows() {
    let repo = Repo::new();
    let upstream = repo.worktree("p");
    let c1 = repo.commit(&upstream, &[("p.txt", "p\n")]);
    let lane = lane_at(&repo, "n", &c1);
    let stored = repo.commit(&lane, &[("stored.txt", "s\n")]);
    let f1 = repo.commit(&upstream, &[("p.txt", "p2\n")]);
    let mut facts = facts(&repo, "n", vec![dep("p", &c1, Some(&f1))]);
    facts.adopted_at = Some(c1.clone());
    facts.baseline = Some(ReconcileBaseline {
        sha: stored.clone(),
        conflicts: vec!["earlier.txt".into()],
    });
    let baseline = built(&run(&repo, &facts).await);
    assert_eq!(parents(&repo, &baseline.sha), format!("{stored} {f1}"));
    assert_eq!(baseline.conflicts, ["earlier.txt"]);
}

#[tokio::test]
async fn conflicting_finals_list_every_path_the_lane_must_own() {
    let repo = Repo::new();
    let (p, q) = (repo.worktree("p"), repo.worktree("q"));
    let p1 = repo.commit(&p, &[("p.txt", "p\n")]);
    let q1 = repo.commit(&q, &[("q.txt", "q\n")]);
    let lane = lane_at(&repo, "n", &p1);
    repo.git(&lane, &["merge", "-q", "--no-edit", &q1]);
    let pf = repo.commit(&p, &[("logo.bin", "\0p"), ("text.txt", "p\n")]);
    let qf = repo.commit(&q, &[("logo.bin", "\0q"), ("text.txt", "q\n")]);
    let facts = facts(
        &repo,
        "n",
        vec![dep("p", &p1, Some(&pf)), dep("q", &q1, Some(&qf))],
    );

    // The second merge conflicts with the first one, so the lane is left alone.
    let outcome = run(&repo, &facts).await;
    assert_eq!(outcome.move_from, None);
    assert_eq!(outcome.plan.updates[0].state, ReconcileState::None);
    assert_eq!(refusal(&outcome, 1).paths, ["logo.bin", "text.txt"]);

    // The lane resolves both by hand in favour of P.
    repo.git(&lane, &["merge", "-q", "--no-edit", &pf]);
    let ours = ["merge", "-q", "--no-edit", "-X", "ours", &qf];
    repo.git(&lane, &ours);
    let outcome = run(&repo, &facts).await;
    let tip = outcome.tip.clone().expect("tip");
    for update in &outcome.plan.updates {
        assert_eq!(update.state, reconciled(&tip));
    }
    let baseline = built(&outcome);
    assert_eq!(baseline.conflicts, ["logo.bin", "text.txt"]);
    // The diff alone hides the binary, which is why the paths are stored.
    assert_eq!(changed(&repo, &baseline.sha, &tip), ["text.txt"]);
}

/// Why `old` cannot absorb the change from `c1` to `f1`.
async fn unsupported(repo: &Repo, old: &str, c1: &str, f1: &str) -> String {
    let git = repo.open().await;
    match absorb(&git, plain(old), c1, f1).await {
        Err(Unbuilt::Unsupported(why)) => why,
        other => panic!("expected an unsupported history, got {other:?}"),
    }
}

#[tokio::test]
async fn every_other_history_is_refused_by_name() {
    let repo = Repo::new();
    let upstream = repo.worktree("p");
    let first = repo.commit(&upstream, &[("p.txt", "p\n")]);
    let c1 = repo.commit(&upstream, &[("late.txt", "l\n")]);
    let old = repo.commit(&lane_at(&repo, "n", &c1), &[("n.txt", "n\n")]);
    let start = repo.tip("main");

    // Rewound, whether or not the old baseline holds the mark; one that never did but holds F1 is right as it is.
    for held in [&old, &c1, &start] {
        let why = unsupported(&repo, held, &c1, &first).await;
        assert!(why.contains("older than the mark"), "{why}");
    }
    assert_eq!(absorbed(&repo, &first, &c1, &first).await, plain(&first));

    // Two bases, once with C1 in the old baseline and once without.
    let (left, right) = (lane_at(&repo, "l", &c1), lane_at(&repo, "r", &c1));
    let l1 = repo.commit(&left, &[("l", "l\n")]);
    let r1 = repo.commit(&right, &[("r", "r\n")]);
    repo.git(&left, &["merge", "-q", "--no-edit", &r1]);
    repo.git(&right, &["merge", "-q", "--no-edit", &l1]);
    let (l2, r2) = (repo.tip("l"), repo.tip("r"));
    let elsewhere = repo.commit(&repo.worktree("e"), &[("e", "e\n")]);
    for mark in [&c1, &elsewhere] {
        let why = unsupported(&repo, &l2, mark, &r2).await;
        assert!(why.contains("have 2 merge bases"), "{why}");
    }

    let missing = "4".repeat(40);
    for (old, mark) in [(&missing, &c1), (&c1, &missing)] {
        let why = unsupported(&repo, old, mark, &l1).await;
        assert!(why.contains(&format!("lacks {missing}")), "{why}");
    }
}

#[tokio::test]
async fn only_an_adopted_lane_is_blocked_by_a_missing_baseline() {
    let repo = Repo::new();
    let orphan = repo.worktree("orphan");
    repo.git(&orphan, &["checkout", "-q", "--orphan", "alone"]);
    let unrelated = repo.commit(&orphan, &[("o.txt", "o\n")]);
    let upstream = repo.worktree("p");
    let c1 = repo.commit(&upstream, &[("p.txt", "p\n")]);
    let lane = lane_at(&repo, "n", &c1);
    let c2 = repo.commit(&lane, &[("n.txt", "n\n")]);
    let f1 = repo.commit(&upstream, &[("p.txt", "p2\n")]);
    let mut facts = facts(&repo, "n", vec![dep("p", &c1, Some(&f1))]);

    for old in [unrelated, "5".repeat(40)] {
        facts.adopted_at = Some(old.clone());
        let outcome = run(&repo, &facts).await;
        assert_unmoved(&outcome, &c2);
        let record = refusal(&outcome, 0);
        assert_eq!(record.reason, ReconcileReason::NoSafeBase);
        for part in [&*old, "edit_node(", "reconcile_upstream"] {
            assert!(record.detail.contains(part), "{}", record.detail);
        }
        let end = format!("baseline_ref {f1}");
        assert!(record.detail.ends_with(&end), "{}", record.detail);
        assert_eq!(outcome.plan.baseline, None);

        facts.adopted_at = None;
        facts.baseline = Some(plain(&old));
        let outcome = run(&repo, &facts).await;
        assert!(outcome.move_from.is_some());
        assert_eq!(outcome.plan.baseline, Some(BaselineChange::Drop));
        facts.baseline = None;
    }
}

#[tokio::test]
async fn a_merge_that_brings_a_withdrawn_mark_back_is_not_made() {
    let repo = Repo::new();
    let (start, upstream) = (repo.tip("main"), repo.worktree("p"));
    let p1 = repo.commit(&upstream, &[("p.txt", "p\n")]);
    let q1 = repo.commit(&repo.worktree("q"), &[("q.txt", "q\n")]);
    let lane = lane_at(&repo, "n", &q1);
    let tip = repo.commit(&lane, &[("n.txt", "n\n")]);
    repo.git(&repo.dir().join("wt q"), &["merge", "-q", "--no-edit", &p1]);
    let qf = repo.tip("q");
    let deps = vec![dep("p", &p1, Some(&start)), dep("q", &q1, Some(&qf))];
    let facts = facts(&repo, "n", deps);
    let outcome = run(&repo, &facts).await;
    assert_unmoved(&outcome, &tip);
    let replan = |outcome: &Outcome| {
        let detail = refusal(outcome, 0).detail.clone();
        for part in [&format!("q finished at {qf}"), &p1, "replan"] {
            assert!(detail.contains(part), "{part}: {detail}");
        }
        assert!(!detail.contains("git rebase"), "{detail}");
    };
    replan(&outcome);
    assert_eq!(outcome.plan.updates[1].state, ReconcileState::None);

    // Merged by hand, the lane holds the mark, and a rebase would only lose `q` again.
    repo.git(&lane, &["merge", "-q", "--no-edit", &qf]);
    replan(&run(&repo, &facts).await);
}
