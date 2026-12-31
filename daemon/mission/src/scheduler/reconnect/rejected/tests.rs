//! Every cell of the A9 table: what `ACTIVE` does to an account whose login the provider rejected.

use rusqlite::params;

use super::*;
use crate::error::DaemonError;
use crate::outbox::OUTBOX_KIND_SEND;
use crate::scheduler::set_account_status;
use crate::state::{AccountMeta, AgentHold, AgentMeta, DaemonState, HoldReason, MissionMeta};
use crate::storage::run_detached;
use v1::AccountLifecycleStatus::{
    AccountStatusActive as Active, AccountStatusCooldown as Cooldown,
    AccountStatusDisabled as Disabled, AccountStatusDisconnected as Disconnected,
    AccountStatusDraining as Draining,
};

const ACCOUNT: &str = "work";
const AGENT: &str = "a1";
const REJECTED: &str = "the provider rejected this login; sign in again";

/// A marked account in `status` whose only agent is held for its login.
fn seed(tx: &mut Tx, status: Status) {
    tx.sql
        .execute(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind, priority, enabled,
               refresh_owner, home_path, generation, created_at_ms, updated_at_ms, credential_epoch, rejected_epoch)
             VALUES (?1, 'codex', 'identity', 'local', 0, 1, 'local_harness', '/home', 1, 0, 0, 1, 1)",
            params![ACCOUNT],
        )
        .expect("insert the source");
    tx.put(v1::Account {
        r#ref: Some(tx.make_ref("accounts", ACCOUNT, 4)),
        harness_key: "codex".into(),
        status: Some(status as i32),
        health: Some(AccountHealth::Healthy as i32),
        sign_in_required: Some("rejected".into()),
        ..Default::default()
    });
    let meta = AccountMeta {
        pool_key: "pool".into(),
        aimd_window: 4,
        aimd_capacity: 4,
        ..Default::default()
    };
    tx.internal().accounts.insert(ACCOUNT.into(), meta);
    tx.internal()
        .missions
        .insert("m1".into(), MissionMeta::default());
    tx.put(v1::Mission {
        r#ref: Some(tx.make_ref("missions", "m1", 1)),
        root_id: AGENT.into(),
        pause_phase: Some(v1::PausePhase::Live as i32),
        ..Default::default()
    });
    tx.put(v1::Agent {
        r#ref: Some(tx.make_ref("agents", AGENT, 1)),
        thread_id: "thread-1".into(),
        role_key: "implementer".into(),
        state: Some(v1::AgentState::NeedsYou as i32),
        ..Default::default()
    });
    tx.put(v1::Pin {
        r#ref: Some(tx.make_ref("pins", AGENT, 1)),
        agent_id: AGENT.into(),
        route: Some(v1::RouteTarget {
            environment_id: "env".into(),
            harness_key: "codex".into(),
            model_key: "gpt".into(),
            pool_key: "pool".into(),
            execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
            ..Default::default()
        }),
        account_key: ACCOUNT.into(),
        generation: 1,
        ..Default::default()
    });
    let reason = HoldReason::Credential {
        account: ACCOUNT.into(),
    };
    let meta = AgentMeta {
        mission_id: "m1".into(),
        turn_id: "turn-1".into(),
        turn_settled: true,
        hold: Some(AgentHold {
            reason,
            since_ms: 0,
        }),
        ..Default::default()
    };
    tx.internal().agents.insert(AGENT.into(), meta);
}

/// Runs `body` on [`seed`]; what it changes is not rolled back before it returns.
fn marked(status: Status, body: impl FnOnce(&mut Tx)) {
    let now = chrono::Utc::now();
    run_detached(&mut DaemonState::default(), "env", now, |tx| {
        seed(tx, status);
        body(tx);
        Ok(())
    })
    .expect("ledger")
    .expect("body");
}

fn read(credential: CredentialCheck) -> Option<ReconnectEvidence> {
    Some(ReconnectEvidence::Read {
        generation: 1,
        sign_ins: 0,
        sign_in: SignIn::Found,
        credential,
    })
}

fn confirmed() -> Option<ReconnectEvidence> {
    read(CredentialCheck::Confirmed { epoch: 1 })
}

/// Evidence that proves nothing, with the refusal an account that is on gets for it.
fn unproven() -> [(Option<ReconnectEvidence>, IssueCode); 3] {
    [
        (None, IssueCode::RevisionConflict),
        (Some(ReconnectEvidence::Unreadable), IssueCode::Unsupported),
        (
            Some(ReconnectEvidence::SigningIn { account: None }),
            IssueCode::GateBlocked,
        ),
    ]
}

fn activate(tx: &mut Tx, evidence: Option<ReconnectEvidence>) -> Decision {
    let request = v1::SetAccountStatusRequest {
        harness_id: "codex".into(),
        account_id: ACCOUNT.into(),
        status: Some(Active as i32),
        drain_policy: Some(v1::AccountDrainPolicy::AccountDrainKeepPins as i32),
        idempotency_key: "key".into(),
    };
    set_account_status(tx, &request, evidence)
}

fn account(tx: &Tx) -> v1::Account {
    tx.get::<v1::Account>(ACCOUNT).cloned().expect("account")
}

fn rejected_epoch(tx: &Tx) -> Option<i64> {
    let sql = "SELECT rejected_epoch FROM account_sources WHERE account_id = ?1";
    tx.sql
        .query_row(sql, [ACCOUNT], |row| row.get(0))
        .expect("the source")
}

/// The Sends of the agent, those staged in this transaction included.
fn sends(tx: &mut Tx) -> i64 {
    // A savepoint writes what is staged so far.
    tx.savepoint(|_| Ok::<(), DaemonError>(()))
        .expect("flush")
        .expect("nothing to refuse");
    let sql = "SELECT COUNT(*) FROM outbox WHERE target_id = ?1 AND kind = ?2";
    tx.sql
        .query_row(sql, params![AGENT, OUTBOX_KIND_SEND], |row| row.get(0))
        .expect("outbox")
}

fn assert_still_marked(tx: &mut Tx, status: Status, case: &str) {
    let account = account(tx);
    assert_eq!(account.status, Some(status as i32), "{case}");
    assert!(account.sign_in_required.is_some(), "{case}");
    assert!(rejected_epoch(tx).is_some(), "{case}");
    assert!(tx.internal_ref().agents[AGENT].hold.is_some(), "{case}");
    assert_eq!(sends(tx), 0, "{case}");
}

fn assert_refused(refused: &Rejection, code: IssueCode, why: Option<&str>, case: &str) {
    assert_eq!(refused.code(), Some(code), "{case}");
    let provider = refused.issue().provider.as_ref();
    let reason = provider.map(|provider| provider.reason_code.as_str());
    assert_eq!(reason, why, "{case}");
}

#[test]
fn a_confirmed_login_lifts_the_mark_and_wakes_the_held_agent_once() {
    for (before, after, health) in [
        (Active, Active, AccountHealth::Healthy),
        (Cooldown, Cooldown, AccountHealth::Healthy),
        (Disconnected, Active, AccountHealth::Unknown),
        (Disabled, Active, AccountHealth::Healthy),
        (Draining, Active, AccountHealth::Healthy),
    ] {
        marked(before, |tx| {
            let accepted = activate(tx, confirmed()).expect("accepted");
            let row = account(tx);
            assert_eq!(accepted.phase, Some(v1::ReceiptPhase::Completed));
            assert_eq!(accepted.result, row.r#ref, "{before:?}");
            assert_eq!(accepted.revision, revision(&row.r#ref), "{before:?}");
            assert_eq!(row.status, Some(after as i32), "{before:?}");
            assert_eq!(row.health, Some(health as i32), "{before:?}");
            assert_eq!(row.sign_in_required, None, "{before:?}");
            assert_eq!(rejected_epoch(tx), None, "{before:?}");
            assert_eq!(tx.internal_ref().agents[AGENT].hold, None, "{before:?}");
            assert_eq!(sends(tx), 1, "{before:?}");
        });
    }
}

#[test]
fn an_account_that_is_on_or_disconnected_is_refused_without_a_confirmed_login() {
    for status in [Active, Cooldown, Disconnected] {
        // A stale "nothing was rejected" proves no more than a rejection does.
        for credential in [CredentialCheck::Rejected, CredentialCheck::NotRejected] {
            let case = format!("{status:?} {credential:?}");
            marked(status, |tx| {
                let refused = activate(tx, read(credential)).unwrap_err();
                assert_refused(&refused, IssueCode::GateBlocked, Some(REJECTED), &case);
                assert_still_marked(tx, status, &case);
            });
        }
        for (evidence, code) in unproven() {
            let case = format!("{status:?} {evidence:?}");
            marked(status, |tx| {
                let refused = activate(tx, evidence).unwrap_err();
                assert_refused(&refused, code, None, &case);
                assert_still_marked(tx, status, &case);
            });
        }
    }
}

#[test]
fn a_turned_off_account_turns_on_with_its_mark_and_starts_nobody() {
    let rejected = [CredentialCheck::Rejected, CredentialCheck::NotRejected];
    let unproven = unproven().map(|(evidence, _)| evidence);
    let evidence: Vec<_> = rejected.map(read).into_iter().chain(unproven).collect();
    for status in [Disabled, Draining] {
        for evidence in evidence.clone() {
            let case = format!("{status:?} {evidence:?}");
            marked(status, |tx| {
                let accepted = activate(tx, evidence).expect("turned on");
                assert_eq!(accepted.revision, 5, "{case}");
                assert_still_marked(tx, Active, &case);
            });
        }
    }
}

#[test]
fn a_generation_or_an_epoch_that_moved_since_the_check_is_a_conflict() {
    for moved in [
        "UPDATE account_sources SET generation = 2",
        "UPDATE account_sources SET credential_epoch = 2, rejected_epoch = 2",
    ] {
        for status in [Active, Cooldown, Disconnected, Disabled, Draining] {
            let case = format!("{status:?} {moved}");
            marked(status, |tx| {
                assert_eq!(tx.sql.execute(moved, []).expect("move"), 1);
                let refused = activate(tx, confirmed()).unwrap_err();
                assert_refused(&refused, IssueCode::RevisionConflict, None, &case);
                assert_still_marked(tx, status, &case);
            });
        }
    }
}

#[test]
fn an_account_without_a_mark_takes_the_ordinary_path() {
    marked(Active, |tx| {
        let mut row = account(tx);
        row.sign_in_required = None;
        tx.put(row);
        let refused = activate(tx, confirmed()).unwrap_err();
        assert_refused(&refused, IssueCode::GateBlocked, None, "Active");
    });
}
