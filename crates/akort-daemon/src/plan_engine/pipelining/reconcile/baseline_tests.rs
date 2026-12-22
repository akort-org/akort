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
    let missing = "4".repeat(40);
    for (old, base, final_sha, expected) in [
        (&f1, &c1, &f1, &f1),
        (&later, &c1, &f1, &later),
        (&c1, &c1, &f1, &f1),
        (&start, &c1, &f1, &f1),
        (&c1, &c1, &amended, &amended),
        (&missing, &missing, &f1, &f1),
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
    let tip = outcome.tip.expect("tip");
    let baseline = outcome.plan.baseline.expect("baseline");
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
    let baseline = run(&repo, &facts).await.plan.baseline.expect("baseline");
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
    let tip = outcome.tip.expect("tip");
    for update in &outcome.plan.updates {
        assert_eq!(update.state, reconciled(&tip));
    }
    let baseline = outcome.plan.baseline.expect("baseline");
    assert_eq!(baseline.conflicts, ["logo.bin", "text.txt"]);
    // The diff alone hides the binary, which is why the paths are stored.
    assert_eq!(changed(&repo, &baseline.sha, &tip), ["text.txt"]);
}

#[tokio::test]
async fn a_baseline_without_a_safe_base_blocks_the_move() {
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
    facts.adopted_at = Some(unrelated.clone());

    let outcome = run(&repo, &facts).await;
    assert_unmoved(&outcome, &c2);
    let record = refusal(&outcome, 0);
    assert_eq!(record.reason, ReconcileReason::NoSafeBase);
    assert!(record.detail.contains(&unrelated), "{}", record.detail);
    assert_eq!(outcome.plan.baseline, None);

    // A baseline that cannot even be read blocks as well, instead of being skipped.
    facts.adopted_at = Some("5".repeat(40));
    let outcome = run(&repo, &facts).await;
    assert_unmoved(&outcome, &c2);
    assert_eq!(refusal(&outcome, 0).reason, ReconcileReason::GitFailed);
}

#[tokio::test]
async fn a_diamond_settles_after_a_manual_merge_and_hides_nothing() {
    let repo = Repo::new();
    let a = repo.worktree("a");
    let a1 = repo.commit(&a, &[("lib.txt", "v1\n")]);
    let b = lane_at(&repo, "b", &a1);
    let b1 = repo.commit(&b, &[("b.txt", "b\n"), ("old.txt", "old\n")]);
    let lane = lane_at(&repo, "n", &b1);
    repo.commit(&lane, &[("n.txt", "n\n")]);
    let af = repo.commit(&a, &[("lib.txt", "v2\n")]);

    let deps = vec![dep("a", &a1, Some(&af)), dep("b", &b1, None)];
    let mut facts = facts(&repo, "n", deps);
    let outcome = run(&repo, &facts).await;
    apply(&repo, &lane, &mut facts, &outcome);
    let old = facts.baseline.clone().expect("baseline").sha;
    let expected = [A, ("b.txt", "b"), ("lib.txt", "v2"), ("old.txt", "old")];
    assert_eq!(tree(&repo, &old), files(&expected));

    repo.git(&b, &["merge", "-q", "--no-edit", &af]);
    repo.git(&b, &["rm", "-q", "old.txt"]);
    let bf = repo.commit(&b, &[("b.txt", "b2\n"), ("new.txt", "new\n")]);
    facts.deps[1].dep.final_sha = Some(bf.clone());
    let git = repo.open().await;
    for other in [&old, &repo.tip("n")] {
        let bases = git.merge_bases(other, &bf).await.expect("bases");
        assert_eq!(bases.len(), 2, "not a diamond");
    }
    let tip = repo.tip("n");
    let outcome = run(&repo, &facts).await;
    assert_unmoved(&outcome, &tip);
    assert_eq!(outcome.plan.updates[0].state, reconciled(&tip));
    assert_eq!(refusal(&outcome, 1).reason, ReconcileReason::NoSafeBase);

    repo.git(&lane, &["merge", "-q", "--no-edit", &bf]);
    let head = repo.tip("n");
    let outcome = run(&repo, &facts).await;
    assert_unmoved(&outcome, &head);
    for update in &outcome.plan.updates {
        assert_eq!(update.state, reconciled(&head));
    }
    let baseline = outcome.plan.baseline.expect("baseline");
    assert_eq!(baseline.conflicts, Vec::<String>::new());
    assert_eq!(parents(&repo, &baseline.sha), format!("{old} {bf}"));
    // The old baseline plus exactly what B changed since its mark.
    let expected = [A, ("b.txt", "b2"), ("lib.txt", "v2"), ("new.txt", "new")];
    assert_eq!(tree(&repo, &baseline.sha), files(&expected));
    let since_mark = ["b.txt", "new.txt", "old.txt"];
    assert_eq!(changed(&repo, &old, &baseline.sha), since_mark);
    assert_eq!(changed(&repo, &baseline.sha, &head), ["n.txt"]);

    // Undoing upstream's work in the lane stays visible against this baseline.
    repo.git(&lane, &["rm", "-q", "new.txt"]);
    let undone = [("b.txt", "b\n"), ("lib.txt", "v1\n"), ("old.txt", "old\n")];
    let reverted = repo.commit(&lane, &undone);
    let shown = changed(&repo, &baseline.sha, &reverted);
    let all = ["b.txt", "lib.txt", "n.txt", "new.txt", "old.txt"];
    assert_eq!(shown, all);
}
