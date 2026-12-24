use super::*;

#[tokio::test]
async fn a_verified_landing_merges_at_its_head_and_cleans_up() {
    let (_s, daemon, vault) = seeded("land-merge").await;
    stage(&daemon, HEAD, [v1::LandingStageState::Succeeded, P, P]).await;
    let forge = Recorder::default();
    forge.merge_answers.lock().unwrap().extend([
        Err(ForgeError::Transient("HTTP 502".into())),
        Ok(ForgeMergeOutcome::Merged),
    ]);

    let report = drain_forge_outbox(&daemon, &forge, vault.as_ref())
        .await
        .unwrap();
    assert_eq!(
        report,
        ForgeOutboxReport {
            retryable: 1,
            ..Default::default()
        }
    );
    assert_eq!(
        outbox_state(&daemon, &landing_key(HEAD)).await.as_deref(),
        Some("pending")
    );
    assert_eq!(
        queue_state(&daemon),
        Some(v1::MergeQueueState::Merging as i32)
    );

    let report = drain_forge_outbox(&daemon, &forge, vault.as_ref())
        .await
        .unwrap();
    assert_eq!(
        report,
        ForgeOutboxReport {
            completed: 1,
            ..Default::default()
        }
    );
    assert_eq!(
        *forge.merges.lock().unwrap(),
        vec![(SLUG.to_owned(), 248, HEAD.to_owned()); 2],
        "every attempt is bound to the landing head"
    );
    assert_eq!(stage_states(&daemon, HEAD), vec![Some(OK); 3]);
    assert_eq!(
        queue_state(&daemon),
        Some(v1::MergeQueueState::Merged as i32)
    );
    assert_eq!(
        outbox_state(&daemon, &landing_key(HEAD)).await.as_deref(),
        Some("done")
    );
    let (done, locks) = daemon.read(|s| {
        (
            s.internal
                .nodes
                .get(LANE)
                .is_some_and(|m| m.done && !m.running),
            s.tables
                .file_locks
                .values()
                .filter(|l| l.holder_lane_id == LANE)
                .count(),
        )
    });
    assert!(done, "cleanup completes the lane");
    assert_eq!(locks, 0, "cleanup releases the lane's locks");

    let again = drain_forge_outbox(&daemon, &forge, vault.as_ref())
        .await
        .unwrap();
    assert_eq!(again, ForgeOutboxReport::default());
    assert_eq!(
        forge.merges.lock().unwrap().len(),
        2,
        "a settled landing never merges again"
    );
}

#[tokio::test]
async fn a_refused_merge_fails_the_stage_and_the_queue() {
    let (_s, daemon, vault) = seeded("land-conflict").await;
    stage(&daemon, HEAD, [v1::LandingStageState::Succeeded, P, P]).await;
    let forge = Recorder::default();
    forge
        .merge_answers
        .lock()
        .unwrap()
        .push(Err(ForgeError::Conflict("head sha mismatch".into())));

    let report = drain_forge_outbox(&daemon, &forge, vault.as_ref())
        .await
        .unwrap();
    assert_eq!(
        report,
        ForgeOutboxReport {
            failed: 1,
            ..Default::default()
        }
    );
    assert_eq!(
        stage_states(&daemon, HEAD),
        vec![Some(OK), Some(FAILED), Some(P as i32)]
    );
    assert_eq!(
        queue_state(&daemon),
        Some(v1::MergeQueueState::Failed as i32)
    );
    assert_eq!(
        outbox_state(&daemon, &landing_key(HEAD)).await.as_deref(),
        Some("done")
    );
}

#[tokio::test]
async fn an_unverified_landing_never_reaches_the_forge() {
    let (_s, daemon, vault) = seeded("land-blocked").await;
    stage(&daemon, HEAD, [P, P, P]).await;
    edit(&daemon, |tx| {
        let mut pr = tx.get::<v1::PullRequest>(PR).cloned().unwrap();
        pr.unresolved_count = 1;
        tx.put(pr);
    })
    .await;
    let forge = Recorder::default();

    let report = drain_forge_outbox(&daemon, &forge, vault.as_ref())
        .await
        .unwrap();
    assert_eq!(
        report,
        ForgeOutboxReport {
            failed: 1,
            ..Default::default()
        }
    );
    assert!(forge.merges.lock().unwrap().is_empty());
    assert_eq!(stage_states(&daemon, HEAD)[0], Some(FAILED));
    assert_eq!(
        queue_state(&daemon),
        Some(v1::MergeQueueState::Failed as i32)
    );
}

#[tokio::test]
async fn a_moved_head_fails_the_landing_and_a_merged_pr_settles_without_a_call() {
    let (_s, daemon, vault) = seeded("land-stale").await;
    stage(&daemon, "c0ffee9", [P, P, P]).await;
    let forge = Recorder::default();
    let report = drain_forge_outbox(&daemon, &forge, vault.as_ref())
        .await
        .unwrap();
    assert_eq!(
        report,
        ForgeOutboxReport {
            failed: 1,
            ..Default::default()
        }
    );
    assert_eq!(stage_states(&daemon, "c0ffee9"), vec![Some(FAILED); 3]);

    let (_s2, daemon, vault) = seeded("land-merged").await;
    stage(&daemon, HEAD, [P, P, P]).await;
    edit(&daemon, |tx| set_queue(tx, PR, v1::MergeQueueState::Merged)).await;
    let report = drain_forge_outbox(&daemon, &forge, vault.as_ref())
        .await
        .unwrap();
    assert_eq!(
        report,
        ForgeOutboxReport {
            completed: 1,
            ..Default::default()
        }
    );
    assert_eq!(stage_states(&daemon, HEAD), vec![Some(OK); 3]);
    assert!(forge.merges.lock().unwrap().is_empty());
}

#[tokio::test]
async fn forge_writes_send_only_at_the_current_head_and_retry_transients() {
    let (_s, daemon, vault) = seeded("forge-approve").await;
    edit(&daemon, |tx| {
        let mut pr = tx.get::<v1::PullRequest>(PR).cloned().unwrap();
        pr.repo_id = SLUG.to_owned();
        pr.approved_head_sha = Some(HEAD.to_owned());
        tx.put(pr);
        for (key, head) in [("approve-current", HEAD), ("approve-stale", "c0ffee9")] {
            let payload = ForgeApprovePayload {
                pr_id: PR.to_owned(),
                head_sha: head.to_owned(),
            };
            tx.enqueue(
                key,
                OUTBOX_KIND_FORGE_APPROVE,
                ("prs", PR),
                serde_json::to_vec(&payload).unwrap(),
            );
        }
    })
    .await;
    let forge = Recorder::default();
    *forge.approve_answer.lock().unwrap() = Some(ForgeError::RateLimited {
        after: None,
        until: None,
    });

    let report = drain_forge_outbox(&daemon, &forge, vault.as_ref())
        .await
        .unwrap();
    assert_eq!(
        report,
        ForgeOutboxReport {
            failed: 1,
            retryable: 1,
            ..Default::default()
        }
    );
    assert_eq!(
        outbox_state(&daemon, "approve-stale").await.as_deref(),
        Some("done")
    );
    assert_eq!(
        outbox_state(&daemon, "approve-current").await.as_deref(),
        Some("pending")
    );

    *forge.approve_answer.lock().unwrap() = None;
    let report = drain_forge_outbox(&daemon, &forge, vault.as_ref())
        .await
        .unwrap();
    assert_eq!(
        report,
        ForgeOutboxReport {
            completed: 1,
            ..Default::default()
        }
    );
    assert_eq!(*forge.approvals.lock().unwrap(), vec![HEAD.to_owned(); 2]);
}

#[tokio::test]
async fn without_a_token_the_drain_touches_nothing() {
    let (_s, daemon, _vault) = seeded("forge-no-token").await;
    stage(&daemon, HEAD, [v1::LandingStageState::Succeeded, P, P]).await;
    let forge = Recorder::default();
    let report = drain_forge_outbox(&daemon, &forge, &MemoryVault::new())
        .await
        .unwrap();
    assert_eq!(
        report,
        ForgeOutboxReport {
            retryable: 1,
            ..Default::default()
        }
    );
    assert!(forge.merges.lock().unwrap().is_empty());
    assert_eq!(
        outbox_state(&daemon, &landing_key(HEAD)).await.as_deref(),
        Some("pending")
    );
    assert_eq!(stage_states(&daemon, HEAD)[1], Some(P as i32));
    assert_eq!(
        drain_default_github_outbox(&daemon).await.unwrap(),
        ForgeOutboxReport::default()
    );
}

#[tokio::test]
async fn a_retried_merge_reverifies_blockers_at_the_same_head() {
    let (_s, daemon, vault) = seeded("land-reverify").await;
    stage(&daemon, HEAD, [v1::LandingStageState::Succeeded, P, P]).await;
    edit(&daemon, |tx| {
        let mut pr = tx.get::<v1::PullRequest>(PR).cloned().unwrap();
        pr.unresolved_count = 1;
        tx.put(pr);
    })
    .await;
    let forge = Recorder::default();
    let report = drain_forge_outbox(&daemon, &forge, vault.as_ref())
        .await
        .unwrap();
    assert_eq!(
        report,
        ForgeOutboxReport {
            failed: 1,
            ..Default::default()
        }
    );
    assert!(forge.merges.lock().unwrap().is_empty());
    assert_eq!(
        stage_states(&daemon, HEAD),
        vec![Some(OK), Some(FAILED), Some(P as i32)]
    );
    assert_eq!(
        queue_state(&daemon),
        Some(v1::MergeQueueState::Failed as i32)
    );
}

#[tokio::test]
async fn a_queued_merge_whose_head_moved_fails_instead_of_waiting() {
    let (_s, daemon, vault) = seeded("land-queued-drift").await;
    stage(
        &daemon,
        HEAD,
        [
            v1::LandingStageState::Succeeded,
            v1::LandingStageState::Running,
            P,
        ],
    )
    .await;
    edit(&daemon, |tx| set_queue(tx, PR, v1::MergeQueueState::Queued)).await;
    let forge = Recorder::default();
    *forge.pull_answer.lock().unwrap() = Some(ForgePr {
        state: ForgePrState::Open,
        head_sha: "c0ffee9".to_owned(),
        checks: Ok(Vec::new()),
    });
    let report = drain_forge_outbox(&daemon, &forge, vault.as_ref())
        .await
        .unwrap();
    assert_eq!(
        report,
        ForgeOutboxReport {
            failed: 1,
            ..Default::default()
        }
    );
    assert!(forge.merges.lock().unwrap().is_empty());
    assert_eq!(stage_states(&daemon, HEAD)[1], Some(FAILED));
}

#[tokio::test]
async fn a_stale_merge_failure_leaves_the_new_heads_queue_alone() {
    let (_s, daemon, _vault) = seeded("land-stale-fail").await;
    stage(&daemon, HEAD, [v1::LandingStageState::Succeeded, P, P]).await;
    let row = daemon
        .query_ledger(|sql| open_forge_rows(sql).map_err(Into::into))
        .await
        .unwrap()
        .remove(0);
    let job = daemon
        .host(move |tx| prepare_landing(tx, &row))
        .await
        .unwrap()
        .unwrap();
    let Prep::Run(job) = job else {
        panic!("the landing should reach the forge");
    };
    edit(&daemon, |tx| {
        update_pr(tx, PR, |pr| {
            pr.head_sha = "c0ffee9".to_owned();
            true
        });
        set_queue(tx, PR, v1::MergeQueueState::Queued);
    })
    .await;
    let step = daemon
        .host(move |tx| {
            settle_merge(
                tx,
                &job,
                Err(ForgeError::Conflict("head sha mismatch".into())),
            )
        })
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(step, Step::Failed));
    assert_eq!(
        queue_state(&daemon),
        Some(v1::MergeQueueState::Queued as i32)
    );
}

#[tokio::test]
async fn a_withdrawn_approval_is_retired_without_reaching_the_forge() {
    let (_s, daemon, vault) = seeded("forge-approve-withdrawn").await;
    edit(&daemon, |tx| {
        let mut pr = tx.get::<v1::PullRequest>(PR).cloned().unwrap();
        pr.repo_id = SLUG.to_owned();
        pr.approved_head_sha = None;
        tx.put(pr);
        let payload = ForgeApprovePayload {
            pr_id: PR.to_owned(),
            head_sha: HEAD.to_owned(),
        };
        tx.enqueue(
            "approve-withdrawn",
            OUTBOX_KIND_FORGE_APPROVE,
            ("prs", PR),
            serde_json::to_vec(&payload).unwrap(),
        );
    })
    .await;
    let forge = Recorder::default();
    let report = drain_forge_outbox(&daemon, &forge, vault.as_ref())
        .await
        .unwrap();
    assert_eq!(
        report,
        ForgeOutboxReport {
            failed: 1,
            ..Default::default()
        }
    );
    assert!(forge.approvals.lock().unwrap().is_empty());
    assert_eq!(
        outbox_state(&daemon, "approve-withdrawn").await.as_deref(),
        Some("done")
    );
}
