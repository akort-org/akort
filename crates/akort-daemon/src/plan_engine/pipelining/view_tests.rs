use std::collections::BTreeMap;
use std::sync::Arc;

use super::*;
use crate::plan_engine::pipelining::PipeliningState;

const N: &str = "lane-n";
const P: &str = "lane-p";
const Q: &str = "lane-q";

fn sha(digit: char) -> String {
    digit.to_string().repeat(40)
}

fn state_with(rows: Vec<(&str, Upstream)>) -> DaemonState {
    let mut state = DaemonState::default();
    let rows = rows.into_iter().map(|(id, row)| (id.to_owned(), row));
    pipelining(&mut state)
        .upstreams
        .insert(N.to_owned(), rows.collect());
    state
}

fn pipelining(state: &mut DaemonState) -> &mut PipeliningState {
    Arc::make_mut(&mut state.internal.pipelining)
}

fn row(state: &DaemonState, node_id: &str, queued: &[&str]) -> v1::NodePipelining {
    let queued = queued.iter().map(|id| (*id).to_owned()).collect();
    let view = node_view(state, node_id).expect("a row");
    view.into_proto(&queued)
}

fn conflicted() -> Upstream {
    let bump = ContractBump {
        name: "api".into(),
        consumed: 1,
        published: 2,
    };
    Upstream::Speculative(SpeculativeDep {
        base_sha: sha('1'),
        consumed_contracts: BTreeMap::new(),
        final_sha: Some(sha('2')),
        proof: None,
        bump: None,
        state: ReconcileState::NeedsReconcile(NeedsReconcile {
            reason: ReconcileReason::UpstreamNotContained,
            detail: "detail".into(),
            paths: vec!["a.rs".into()],
            paths_total: 7,
            bumped_contracts: vec![bump],
        }),
    })
}

#[test]
fn a_node_without_a_mark_or_rows_has_no_view() {
    let mut state = state_with(Vec::new());
    let withdrawn = CodeReady {
        code_ready: false,
        sha: sha('1'),
        branch: None,
        final_sha: None,
    };
    pipelining(&mut state).nodes.insert(P.into(), withdrawn);
    for id in [N, P, Q] {
        assert!(node_view(&state, id).is_none(), "{id}");
    }
}

#[test]
fn the_row_carries_every_recorded_detail() {
    let state = state_with(vec![(P, conflicted()), (Q, Upstream::AfterDone)]);
    let expected = v1::NodePipelining {
        node_id: N.into(),
        state: Some(v1::ReconcileStateKind::NeedsReconcile as i32),
        upstreams: vec![
            v1::NodeUpstream {
                prerequisite_id: P.into(),
                speculative: true,
                base_sha: sha('1'),
                final_sha: Some(sha('2')),
                state: Some(v1::ReconcileStateKind::NeedsReconcile as i32),
                reconciled_sha: None,
                reason: "upstream_not_contained".into(),
                detail: "detail".into(),
                paths: vec!["a.rs".into()],
                paths_total: 7,
                bumped_contracts: vec![v1::ContractBump {
                    name: "api".into(),
                    consumed: 1,
                    published: 2,
                }],
            },
            v1::NodeUpstream {
                prerequisite_id: Q.into(),
                state: Some(v1::ReconcileStateKind::None as i32),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    assert_eq!(row(&state, N, &[P]), expected);
    assert!(row(&state, N, &[N]).reconcile_running);
}

#[test]
fn a_marked_node_reports_its_commit() {
    let mut state = DaemonState::default();
    let mark = CodeReady {
        code_ready: true,
        sha: sha('3'),
        branch: Some("p".into()),
        final_sha: Some(sha('4')),
    };
    pipelining(&mut state).nodes.insert(P.into(), mark);
    let expected = v1::NodePipelining {
        node_id: P.into(),
        code_ready: true,
        code_ready_sha: sha('3'),
        code_ready_branch: Some("p".into()),
        final_sha: Some(sha('4')),
        state: Some(v1::ReconcileStateKind::None as i32),
        ..Default::default()
    };
    assert_eq!(row(&state, P, &[]), expected);
}
