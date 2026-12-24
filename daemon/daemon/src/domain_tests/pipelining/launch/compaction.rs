//! What a prerequisite must outlive before it is folded.

use super::*;
use crate::plan_engine::pipelining::test_support::{compaction_blockers, on_compacted};

fn compact(tx: &mut Tx) -> crate::storage::Decision {
    let revision = tx.get::<v1::PlanNode>("p").expect("node").revision;
    let request = v1::CompactPlanRequest {
        meta: command_meta(v1::Target::default()),
        milestone_id: "m1".into(),
        selection: vec![v1::NodeRevisionPrecondition {
            node_id: "p".into(),
            expected_revision: revision,
        }],
        ..Default::default()
    };
    plan_engine::compact_plan(tx, &request)
}

#[tokio::test]
async fn compaction_waits_for_unfinished_dependents() {
    let fixture = Fixture::new();
    let body = |tx: &mut Tx| {
        let edge = pair(tx, UnlockOn::CodeReady, "")?;
        finish(tx, "p");
        assert_eq!(compaction_blockers(tx, &ids(&["p"]))?, 0, "unmarked");
        mark(tx, Some(sha('1')))?;
        assert_eq!(compaction_blockers(tx, &ids(&["p"]))?, 1, "no row");
        let Some(Upstream::Speculative(dep)) = speculative(&[], Some(sha('1'))) else {
            unreachable!()
        };
        let settled = SpeculativeDep {
            state: ReconcileState::Clean,
            ..dep
        };
        store::put_upstream(tx, "n", "p", Upstream::Speculative(settled))?;
        let refused = compact(tx).expect_err("settled but unfinished");
        assert_eq!(refused.code(), Some(v1::IssueCode::GateBlocked));
        assert!(tx.get::<v1::PlanNode>("p").is_some());

        finish(tx, "n");
        compact(tx)?;
        let left = &tx.internal_ref().pipelining;
        assert!(left.nodes.is_empty() && left.upstreams.is_empty());
        let key = ref_id(&edge.r#ref);
        assert_eq!(left.policy(&key), UnlockOn::CodeReady, "the edge survives");
        tx.remove::<v1::Edge>(&key);
        on_compacted(tx, &ids(&["p"]))?;
        assert!(tx.internal_ref().pipelining.is_empty());
        Ok(())
    };
    fixture.run(body).await.expect("decide");
}

/// `n` is done and settled on `p`, but its old landing may still ask the forge for a merge.
#[tokio::test]
async fn compaction_waits_for_the_landings_of_finished_dependents() {
    let fixture = Fixture::new();
    let body = |tx: &mut Tx| {
        pair(tx, UnlockOn::CodeReady, "")?;
        mark(tx, Some(sha('1')))?;
        record(tx, "n", LaunchKind::Launch)?;
        for id in ["p", "n"] {
            finish(tx, id);
        }
        let row = "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, created_cursor)
                   VALUES (?1, ?1, 'plan_nodes', ?2, x'', ?3, 1)
                   ON CONFLICT(intent_key) DO UPDATE SET target_id = ?2, state = ?3";
        for kind in ["land_lane", "retry_landing"] {
            for (lane, state, blocked) in [
                ("n", "pending", 1),
                ("n", "claimed", 1),
                ("elsewhere", "pending", 0),
                ("n", "done", 0),
            ] {
                tx.sql.execute(row, [kind, lane, state]).expect("row");
                let found = compaction_blockers(tx, &ids(&["p"]))?;
                assert_eq!(found, blocked, "{kind} {lane} {state}");
            }
        }
        tx.sql
            .execute(row, ["land_lane", "n", "pending"])
            .expect("row");
        let refused = compact(tx).expect_err("the landing is open");
        let blocker = refused.issue().blockers.clone().expect("blocker");
        assert_eq!(blocker.kind, "speculative_deps");
        assert!(row_of_n(tx).is_some(), "the lane keeps its obligation");
        tx.sql
            .execute(row, ["land_lane", "n", "done"])
            .expect("row");
        compact(tx)?;
        assert_eq!(row_of_n(tx), None);
        Ok(())
    };
    fixture.run(body).await.expect("decide");
}

fn row_of_n(tx: &Tx) -> Option<Upstream> {
    super::row(tx)
}
