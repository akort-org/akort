use super::*;

#[tokio::test]
async fn an_outside_merge_leaves_an_obliged_lane_open_until_its_gate_passes() {
    for obliged in [false, true] {
        let (_s, daemon, vault) = seeded("land-outside").await;
        stage(&daemon, HEAD, [P, P, P]).await;
        edit(&daemon, move |tx| {
            if obliged {
                oblige(tx, HEAD);
            }
            fail_a_check(tx);
            set_queue(tx, PR, v1::MergeQueueState::Merged);
        })
        .await;
        let forge = Recorder::default();
        drain(&daemon, &forge, &vault).await;
        assert_eq!(
            lane_done(&daemon),
            !obliged,
            "only a lane with obligations is held to the full gate"
        );
        let cleanup = if obliged { FAILED } else { OK };
        assert_eq!(
            stage_states(&daemon, HEAD),
            vec![Some(OK), Some(OK), Some(cleanup)],
            "the merge is recorded either way"
        );
        assert_eq!(
            outbox_state(&daemon, &landing_key(HEAD)).await.as_deref(),
            Some("done")
        );
        if obliged {
            edit(&daemon, clear_lane_blockers).await;
            retry_stage(&daemon, format!("{}:2", landing_key(HEAD))).await;
            drain(&daemon, &forge, &vault).await;
            assert!(lane_done(&daemon), "supplied evidence finishes the landing");
            assert_eq!(stage_states(&daemon, HEAD), vec![Some(OK); 3]);
        }
        assert!(forge.merges.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn a_gate_lost_during_the_merge_call_records_the_merge_and_keeps_the_lane_open() {
    for obliged in [false, true] {
        let (_s, daemon, _vault) = seeded("land-lost-gate").await;
        stage(&daemon, HEAD, [P, P, P]).await;
        if obliged {
            edit(&daemon, |tx| oblige(tx, HEAD)).await;
        }
        let row = daemon
            .query_ledger(|sql| open_forge_rows(sql).map_err(Into::into))
            .await
            .unwrap()
            .remove(0);
        let prepared = daemon
            .host(move |tx| prepare_landing(tx, &row))
            .await
            .unwrap()
            .unwrap();
        let Prep::Run(job) = prepared else {
            panic!("a settled lane reaches the forge");
        };
        edit(&daemon, fail_a_check).await;
        let step = daemon
            .host(move |tx| settle_merge(tx, &job, Ok(ForgeMergeOutcome::Merged)))
            .await
            .unwrap()
            .unwrap();
        let (expected, cleanup) = if obliged {
            (Step::Failed, FAILED)
        } else {
            (Step::Completed, OK)
        };
        assert_eq!(step, expected);
        assert_eq!(lane_done(&daemon), !obliged);
        assert_eq!(
            stage_states(&daemon, HEAD),
            vec![Some(OK), Some(OK), Some(cleanup)]
        );
        assert_eq!(
            queue_state(&daemon),
            Some(v1::MergeQueueState::Merged as i32)
        );
        assert_eq!(
            outbox_state(&daemon, &landing_key(HEAD)).await.as_deref(),
            Some("done")
        );
    }
}

#[tokio::test]
async fn a_landing_records_the_branch_head_as_the_final_sha() {
    use crate::plan_engine::pipelining::{
        CodeReady, ReconcileState, SpeculativeDep, Upstream, store,
    };
    const DEPENDENT: &str = crate::fixture::ids::NODE_ROUTE_REPLAY;
    for awaited in [false, true] {
        let (_s, daemon, vault) = seeded("land-final-sha").await;
        stage(&daemon, FULL_HEAD, [P, P, P]).await;
        edit(&daemon, move |tx| {
            update_pr(tx, PR, |pr| {
                pr.head_sha = FULL_HEAD.to_owned();
                true
            });
            let checks: Vec<v1::PrCheck> = tx.rows::<v1::PrCheck>().values().cloned().collect();
            for mut check in checks {
                check.head_sha = FULL_HEAD.to_owned();
                tx.put(check);
            }
            let mut node = tx.get::<v1::PlanNode>(LANE).cloned().unwrap();
            node.reviewed_sha = Some(FULL_HEAD.to_owned());
            tx.put(node);
            tx.internal().nodes.modify(LANE, |meta| {
                meta.attestation.as_mut().unwrap().head_sha = FULL_HEAD.to_owned();
            });
            let mark = CodeReady {
                code_ready: true,
                sha: "1".repeat(40),
                branch: None,
                final_sha: None,
            };
            store::put_mark(tx, LANE, mark).unwrap();
            if !awaited {
                return;
            }
            let dep = SpeculativeDep {
                base_sha: "1".repeat(40),
                consumed_contracts: BTreeMap::new(),
                final_sha: None,
                proof: None,
                bump: None,
                state: ReconcileState::None,
            };
            store::put_upstream(tx, DEPENDENT, LANE, Upstream::Speculative(dep)).unwrap();
        })
        .await;
        let forge = Recorder::default();
        forge
            .merge_answers
            .lock()
            .unwrap()
            .push(Ok(ForgeMergeOutcome::Merged));
        drain(&daemon, &forge, &vault).await;
        assert!(lane_done(&daemon));
        let (marked, owed) = daemon.read(|s| {
            let pipelining = &s.internal.pipelining;
            let owed = pipelining
                .deps_of(DEPENDENT)
                .next()
                .map(|(_, dep)| dep.clone());
            (pipelining.mark(LANE).unwrap().final_sha.clone(), owed)
        });
        assert_eq!(marked.as_deref(), Some(FULL_HEAD));
        let expected = awaited.then(|| (Some(FULL_HEAD.to_owned()), ReconcileState::None));
        assert_eq!(owed.map(|dep| (dep.final_sha, dep.state)), expected);
    }
}
