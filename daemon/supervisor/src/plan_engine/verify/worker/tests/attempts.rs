use super::*;

#[test]
fn rename_with_one_line_edit_passes_and_persists_a_durable_manifest() {
    let root = TempDir::new("rename");
    let (repo, base, head) = rename_repo(&root.0);
    let config = config(&root.0);
    let spec = spec(&repo, &base, &head);
    let outcome = run_attempt(&spec, &config).expect("attempt");
    assert!(outcome.passed, "{outcome:?}");
    let counts = DiffCounts {
        files: 1,
        added: 1,
        removed: 1,
    };
    assert_eq!(outcome.manifest.counts, counts);
    assert_eq!(
        read_manifest_counts(&config, &outcome.manifest.digest).expect("counts"),
        counts
    );
    let lines = manifest_lines(&config, &outcome);
    assert_eq!(lines.len(), 4, "header, one entry, outcome, counts");
    assert_eq!(lines[1]["change_kind"], "R");
    assert_eq!(lines[1]["path"], "b.txt");
    assert_eq!(
        read_journal(&config, &spec.attempt_id).expect("journal"),
        Some(outcome)
    );
    assert!(
        !root.0.join("verify/wt").join(&spec.attempt_id).exists(),
        "snapshot removed"
    );
    assert!(
        dir_entries(&root.0.join("verify/manifests/spool")).is_empty(),
        "spool renamed away"
    );
    assert!(
        sh_git(&repo, &["worktree", "list", "--porcelain"])
            .lines()
            .filter(|l| l.starts_with("worktree "))
            .count()
            == 1
    );
}

#[test]
fn grant_check_covers_both_rename_paths_and_discards_entries() {
    let root = TempDir::new("scope");
    let (repo, base, head) = rename_repo(&root.0);
    let config = config(&root.0);
    let only_dst = AttemptSpec {
        scope: PathScope::Granted(BTreeSet::from(["b.txt".to_owned()])),
        ..spec(&repo, &base, &head)
    };
    let outcome = run_attempt(&only_dst, &config).expect("attempt");
    assert!(!outcome.passed);
    assert_eq!(outcome.reason.as_deref(), Some("OUT_OF_SCOPE:a.txt"));
    assert_eq!(outcome.manifest.counts, DiffCounts::default());
    assert_eq!(
        manifest_lines(&config, &outcome).len(),
        3,
        "no entries survive an abort"
    );
    let both = AttemptSpec {
        scope: PathScope::Granted(BTreeSet::from(["a.txt".to_owned(), "b.txt".to_owned()])),
        ..spec(&repo, &base, &head)
    };
    assert!(run_attempt(&both, &config).expect("attempt").passed);
}

#[test]
fn commands_run_in_the_snapshot_and_mutations_fail_the_attempt() {
    let root = TempDir::new("mutate");
    let (repo, base, head) = rename_repo(&root.0);
    let config = config(&root.0);
    let outside_target = AttemptSpec {
        commands: vec![shell(
            r#"test -f b.txt && test -n "$CARGO_TARGET_DIR" && case "$CARGO_TARGET_DIR" in "$PWD"*) exit 1;; esac"#,
        )],
        ..spec(&repo, &base, &head)
    };
    let clean = run_attempt(&outside_target, &config).expect("attempt");
    assert!(clean.passed, "{clean:?}");
    for script in [
        "echo x >> b.txt",
        "touch untracked.txt",
        "git -c user.name=t -c user.email=t@t commit -q --allow-empty -m x",
    ] {
        let mutating = AttemptSpec {
            commands: vec![shell(script)],
            ..spec(&repo, &base, &head)
        };
        let outcome = run_attempt(&mutating, &config).expect("attempt");
        assert_eq!(
            outcome.reason.as_deref(),
            Some(SNAPSHOT_MUTATED),
            "{script}"
        );
        assert!(!outcome.passed);
    }
    assert_eq!(
        sh_git(&repo, &["status", "--porcelain"]),
        "",
        "the bound repo is never touched"
    );
    let failing = AttemptSpec {
        commands: vec![shell("exit 3")],
        ..spec(&repo, &base, &head)
    };
    assert_eq!(
        run_attempt(&failing, &config)
            .expect("attempt")
            .reason
            .as_deref(),
        Some("COMMAND_FAILED:0")
    );
}

#[test]
fn failed_entries_keep_the_first_twenty_and_count_all() {
    let root = TempDir::new("failed");
    let repo = root.0.join("repo");
    fs::create_dir_all(&repo).expect("repo");
    sh_git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("keep.txt"), "keep\n").expect("write");
    let base = commit_all(&repo, "base");
    for i in 0..25 {
        fs::write(
            repo.join(format!("c{i:02}.txt")),
            "<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> x\n",
        )
        .expect("write");
    }
    let head = commit_all(&repo, "head");
    let config = config(&root.0);
    let outcome = run_attempt(&spec(&repo, &base, &head), &config).expect("attempt");
    assert_eq!(outcome.reason.as_deref(), Some(FAILED_ENTRIES));
    assert_eq!(outcome.failed_entries_total, 25);
    assert_eq!(outcome.failed_entries.len(), MAX_FAILED_ENTRIES);
    assert_eq!(outcome.failed_entries[0].path, "c00.txt");
    assert_eq!(outcome.failed_entries[0].status, EntryStatus::Failed as i32);
    assert_eq!(
        manifest_lines(&config, &outcome).len(),
        25 + 3,
        "every entry is spooled to disk"
    );
}

#[test]
fn unbound_repo_and_budget_fail_closed() {
    let root = TempDir::new("closed");
    let (repo, base, head) = rename_repo(&root.0);
    let config = config(&root.0);
    let unbound = AttemptSpec {
        repo: None,
        ..spec(&repo, &base, &head)
    };
    assert_eq!(
        run_attempt(&unbound, &config)
            .expect("attempt")
            .reason
            .as_deref(),
        Some(REPO_UNBOUND)
    );
    let bloated = AttemptSpec {
        budget: Some(DiffBudget {
            max_files: 1,
            max_added: 0,
        }),
        ..spec(&repo, &base, &head)
    };
    assert_eq!(
        run_attempt(&bloated, &config)
            .expect("attempt")
            .reason
            .as_deref(),
        Some(BUDGET_EXCEEDED)
    );
    let unknown = spec(&repo, &base, "no-such-rev");
    assert_eq!(
        run_attempt(&unknown, &config)
            .expect("attempt")
            .reason
            .as_deref(),
        Some(DIFF_UNAVAILABLE)
    );
}

#[tokio::test]
async fn crash_after_manifest_fsync_is_reattached_by_recovery() {
    let root = TempDir::new("crash");
    let (repo, base, head) = rename_repo(&root.0);
    let daemon = verify_daemon(&root.0, &repo, None).await;
    let config = config(&root.0);
    let attempt = verify(&daemon, &base, &head).await;
    let outcome = run_one(&daemon, &config, StopAt::ManifestDurable)
        .await
        .expect("run")
        .expect("claimed");
    assert_eq!(outbox_state(&daemon, &attempt).await, "claimed");
    assert_eq!(
        attestation(&daemon).passed,
        None,
        "nothing committed before the crash"
    );

    sweep_orphans(&daemon, &config, daemon.now())
        .await
        .expect("sweep");
    let settled = attestation(&daemon);
    assert_eq!(settled.passed, Some(true));
    assert_eq!(settled.diffstat, Some(outcome.manifest.counts));
    assert_eq!(outbox_state(&daemon, &attempt).await, "done");
    assert!(
        read_journal(&config, &attempt).expect("journal").is_none(),
        "journal consumed"
    );
    assert!(
        manifest_path(&config, &outcome.manifest.digest)
            .expect("path")
            .exists(),
        "referenced manifest kept"
    );

    let later = daemon.now() + chrono::TimeDelta::hours(25);
    sweep_orphans(&daemon, &config, later).await.expect("sweep");
    assert!(
        manifest_path(&config, &outcome.manifest.digest)
            .expect("path")
            .exists(),
        "referenced manifest survives 24 h"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn crash_before_the_manifest_requeues_and_sweeps_leftovers() {
    let root = TempDir::new("requeue");
    let (repo, base, head) = rename_repo(&root.0);
    let daemon = verify_daemon(&root.0, &repo, None).await;
    let config = config(&root.0);
    let attempt = verify(&daemon, &base, &head).await;
    let claim = daemon
        .host(claim_next)
        .await
        .expect("host")
        .expect("claim")
        .expect("pending");
    assert_eq!(
        claim.spec.scope,
        PathScope::Granted(BTreeSet::from(["a.txt".to_owned(), "b.txt".to_owned()]))
    );
    assert_eq!(claim.spec.repo.as_deref(), Some(repo.as_path()));
    in_flight().remove(&attempt);
    let leftover = root.0.join("verify/wt").join(&attempt);
    fs::create_dir_all(&leftover).expect("leftover snapshot");
    let spool = root.0.join("verify/manifests/spool");
    fs::create_dir_all(&spool).expect("spool dir");
    fs::write(spool.join(format!("{attempt}.jsonl")), "{}\n").expect("partial spool");
    let orphan = root.0.join("verify/manifests/sha256").join("0".repeat(64));
    fs::create_dir_all(orphan.parent().expect("parent")).expect("sha dir");
    fs::write(&orphan, "{}\n").expect("orphan manifest");

    sweep_orphans(&daemon, &config, daemon.now())
        .await
        .expect("sweep");
    assert_eq!(
        outbox_state(&daemon, &attempt).await,
        "pending",
        "no durable result: re-queued"
    );
    assert!(!leftover.exists() && dir_entries(&spool).is_empty());
    assert!(
        orphan.exists(),
        "unreferenced manifests wait out the 24 h grace"
    );
    sweep_orphans(
        &daemon,
        &config,
        daemon.now() + chrono::TimeDelta::hours(25),
    )
    .await
    .expect("sweep");
    assert!(!orphan.exists());

    let outcome = run_one(&daemon, &config, StopAt::Settled)
        .await
        .expect("run")
        .expect("re-claimed");
    assert!(outcome.passed);
    assert_eq!(
        attestation(&daemon).claim_generation,
        2,
        "the re-run holds a newer claim"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn exclusive_resource_without_a_verify_lease_is_gate_blocked() {
    let root = TempDir::new("lease");
    let (repo, base, head) = rename_repo(&root.0);
    let daemon = verify_daemon(&root.0, &repo, Some("gpu")).await;
    let request = verify_request(&daemon, &base, &head);
    let decided = daemon
        .host(move |tx| plan_verify_lane(tx, &request).map(drop))
        .await
        .expect("host");
    assert_eq!(
        decided.expect_err("lease required").code(),
        Some(v1::IssueCode::GateBlocked)
    );
    daemon.shutdown();
}

#[tokio::test]
async fn a_settled_attempt_never_settles_again_on_any_path() {
    let root = TempDir::new("double");
    let (repo, base, head) = rename_repo(&root.0);
    let daemon = verify_daemon(&root.0, &repo, None).await;
    let config = config(&root.0);
    let host_attempt = verify(&daemon, &base, &head).await;
    let attempt = host_attempt.clone();
    let first = daemon
        .host(move |tx| settle_attempt(tx, LANE, &attempt, false))
        .await
        .expect("host");
    assert!(first.is_ok(), "{first:?}");
    let attempt = host_attempt.clone();
    let second = daemon
        .host(move |tx| settle_attempt(tx, LANE, &attempt, true))
        .await
        .expect("host");
    assert_eq!(
        second.expect_err("double settle").code(),
        Some(v1::IssueCode::StaleTurn)
    );
    assert_eq!(
        attestation(&daemon).passed,
        Some(false),
        "the first verdict stands"
    );

    let worker_attempt = verify(&daemon, &base, &head).await;
    let outcome = run_one(&daemon, &config, StopAt::ManifestDurable)
        .await
        .expect("run")
        .expect("claimed");
    let attempt = worker_attempt.clone();
    let host_first = daemon
        .host(move |tx| settle_attempt(tx, LANE, &attempt, false))
        .await
        .expect("host");
    assert!(host_first.is_ok());
    let (attempt, evidence) = (worker_attempt.clone(), settlement(&outcome, 1));
    let worker_late = daemon
        .host(move |tx| settle(tx, LANE, &attempt, true, None, Some(&evidence)))
        .await
        .expect("host");
    assert_eq!(
        worker_late.expect_err("worker after host").code(),
        Some(v1::IssueCode::StaleTurn)
    );
    sweep_orphans(&daemon, &config, daemon.now())
        .await
        .expect("sweep");
    let settled = attestation(&daemon);
    assert_eq!(
        (settled.passed, settled.artifact_ref),
        (Some(false), None),
        "recovery cannot overwrite either"
    );
    daemon.shutdown();
}
