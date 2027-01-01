use super::*;

#[tokio::test]
async fn a_mission_handoff_or_rebinding_between_claim_and_settle_is_stale() {
    let root = TempDir::new("handoff");
    let (repo, base, head) = rename_repo(&root.0);
    let daemon = verify_daemon(&root.0, &repo, None).await;
    let config = config(&root.0);
    let attempt = verify(&daemon, &base, &head).await;
    assert_eq!(
        attestation(&daemon).owner_epoch,
        1,
        "the mission epoch is bound, not the request's"
    );
    let outcome = run_one(&daemon, &config, StopAt::ManifestDurable)
        .await
        .expect("run")
        .expect("claimed");
    daemon
        .host(|tx| {
            tx.internal()
                .missions
                .get_mut("mission-verify")
                .expect("mission")
                .owner_epoch = 2;
            Ok(())
        })
        .await
        .expect("host")
        .expect("handoff");
    let (stale_attempt, evidence) = (attempt.clone(), settlement(&outcome, 1));
    let settled = daemon
        .host(move |tx| settle(tx, LANE, &stale_attempt, true, None, Some(&evidence)))
        .await
        .expect("host");
    assert_eq!(
        settled.expect_err("handoff").code(),
        Some(v1::IssueCode::StaleTurn)
    );
    let host_attempt = attempt.clone();
    let host = daemon
        .host(move |tx| settle_attempt(tx, LANE, &host_attempt, true))
        .await
        .expect("host");
    assert_eq!(
        host.expect_err("handoff").code(),
        Some(v1::IssueCode::StaleTurn)
    );

    let rebound = verify(&daemon, &base, &head).await;
    daemon
        .host(|tx| {
            tx.sql
                .execute("UPDATE project_repo_bindings SET repo_root = '/elsewhere' WHERE project_id = 'project-verify'", [])
                .map_err(sql_error)
                .map(drop)
        })
        .await
        .expect("host")
        .expect("rebind");
    let rebound_settle = daemon
        .host(move |tx| settle_attempt(tx, LANE, &rebound, true))
        .await
        .expect("host");
    assert_eq!(
        rebound_settle.expect_err("rebound").code(),
        Some(v1::IssueCode::StaleTurn)
    );
    assert!(
        run_one(&daemon, &config, StopAt::Settled)
            .await
            .expect("run")
            .is_none(),
        "claim retires the stale intent"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn crash_between_journal_and_publish_settles_once_without_rerun() {
    let root = TempDir::new("journal");
    let (repo, base, head) = rename_repo(&root.0);
    let daemon = verify_daemon(&root.0, &repo, None).await;
    let config = config(&root.0);
    let attempt = verify(&daemon, &base, &head).await;
    let outcome = run_one(&daemon, &config, StopAt::Journaled)
        .await
        .expect("run")
        .expect("claimed");
    let manifest = manifest_path(&config, &outcome.manifest.digest).expect("path");
    assert!(
        !manifest.exists(),
        "nothing published before the journal is durable and the crash hits"
    );
    assert!(journal_path(&config, &attempt).expect("journal").exists());

    sweep_orphans(&daemon, &config, daemon.now())
        .await
        .expect("sweep");
    sweep_orphans(&daemon, &config, daemon.now())
        .await
        .expect("second sweep is a no-op");
    let settled = attestation(&daemon);
    assert_eq!(settled.passed, Some(true));
    assert_eq!(
        settled.claim_generation, 1,
        "settled on the original claim: no rerun"
    );
    assert_eq!(settled.diffstat, Some(outcome.manifest.counts));
    assert!(manifest.exists(), "recovery finished the publish");
    assert_eq!(outbox_state(&daemon, &attempt).await, "done");
    assert!(
        run_one(&daemon, &config, StopAt::Settled)
            .await
            .expect("run")
            .is_none()
    );
    daemon.shutdown();
}

#[test]
fn a_claim_registered_during_the_sweep_keeps_its_spool_and_snapshot() {
    let root = TempDir::new("interleave");
    let config = config(&root.0);
    let (snapshot_root, manifest_root) = roots(&config).expect("roots");
    let (live, dead) = (
        uuid::Uuid::now_v7().to_string(),
        uuid::Uuid::now_v7().to_string(),
    );
    for attempt in [&live, &dead] {
        fs::create_dir_all(snapshot_root.join(attempt)).expect("snapshot");
        let spool = spool_path(manifest_root, attempt);
        fs::create_dir_all(spool.parent().expect("dir")).expect("spool dir");
        fs::write(&spool, "{}\n").expect("spool");
    }
    let claimed = live.clone();
    sweep_files(
        &config,
        &BTreeSet::new(),
        &BTreeSet::new(),
        &[],
        Utc::now(),
        &mut || {
            in_flight().insert(claimed.clone());
        },
    );
    assert!(snapshot_root.join(&live).exists() && spool_path(manifest_root, &live).exists());
    assert!(!snapshot_root.join(&dead).exists() && !spool_path(manifest_root, &dead).exists());
    assert!(!snapshot_root.join(TRASH_DIR).exists());
    in_flight().remove(&live);
}

#[tokio::test]
async fn a_decide_for_a_stale_pr_head_writes_nothing() {
    let root = TempDir::new("stale-decide");
    let (repo, base, head) = rename_repo(&root.0);
    let daemon = verify_daemon(&root.0, &repo, None).await;
    let pr_head = head.clone();
    daemon
        .host(move |tx| {
            tx.put(v1::PullRequest {
                r#ref: Some(tx.make_ref("prs", "pr-verify", 1)),
                lane_id: LANE.into(),
                head_sha: pr_head,
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("link pr");
    verify(&daemon, &base, &head).await;
    let before = decide_state(&daemon).await;
    let receipt = daemon
        .submit(&Actor::owner(), verify_request(&daemon, &base, &base))
        .await
        .expect("submit");
    assert_eq!(
        receipt.issue.and_then(|issue| issue.code),
        Some(v1::IssueCode::StaleTurn as i32)
    );
    assert_eq!(
        decide_state(&daemon).await,
        before,
        "meta, attestation and outbox are byte-identical"
    );
    daemon.shutdown();
}

#[test]
fn an_annotated_tag_id_is_not_a_commit() {
    let root = TempDir::new("tag");
    let (repo, base, head) = rename_repo(&root.0);
    sh_git(&repo, &["tag", "-a", "v1", "-m", "release", &head]);
    let tag = sh_git(&repo, &["rev-parse", "v1"]);
    assert_ne!(tag, head);
    let config = config(&root.0);
    for (b, h) in [(base.as_str(), tag.as_str()), (tag.as_str(), head.as_str())] {
        let outcome = run_attempt(&spec(&repo, b, h), &config).expect("attempt");
        assert_eq!(
            (outcome.passed, outcome.reason.as_deref()),
            (false, Some(NOT_A_COMMIT))
        );
    }
}

#[tokio::test]
async fn a_failed_publish_keeps_the_claim_and_settles_once_on_retry() {
    let root = TempDir::new("publish-fault");
    let (repo, base, head) = rename_repo(&root.0);
    let daemon = verify_daemon(&root.0, &repo, None).await;
    let config = config(&root.0);
    let attempt = verify(&daemon, &base, &head).await;
    PUBLISH_FAULTS
        .lock()
        .expect("faults")
        .insert(attempt.clone(), 2);
    run_one(&daemon, &config, StopAt::Settled)
        .await
        .expect_err("publish fails");
    let (_, manifest_root) = roots(&config).expect("roots");
    for pass in 0..2 {
        assert_eq!(
            outbox_state(&daemon, &attempt).await,
            "claimed",
            "pass {pass}: claim kept"
        );
        assert!(
            spool_path(manifest_root, &attempt).exists(),
            "pass {pass}: spool kept"
        );
        assert!(
            journal_path(&config, &attempt).expect("journal").exists(),
            "pass {pass}: journal kept"
        );
        assert_eq!(attestation(&daemon).passed, None);
        sweep_orphans(&daemon, &config, daemon.now())
            .await
            .expect("sweep");
    }
    let settled = attestation(&daemon);
    assert_eq!(
        (settled.passed, settled.claim_generation),
        (Some(true), 1),
        "settled on the first claim: no rerun"
    );
    assert_eq!(outbox_state(&daemon, &attempt).await, "done");
    sweep_orphans(&daemon, &config, daemon.now())
        .await
        .expect("idle sweep");
    assert_eq!(attestation(&daemon), settled, "settled exactly once");
    assert!(
        run_one(&daemon, &config, StopAt::Settled)
            .await
            .expect("run")
            .is_none()
    );
    assert!(
        RECOVERY_EVENTS
            .lock()
            .expect("events")
            .iter()
            .all(|(id, _)| *id != attempt),
        "never cleaned or re-queued"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn overlapping_recoveries_clean_and_requeue_a_stranded_claim_once() {
    let root = TempDir::new("single-flight");
    let (repo, base, head) = rename_repo(&root.0);
    let daemon = verify_daemon(&root.0, &repo, None).await;
    let config = config(&root.0);
    let attempt = verify(&daemon, &base, &head).await;
    daemon
        .host(claim_next)
        .await
        .expect("host")
        .expect("claim")
        .expect("pending");
    in_flight().remove(&attempt);
    let (first, second) = tokio::join!(
        sweep_orphans(&daemon, &config, daemon.now()),
        sweep_orphans(&daemon, &config, daemon.now()),
    );
    first.expect("first");
    second.expect("second");
    let events: Vec<&'static str> = RECOVERY_EVENTS
        .lock()
        .expect("events")
        .iter()
        .filter(|(id, _)| *id == attempt)
        .map(|(_, event)| *event)
        .collect();
    assert_eq!(events, ["clean", "requeue"]);
    assert_eq!(outbox_state(&daemon, &attempt).await, "pending");
    daemon.shutdown();
}

#[test]
fn folder_grant_allows_descendants_while_unmarked_file_grant_does_not() {
    let folder = PathScope::Granted(BTreeSet::from(["web/client.v2/".to_owned()]));
    assert!(folder.allows("web/client.v2/App.tsx"));
    assert!(folder.allows("web/client.v2/nested/Button.tsx"));
    assert!(folder.allows("./web/client.v2/App.tsx"));
    assert!(!folder.allows("web/client.v2"));
    assert!(!folder.allows("web/client.v20/App.tsx"));
    assert!(!folder.allows("web/other/App.tsx"));

    let unmarked = PathScope::Granted(BTreeSet::from(["web/client.v2".to_owned()]));
    assert!(unmarked.allows("web/client.v2"));
    assert!(
        !unmarked.allows("web/client.v2/App.tsx"),
        "unmarked web/client.v2 must NOT cover web/client.v2/App.tsx"
    );
}

#[tokio::test]
async fn claim_next_preserves_trailing_slash_on_folder_grants_and_blocks_unmarked_descendant() {
    let root = TempDir::new("folder-grant-verify");
    let repo = root.0.join("repo");
    fs::create_dir_all(repo.join("web/client.v2")).expect("dir");
    sh_git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("README.md"), "init\n").expect("readme");
    let base = commit_all(&repo, "base");
    fs::write(repo.join("web/client.v2/App.tsx"), "export const x = 1;\n").expect("app");
    let head = commit_all(&repo, "ui");

    let daemon = verify_daemon(&root.0, &repo, None).await;
    let cfg = config(&root.0);
    // Grant slash-marked folder `web/client.v2/`: claim_next must keep the trailing `/` and pass.
    daemon
        .host(|tx| {
            tx.put(v1::FileLock {
                r#ref: Some(tx.make_ref("file_locks", &format!("{REPO_ID}:web/client.v2/"), 1)),
                repo_id: REPO_ID.into(),
                canonical_path: "web/client.v2/".into(),
                holder_lane_id: LANE.into(),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("lock");
    let _attempt = verify(&daemon, &base, &head).await;
    let outcome = run_one(&daemon, &cfg, StopAt::Settled)
        .await
        .expect("run")
        .expect("outcome");
    assert!(outcome.passed, "folder grant should pass: {outcome:?}");
    daemon.shutdown();

    // Now repeat with unmarked `web/client.v2` (no trailing `/`): must reject `web/client.v2/App.tsx`.
    let root_unmarked = TempDir::new("unmarked-grant-verify");
    let daemon_unmarked = verify_daemon(&root_unmarked.0, &repo, None).await;
    let cfg_unmarked = config(&root_unmarked.0);
    daemon_unmarked
        .host(|tx| {
            tx.put(v1::FileLock {
                r#ref: Some(tx.make_ref("file_locks", &format!("{REPO_ID}:web/client.v2"), 1)),
                repo_id: REPO_ID.into(),
                canonical_path: "web/client.v2".into(),
                holder_lane_id: LANE.into(),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("lock");
    let _attempt2 = verify(&daemon_unmarked, &base, &head).await;
    let outcome2 = run_one(&daemon_unmarked, &cfg_unmarked, StopAt::Settled)
        .await
        .expect("run")
        .expect("outcome");
    assert!(!outcome2.passed, "unmarked file grant must not cover child");
    assert_eq!(
        outcome2.reason.as_deref(),
        Some("OUT_OF_SCOPE:web/client.v2/App.tsx")
    );
    daemon_unmarked.shutdown();
}

#[tokio::test]
async fn a_baseline_disagreeing_with_the_adoption_sha_is_rejected() {
    let root = TempDir::new("adopt-baseline");
    let (repo, base, head) = rename_repo(&root.0);
    let daemon = verify_daemon(&root.0, &repo, None).await;
    adopt(&daemon, "agent-adopter", &base, &[]).await;
    let request = verify_request(&daemon, &head, &head);
    let decided = daemon
        .host(move |tx| plan_verify_lane(tx, &request).map(drop))
        .await
        .expect("host");
    assert_eq!(
        decided.expect_err("un-adopted baseline").code(),
        Some(v1::IssueCode::InvalidArgument)
    );
    let attempt = verify(&daemon, &base, &head).await;
    let row = daemon
        .host(move |tx| Ok(attempt_row(tx, &attempt)?.expect("row").binding))
        .await
        .expect("host")
        .expect("binding");
    assert_eq!(row.adopted_at_sha.as_deref(), Some(base.as_str()));
    daemon.shutdown();
}

#[tokio::test]
async fn paths_dirty_at_adoption_are_not_out_of_scope_but_new_unowned_paths_are() {
    let root = TempDir::new("adopt-dirty");
    let repo = root.0.join("repo");
    fs::create_dir_all(&repo).expect("repo dir");
    sh_git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("a.txt"), "one\n").expect("write");
    fs::write(repo.join("notes.txt"), "draft\n").expect("write");
    let base = commit_all(&repo, "base");
    fs::write(repo.join("a.txt"), "ONE\n").expect("write");
    fs::write(repo.join("notes.txt"), "draft two\n").expect("write");
    let head = commit_all(&repo, "own work plus preexisting notes");
    fs::write(repo.join("c.txt"), "new\n").expect("write");
    let wider = commit_all(&repo, "new unowned path");

    let unadopted_root = TempDir::new("adopt-dirty-none");
    let unadopted = verify_daemon(&unadopted_root.0, &repo, None).await;
    verify(&unadopted, &base, &head).await;
    let outcome = run_one(&unadopted, &config(&unadopted_root.0), StopAt::Settled)
        .await
        .expect("run")
        .expect("claimed");
    assert_eq!(outcome.reason.as_deref(), Some("OUT_OF_SCOPE:notes.txt"));
    unadopted.shutdown();

    let daemon = verify_daemon(&root.0, &repo, None).await;
    let config = config(&root.0);
    adopt(&daemon, "agent-adopter", &base, &["./notes.txt"]).await;
    verify(&daemon, &base, &head).await;
    let outcome = run_one(&daemon, &config, StopAt::Settled)
        .await
        .expect("run")
        .expect("claimed");
    assert!(
        outcome.passed,
        "preexisting dirty path is exempt: {outcome:?}"
    );

    verify(&daemon, &base, &wider).await;
    let outcome = run_one(&daemon, &config, StopAt::Settled)
        .await
        .expect("run")
        .expect("claimed");
    assert_eq!(outcome.reason.as_deref(), Some("OUT_OF_SCOPE:c.txt"));
    daemon.shutdown();
}

#[tokio::test]
async fn a_reassignment_or_readoption_after_verify_stales_the_attempt() {
    let root = TempDir::new("adopt-stale");
    let (repo, base, head) = rename_repo(&root.0);
    let daemon = verify_daemon(&root.0, &repo, None).await;
    let config = config(&root.0);
    adopt(&daemon, "agent-adopter", &base, &[]).await;

    let reassigned = verify(&daemon, &base, &head).await;
    daemon
        .host(|tx| {
            let mut node = tx.get::<v1::PlanNode>(LANE).cloned().expect("lane");
            node.owner = "agent-other".into();
            tx.put(node);
            Ok(())
        })
        .await
        .expect("host")
        .expect("reassign");
    let settled = daemon
        .host(move |tx| settle_attempt(tx, LANE, &reassigned, true))
        .await
        .expect("host");
    assert_eq!(
        settled.expect_err("reassigned").code(),
        Some(v1::IssueCode::StaleTurn)
    );
    assert!(
        run_one(&daemon, &config, StopAt::Settled)
            .await
            .expect("run")
            .is_none(),
        "claim retires the stale intent"
    );

    adopt(&daemon, "agent-adopter", &base, &[]).await;
    let readopted = verify(&daemon, &base, &head).await;
    adopt(&daemon, "agent-adopter", &head, &[]).await;
    let settled = daemon
        .host(move |tx| settle_attempt(tx, LANE, &readopted, true))
        .await
        .expect("host");
    assert_eq!(
        settled.expect_err("re-adopted").code(),
        Some(v1::IssueCode::StaleTurn)
    );
    daemon.shutdown();
}

#[tokio::test]
async fn a_reconciled_baseline_replaces_the_adopted_one_and_stales_the_attempt_in_flight() {
    let root = TempDir::new("reconciled-baseline");
    let (repo, base, head) = rename_repo(&root.0);
    let daemon = verify_daemon(&root.0, &repo, None).await;
    adopt(&daemon, "agent-adopter", &base, &[]).await;
    let in_flight = verify(&daemon, &base, &head).await;
    store_baseline(&daemon, &head, &[]).await;
    let settled = daemon
        .host(move |tx| settle_attempt(tx, LANE, &in_flight, true))
        .await
        .expect("host");
    assert_eq!(
        settled
            .expect_err("verified against the old baseline")
            .code(),
        Some(v1::IssueCode::StaleTurn)
    );
    let stale = verify_request(&daemon, &base, &head);
    let refused = daemon
        .host(move |tx| plan_verify_lane(tx, &stale).map(drop))
        .await
        .expect("host");
    assert_eq!(
        refused
            .expect_err("the adopted sha is no longer enforced")
            .code(),
        Some(v1::IssueCode::InvalidArgument)
    );
    verify(&daemon, &head, &head).await;
    daemon.shutdown();
}

#[tokio::test]
async fn an_omitted_baseline_defaults_only_for_a_lane_with_deps() {
    let root = TempDir::new("default-baseline");
    let (repo, base, head) = rename_repo(&root.0);
    let daemon = verify_daemon(&root.0, &repo, None).await;
    let omitted = v1::PlanVerifyLaneRequest {
        baseline_ref: None,
        ..verify_request(&daemon, &base, &head)
    };
    let request = omitted.clone();
    let refused = daemon
        .host(move |tx| plan_verify_lane(tx, &request).map(drop))
        .await
        .expect("host");
    assert_eq!(
        refused.expect_err("no deps, no default").code(),
        Some(v1::IssueCode::InvalidArgument)
    );
    let c1 = base.clone();
    let request = omitted.clone();
    daemon
        .host(move |tx| {
            owe(tx, &c1)?;
            plan_verify_lane(tx, &request).map(drop)
        })
        .await
        .expect("host")
        .expect("C1 of the single dep");
    assert_eq!(attestation(&daemon).baseline_id, base);

    store_baseline(&daemon, &head, &[]).await;
    daemon
        .host(move |tx| plan_verify_lane(tx, &omitted).map(drop))
        .await
        .expect("host")
        .expect("stored baseline");
    assert_eq!(attestation(&daemon).baseline_id, head);
    verify(&daemon, &base, &head).await;
    assert_eq!(
        attestation(&daemon).baseline_id,
        base,
        "a lane that was not adopted may still name its own baseline"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn a_baseline_conflict_path_needs_a_held_grant_not_a_dirty_exemption() {
    let root = TempDir::new("conflict-ownership");
    let (repo, base, head) = rename_repo(&root.0);
    let daemon = verify_daemon(&root.0, &repo, None).await;
    let config = config(&root.0);
    adopt(&daemon, "agent-adopter", &base, &["logo.png"]).await;
    store_baseline(&daemon, &base, &["a.txt", "logo.png"]).await;
    verify(&daemon, &base, &head).await;
    let outcome = run_one(&daemon, &config, StopAt::Settled)
        .await
        .expect("run")
        .expect("claimed");
    assert!(!outcome.passed);
    assert_eq!(outcome.reason.as_deref(), Some("OUT_OF_SCOPE:logo.png"));

    daemon
        .host(|tx| {
            tx.put(v1::FileLock {
                r#ref: Some(tx.make_ref("file_locks", &format!("{REPO_ID}:logo.png"), 1)),
                repo_id: REPO_ID.into(),
                canonical_path: "logo.png".into(),
                holder_lane_id: LANE.into(),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("grant");
    verify(&daemon, &base, &head).await;
    let outcome = run_one(&daemon, &config, StopAt::Settled)
        .await
        .expect("run")
        .expect("claimed");
    assert!(outcome.passed, "every conflict path is held: {outcome:?}");
    daemon.shutdown();
}

#[tokio::test]
async fn only_a_passing_settlement_asks_the_reconciler_for_a_proof() {
    let root = TempDir::new("attested-hook");
    let (repo, base, head) = rename_repo(&root.0);
    let daemon = verify_daemon(&root.0, &repo, None).await;
    let c1 = base.clone();
    daemon
        .host(move |tx| owe(tx, &c1))
        .await
        .expect("host")
        .expect("dep");
    for (passed, intents) in [(false, 0_i64), (true, 1)] {
        let attempt = verify(&daemon, &base, &head).await;
        daemon
            .host(move |tx| settle_attempt(tx, LANE, &attempt, passed))
            .await
            .expect("host")
            .expect("settle");
        let queued: i64 = crate::internal::store(&daemon)
            .read_sql(|sql| {
                Ok(sql.query_row(
                    "SELECT count(*) FROM outbox WHERE kind = 'plan_reconcile'",
                    [],
                    |row| row.get(0),
                )?)
            })
            .await
            .expect("count");
        assert_eq!(queued, intents);
    }
    daemon.shutdown();
}
