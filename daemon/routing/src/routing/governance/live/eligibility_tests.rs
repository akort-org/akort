//! T48: a marked account is closed to new pins, usable counts, and agents already pinned to it.

use rusqlite::{Connection, params};

use super::*;
use crate::capacity::{InFlight, account_admits, account_dispatch_eligible, account_open};
use crate::routing::accounts::usable::is_usable;
use crate::storage::run_detached;

fn db_with_local_source() -> Connection {
    let mut conn = Connection::open_in_memory().expect("open");
    crate::storage::migrate_schema(&mut conn).expect("migrate");
    conn.execute(
        "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
           priority, enabled, refresh_owner, home_path, created_at_ms, updated_at_ms)
         VALUES ('acct', 'codex', 'org-1', 'local', 0, 1, 'local_harness', '/tmp/home', 1, 1)",
        params![],
    )
    .expect("insert source");
    conn
}

fn state_with_account(sign_in_required: Option<&str>) -> DaemonState {
    let mut state = DaemonState::default();
    run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        tx.put(v1::Account {
            r#ref: Some(tx.make_ref("accounts", "acct", 1)),
            harness_key: "codex".into(),
            status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
            health: Some(v1::AccountHealth::Healthy as i32),
            sign_in_required: sign_in_required.map(str::to_owned),
            ..Default::default()
        });
        Ok(())
    })
    .expect("storage")
    .expect("commit");
    state
}

fn warm_input<'a>(route: &'a v1::RouteTarget) -> GovernanceInput<'a> {
    GovernanceInput {
        kind: DispatchKind::WarmReuse,
        requester: ApprovalRequester {
            mission_id: "m",
            agent_id: "a",
        },
        role: "implementer",
        route,
        adapter_key: "codex",
        dispatch_account_key: "acct",
        endpoint_fingerprint: None,
        chain_entry: ChainEntry::Standard,
        standard_primary_model: None,
    }
}

#[test]
fn pinned_agent_gets_no_further_turn_on_a_marked_account() {
    let conn = db_with_local_source();
    let route = v1::RouteTarget {
        environment_id: "env".into(),
        harness_key: "codex".into(),
        model_key: "gpt-6.2".into(),
        pool_key: "pool-codex".into(),
        ..Default::default()
    };
    let in_flight = InFlight::default();

    for empty_mark in [None, Some("")] {
        let open = state_with_account(empty_mark);
        let row = open.get::<v1::Account>("acct").expect("account");
        assert!(account_open(row));
        assert!(is_usable(row));
        assert!(account_admits(&open, &in_flight, "acct", 1));
        assert!(account_dispatch_eligible(&open, "acct", 1));
        let dispatch = DispatchLiveState {
            state: &open,
            now_ms: 1,
        };
        assert!(would_admit(&conn, &warm_input(&route), &dispatch).expect("would admit"));
        assert!(
            recheck_before_dispatch(&conn, &warm_input(&route), &dispatch, None, 1).is_ok(),
            "unmarked account keeps dispatching"
        );
    }

    let marked = state_with_account(Some("Sign in again."));
    let row = marked.get::<v1::Account>("acct").expect("account");
    assert!(!account_open(row));
    assert!(!is_usable(row));
    assert!(!account_admits(&marked, &in_flight, "acct", 1));
    assert!(!account_dispatch_eligible(&marked, "acct", 1));

    let dispatch = DispatchLiveState {
        state: &marked,
        now_ms: 1,
    };
    assert!(!would_admit(&conn, &warm_input(&route), &dispatch).expect("would admit"));
    assert_eq!(
        evaluate(&conn, &warm_input(&route), &dispatch, 1).expect("evaluate"),
        GovernanceDecision::Reject(RejectReason::AccountIneligible)
    );
    let recheck = recheck_before_dispatch(&conn, &warm_input(&route), &dispatch, None, 1);
    assert!(
        matches!(
            recheck,
            Err(GovernanceError::Rejected(RejectReason::AccountIneligible))
        ),
        "already-pinned agent must be refused: {recheck:?}"
    );

    let new_pin = DaemonLiveState {
        state: &marked,
        in_flight: &in_flight,
        now_ms: 1,
    };
    assert_eq!(
        evaluate(&conn, &warm_input(&route), &new_pin, 1).expect("evaluate"),
        GovernanceDecision::Reject(RejectReason::AccountIneligible)
    );
}

#[test]
fn a_draining_account_takes_turns_only_while_a_forced_drain_waits() {
    use crate::state::AccountMeta;

    let mut state = state_with_account(None);
    run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        let mut account = tx.get::<v1::Account>("acct").cloned().expect("account");
        account.status = Some(v1::AccountLifecycleStatus::AccountStatusDraining as i32);
        tx.put(account);
        Ok(())
    })
    .expect("storage")
    .expect("commit");
    for (request, takes) in [(None, false), (Some("force_drain:1".to_owned()), true)] {
        let meta = AccountMeta {
            aimd_window: 8,
            drain_request: request,
            ..Default::default()
        };
        state.internal.accounts.insert("acct".into(), meta);
        assert_eq!(account_dispatch_eligible(&state, "acct", 1), takes);
        assert!(!account_admits(&state, &InFlight::default(), "acct", 1));
    }
}
