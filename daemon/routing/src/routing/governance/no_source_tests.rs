//! An account without an `account_sources` row is refused before its policy, quota or approval matters.

use rusqlite::Connection;

use super::*;

pub(super) fn route(model: &str) -> v1::RouteTarget {
    v1::RouteTarget {
        environment_id: "env".into(),
        harness_key: "codex".into(),
        model_key: model.into(),
        pool_key: "pool".into(),
        ..Default::default()
    }
}

pub(super) fn healthy(_: &str) -> LiveAccount {
    LiveAccount {
        eligible: true,
        remaining_quota_pct: Some(50),
        sub_percent_remaining: false,
        endpoint_fingerprint: None,
    }
}

pub(super) fn input<'a>(route: &'a v1::RouteTarget, adapter_key: &'a str) -> GovernanceInput<'a> {
    GovernanceInput {
        kind: DispatchKind::FreshLaunch,
        requester: ApprovalRequester {
            mission_id: "m",
            agent_id: "a",
        },
        role: "implementer",
        route,
        adapter_key,
        dispatch_account_key: "acct",
        endpoint_fingerprint: None,
        chain_entry: ChainEntry::Standard,
        standard_primary_model: None,
    }
}

pub(super) fn db() -> Connection {
    let mut conn = Connection::open_in_memory().expect("open");
    crate::storage::migrate_schema(&mut conn).expect("migrate");
    conn
}

#[test]
fn every_gate_refuses_an_account_without_a_source_gated_or_not() {
    let conn = db();
    for (model, gated) in [("gpt-6.2", false), ("gpt-6.3-astra", true)] {
        assert_eq!(EffectivePolicy::default_for(model).is_gated(), gated);
        let route = route(model);
        // A Local /v1 account without a row has no fingerprint either, and must not read as an invalid tuple.
        for adapter in ["codex", LOCAL_V1_ADAPTER] {
            let input = input(&route, adapter);
            assert!(
                !would_admit(&conn, &input, &healthy).expect("would admit"),
                "{adapter} {model}"
            );
            assert_eq!(
                evaluate(&conn, &input, &healthy, 1).expect("evaluate"),
                GovernanceDecision::Reject(RejectReason::AccountNotRegistered),
                "{adapter} {model}"
            );
            let recheck = recheck_before_dispatch(&conn, &input, &healthy, None, 1);
            assert!(
                matches!(
                    recheck,
                    Err(GovernanceError::Rejected(
                        RejectReason::AccountNotRegistered
                    ))
                ),
                "{adapter} {model}: {recheck:?}"
            );
        }
    }
    let asked: i64 = conn
        .query_row("SELECT COUNT(*) FROM model_approval_bindings", [], |row| {
            row.get(0)
        })
        .expect("count approvals");
    assert_eq!(asked, 0, "no owner card for an account that cannot run");
}

#[test]
fn a_local_v1_account_with_a_source_still_needs_its_endpoint() {
    let conn = db();
    conn.execute(
        "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
           priority, enabled, refresh_owner, base_url, created_at_ms, updated_at_ms)
         VALUES ('acct', 'local_v1', 'custom:acct', 'custom', 100, 1, 'none',
                 'https://gpu.example/v1', 1, 1)",
        [],
    )
    .expect("insert the source");
    let route = route("gpt-6.2");
    let refused = evaluate(&conn, &input(&route, LOCAL_V1_ADAPTER), &healthy, 1);
    assert!(
        matches!(
            refused,
            Err(GovernanceError::InvalidTuple("endpoint_fingerprint"))
        ),
        "{refused:?}"
    );
}
