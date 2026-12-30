use akort_proto::v1::AccountLifecycleStatus;

use super::parked_switch::park_gated_route_switch;
use super::queued_work::{marker_labels, owner_meta, queue, reason, target_of, turn_end_hook};
use super::second_blocker::{
    ASK, answer, answer_card, assert_ran_once, close, env_target, inbox, is_parked,
    open_browser_card, open_question, parked, revoke,
};
use super::*;
use crate::daemon::Actor;
use crate::state::account_status;

const HELD: &str = "Route not started yet: ";

/// The holds the owner was told about in `agent`'s thread.
async fn holds(daemon: &AkortDaemon, agent: &str) -> Vec<String> {
    let mut labels = marker_labels(daemon, agent).await;
    labels.retain(|label| label.starts_with(HELD));
    labels
}

pub(super) async fn set_paused(daemon: &AkortDaemon, paused: bool) {
    let revision = daemon.read(|s| {
        let mission = s.get::<v1::Mission>(ids::MISSION_LIVE).expect("mission");
        mission.r#ref.as_ref().expect("ref").revision
    });
    let target = v1::Target {
        mission_id: Some(ids::MISSION_LIVE.into()),
        ..env_target()
    };
    let meta = owner_meta(target, revision);
    let owner = Actor::owner();
    let receipt = match paused {
        true => daemon.submit(&owner, v1::PauseTreeRequest { meta }).await,
        false => daemon.submit(&owner, v1::ResumeTreeRequest { meta }).await,
    }
    .expect("pause or resume");
    assert_eq!(rejected_with(&receipt), None, "{receipt:?}");
}

pub(super) async fn queue_message(daemon: &AkortDaemon, agent: &str) {
    let body = stage_task(target_of(daemon, agent), "queued task");
    let staged = daemon.submit(&Actor::owner(), body).await.expect("stage");
    let request = v1::SendRequest {
        meta: owner_meta(target_of(daemon, agent), 0),
        message_ref: staged.result,
        delivery_mode: Some(v1::SendDeliveryMode::Auto as i32),
        ..Default::default()
    };
    let sent = daemon.submit(&Actor::owner(), request).await.expect("send");
    assert_eq!(rejected_with(&sent), None, "{sent:?}");
}

fn model(daemon: &AkortDaemon, agent: &str) -> String {
    daemon.read(|s| {
        let pin = s.get::<v1::Pin>(agent).expect("pin");
        pin.route.as_ref().expect("route").model_key.clone()
    })
}

/// Ends the restart turn that a switch of the model on the same account starts.
async fn finish_restart(daemon: &AkortDaemon, agent: &str) {
    let target = agent.to_owned();
    let ended = daemon
        .host(move |tx| {
            let sql = "UPDATE outbox SET state = 'done' WHERE kind = 'restart_agent' AND state != 'done' AND target_id = ?1";
            tx.sql
                .execute(sql, [target])
                .map_err(|_| issue(IssueCode::Unsupported))
        })
        .await
        .expect("host")
        .expect("finish restart");
    assert_eq!(ended, 1, "the switch started exactly one restart");
    let (turn, pin) = daemon.active_turn(agent).expect("turn");
    let generation = daemon.active_turn_generation(agent).expect("generation");
    daemon
        .turn_boundary(agent, &turn, generation, pin)
        .await
        .expect("restart turn ends");
}

fn card_closed(daemon: &AkortDaemon) -> bool {
    daemon.read(|s| {
        let card = s.get::<v1::OwnerRequest>(ASK).expect("card");
        card.resolution.is_some()
    })
}

async fn binding_live(daemon: &AkortDaemon) -> bool {
    let sql = "SELECT revoked_at_ms IS NULL FROM browser_tab_policies WHERE binding_id = 'btb-1'";
    daemon
        .query_ledger(move |conn| {
            conn.query_row(sql, [], |row| row.get(0))
                .map_err(Into::into)
        })
        .await
        .expect("binding")
}

#[tokio::test]
async fn closing_the_last_blocker_while_paused_commits_and_resume_starts_the_route_once() {
    for browser in [true, false] {
        let (daemon, dir) = seeded_daemon("held-paused");
        let (agent, before, _) = park_gated_route_switch(&daemon).await;
        match browser {
            true => open_browser_card(&daemon, &agent).await,
            false => open_question(&daemon, &agent).await,
        }
        queue_message(&daemon, &agent).await;
        decide(&daemon, &agent, true).await;
        set_paused(&daemon, true).await;

        if browser {
            let revoked = revoke(&daemon).await;
            assert_eq!(rejected_with(&revoked), None, "{revoked:?}");
            assert!(!binding_live(&daemon).await, "the revocation stands");
        } else {
            answer(&daemon).await;
        }
        assert!(card_closed(&daemon));
        assert!(is_parked(&daemon, &agent), "the approved route is kept");
        assert_eq!(model(&daemon, &agent), ids::MODEL_CLAUDE_OPUS);
        let told = holds(&daemon, &agent).await;
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(told[0].contains("resume the mission"), "{told:?}");
        assert_eq!(inbox(&daemon, &agent).len(), 1, "the notice waits too");
        turn_end_hook(&daemon, &agent).await;
        assert_eq!(send_outbox_count(&daemon, &agent).await, 0);

        set_paused(&daemon, false).await;
        assert!(!is_parked(&daemon, &agent));
        assert_eq!(model(&daemon, &agent), "claude-sonnet");
        let after = daemon.read(|s| s.get::<v1::Pin>(&agent).expect("pin").generation);
        assert_eq!(after, before.generation + 1);
        finish_restart(&daemon, &agent).await;
        assert_ran_once(&daemon, &agent).await;
        close(daemon, &dir);
    }
}

async fn set_source_enabled(daemon: &AkortDaemon, enabled: bool) {
    let changed = daemon
        .host(move |tx| {
            // The host's own account commands write this; no queue event follows yet.
            crate::storage::commit_check::expect_silent_change(tx);
            let sql = "UPDATE account_sources SET enabled = ?2 WHERE account_id = ?1";
            tx.sql
                .execute(sql, rusqlite::params![ids::ACCOUNT_CLAUDE_MAX, enabled])
                .map_err(|_| issue(IssueCode::Unsupported))
        })
        .await
        .expect("host")
        .expect("account source");
    assert_eq!(changed, 1);
}

pub(super) async fn choose_route(daemon: &AkortDaemon, agent: &str) -> v1::Receipt {
    let request = v1::SetAgentRouteRequest {
        meta: owner_meta(target_of(daemon, agent), 0),
        agent_id: agent.to_owned(),
        target_route: Some(claude_route(SCARCE_MODEL)),
        context_policy: Some(ContextPolicy::Keep as i32),
        apply_timing: Some(RouteApplyTiming::Immediate as i32),
        expected_generation: 0,
        target_account_key: Some(ids::ACCOUNT_CLAUDE_MAX.into()),
    };
    daemon
        .submit(&Actor::owner(), request)
        .await
        .expect("choose route")
}

#[tokio::test]
async fn a_route_held_by_a_disabled_account_starts_once_when_the_owner_chooses_it_again() {
    let (daemon, dir) = seeded_daemon("held-disabled");
    let agent = parked(&daemon, false).await;
    open_question(&daemon, &agent).await;
    decide(&daemon, &agent, true).await;
    set_source_enabled(&daemon, false).await;
    answer(&daemon).await;
    assert!(is_parked(&daemon, &agent));
    let told = holds(&daemon, &agent).await;
    let label = daemon.read(|s| {
        let account = s.get::<v1::Account>(ids::ACCOUNT_CLAUDE_MAX);
        account.expect("account").label.clone()
    });
    assert_eq!(told.len(), 1, "{told:?}");
    let action = format!("choose {SCARCE_MODEL} on {label}");
    assert!(told[0].contains(&action), "{told:?}");

    let refused = choose_route(&daemon, &agent).await;
    assert_eq!(rejected_with(&refused), Some(IssueCode::GateBlocked));
    assert!(reason(&refused).contains(&label), "{refused:?}");
    assert!(is_parked(&daemon, &agent), "a refused retry keeps the hold");
    turn_end_hook(&daemon, &agent).await;
    assert_eq!(send_outbox_count(&daemon, &agent).await, 0);

    set_source_enabled(&daemon, true).await;
    let chosen = choose_route(&daemon, &agent).await;
    assert_eq!(phase(&chosen), Some(v1::ReceiptPhase::Completed));
    assert_ran_once(&daemon, &agent).await;
    close(daemon, &dir);
}

async fn claude_source(daemon: &AkortDaemon) -> v1::AccountSource {
    let request = v1::ListAccountSourcesRequest::default();
    let listed = daemon.read_account_sources(&Actor::owner(), request).await;
    let rows = listed.expect("list accounts").rows;
    rows.into_iter()
        .find(|row| ref_id(&row.r#ref) == ids::ACCOUNT_CLAUDE_MAX)
        .expect("account source")
}

fn claude_status(daemon: &AkortDaemon) -> Option<AccountLifecycleStatus> {
    daemon.read(|s| {
        let account = s.get::<v1::Account>(ids::ACCOUNT_CLAUDE_MAX);
        account_status(account.expect("account"))
    })
}

/// Makes the account Active, whatever its source says.
async fn activate_account(daemon: &AkortDaemon) {
    let harness_id = daemon.read(|s| {
        let account = s.get::<v1::Account>(ids::ACCOUNT_CLAUDE_MAX);
        account.expect("account").harness_key.clone()
    });
    let request = v1::SetAccountStatusRequest {
        idempotency_key: uuid::Uuid::now_v7().to_string(),
        harness_id,
        account_id: ids::ACCOUNT_CLAUDE_MAX.into(),
        status: Some(AccountLifecycleStatus::AccountStatusActive as i32),
        drain_policy: Some(v1::AccountDrainPolicy::AccountDrainKeepPins as i32),
    };
    let active = daemon.submit(&Actor::owner(), request).await;
    let active = active.expect("activate");
    assert_eq!(rejected_with(&active), None, "{active:?}");
}

/// Turns the account on or off the way Settings does.
async fn switch_account(daemon: &AkortDaemon, enabled: bool) {
    let owner = Actor::owner();
    let mut source = claude_source(daemon).await;
    assert_eq!(source.enabled, !enabled);
    source.enabled = enabled;
    let request = v1::UpdateAccountSourceRequest {
        meta: owner_meta(env_target(), 0),
        source: Some(source),
    };
    let updated = daemon.submit(&owner, request).await.expect("update");
    assert_eq!(rejected_with(&updated), None, "{updated:?}");
}

#[tokio::test]
async fn a_route_held_by_a_disabled_account_starts_once_when_the_account_is_turned_on() {
    for active_before in [false, true] {
        let (daemon, dir) = seeded_daemon("held-turned-on");
        let agent = parked(&daemon, false).await;
        open_question(&daemon, &agent).await;
        decide(&daemon, &agent, true).await;
        switch_account(&daemon, false).await;
        answer(&daemon).await;
        assert!(is_parked(&daemon, &agent));
        assert_eq!(holds(&daemon, &agent).await.len(), 1);
        if active_before {
            activate_account(&daemon).await;
            let active = Some(AccountLifecycleStatus::AccountStatusActive);
            assert_eq!(claude_status(&daemon), active);
            assert!(!claude_source(&daemon).await.enabled);
            assert!(is_parked(&daemon, &agent), "its source is still off");
        }
        turn_end_hook(&daemon, &agent).await;
        assert_eq!(send_outbox_count(&daemon, &agent).await, 0);

        switch_account(&daemon, true).await;
        assert_ran_once(&daemon, &agent).await;
        close(daemon, &dir);
    }
}

/// Leaves the account without its source row, which no command does.
async fn drop_source(daemon: &AkortDaemon) {
    let dropped = daemon
        .host(|tx| {
            crate::storage::commit_check::expect_silent_change(tx);
            let guard =
                "SELECT sql FROM sqlite_master WHERE name = 'account_sources_never_deleted'";
            let guard: String = tx
                .sql
                .query_row(guard, [], |row| row.get(0))
                .map_err(|_| issue(IssueCode::Unsupported))?;
            let id = ids::ACCOUNT_CLAUDE_MAX;
            tx.sql
                .execute_batch(&format!(
                    "DROP TRIGGER account_sources_never_deleted;
                     DELETE FROM account_sources WHERE account_id = '{id}'; {guard};"
                ))
                .map_err(|_| issue(IssueCode::Unsupported))
        })
        .await;
    dropped.expect("host").expect("drop the source");
}

#[tokio::test]
async fn a_route_held_by_an_active_account_starts_once_when_its_first_source_is_added() {
    let (daemon, dir) = seeded_daemon("held-first-source");
    let agent = parked(&daemon, false).await;
    open_question(&daemon, &agent).await;
    decide(&daemon, &agent, true).await;
    let source = claude_source(&daemon).await;
    drop_source(&daemon).await;
    let active = Some(AccountLifecycleStatus::AccountStatusActive);
    assert_eq!(claude_status(&daemon), active);
    answer(&daemon).await;
    assert!(is_parked(&daemon, &agent));
    turn_end_hook(&daemon, &agent).await;
    assert_eq!(send_outbox_count(&daemon, &agent).await, 0);

    let request = v1::AddAccountSourceRequest {
        meta: owner_meta(env_target(), 0),
        source: Some(source),
        ..Default::default()
    };
    let added = daemon.submit(&Actor::owner(), request).await.expect("add");
    assert_eq!(rejected_with(&added), None, "{added:?}");
    assert_ran_once(&daemon, &agent).await;
    close(daemon, &dir);
}

#[tokio::test]
async fn a_route_held_by_a_full_or_unhealthy_account_starts_once_when_it_recovers() {
    for full in [true, false] {
        let (daemon, dir) = seeded_daemon("held-capacity");
        let agent = parked(&daemon, false).await;
        open_question(&daemon, &agent).await;
        decide(&daemon, &agent, true).await;
        let edit_account = move |tx: &mut Tx, blocked: bool| {
            crate::storage::commit_check::expect_silent_change(tx);
            let id = ids::ACCOUNT_CLAUDE_MAX;
            let mut account = tx.get::<v1::Account>(id).cloned().expect("account");
            if full {
                account.slots_total = Some(4);
                account.slots_used = Some(if blocked { 4 } else { 3 });
            } else if blocked {
                account.health = Some(v1::AccountHealth::Unhealthy as i32);
            }
            tx.put(account);
            Ok(())
        };
        let host = daemon.host(move |tx| edit_account(tx, true)).await;
        host.expect("host").expect("block the account");
        answer(&daemon).await;
        assert!(is_parked(&daemon, &agent), "full={full}");
        assert_eq!(holds(&daemon, &agent).await.len(), 1);
        assert_eq!(send_outbox_count(&daemon, &agent).await, 0);

        let host = daemon.host(move |tx| edit_account(tx, false)).await;
        host.expect("host").expect("free the account");
        daemon
            .report_green(ids::ACCOUNT_CLAUDE_MAX)
            .await
            .expect("recovery");
        assert_ran_once(&daemon, &agent).await;
        close(daemon, &dir);
    }
}

#[tokio::test]
async fn an_internal_error_while_reconciling_aborts_the_whole_close() {
    for browser in [true, false] {
        let (daemon, dir) = seeded_daemon("held-internal");
        let agent = parked(&daemon, false).await;
        match browser {
            true => open_browser_card(&daemon, &agent).await,
            false => open_question(&daemon, &agent).await,
        }
        decide(&daemon, &agent, true).await;
        let broken = agent.clone();
        daemon
            .host(move |tx| {
                let meta = tx.internal().agents.get_mut(&broken).expect("meta");
                let pending = meta.pending_route.as_mut().expect("parked");
                pending.route_bytes = vec![0xff];
                Ok(())
            })
            .await
            .expect("host")
            .expect("corrupt the parked route");
        let failed = match browser {
            true => revoke(&daemon).await,
            false => answer_card(&daemon, ASK).await,
        };
        assert_eq!(rejected_with(&failed), Some(IssueCode::Unsupported));
        assert!(!card_closed(&daemon), "browser={browser}");
        assert!(is_parked(&daemon, &agent));
        assert!(holds(&daemon, &agent).await.is_empty());
        assert!(!queue(&daemon, &agent)[0].2);
        if browser {
            assert!(binding_live(&daemon).await, "nothing was committed");
        }
        close(daemon, &dir);
    }
}
