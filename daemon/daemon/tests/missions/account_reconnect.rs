// SPDX-License-Identifier: AGPL-3.0-only
//! Reconnect: `SetAccountStatus(ACTIVE)` on a disconnected account.

use akort_daemon_kernel::identity::Actor;
use akort_daemon_kernel::state::AccountMeta;
use akort_daemon_mission::scheduler;
use akort_daemon_routing::routing::accounts::get;
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids;
use akort_proto::v1;
use v1::AccountLifecycleStatus as Status;

use super::routing_recovery::spawn;
use crate::common::{
    TestDir, assert_accepted, assert_rejected, clock, count, end_turn, entity,
    install_probe_policy, local, meta, open_seeded, owner, phase, queue_send, rid, shutdown,
    staged_message,
};

const ACCOUNT: &str = ids::ACCOUNT_CLAUDE_MAX;

async fn set_status(
    daemon: &AkortDaemon,
    actor: &Actor,
    account_id: &str,
    status: Status,
) -> v1::Receipt {
    let request = v1::SetAccountStatusRequest {
        idempotency_key: rid(),
        harness_id: ids::HARNESS_CLAUDE.into(),
        account_id: account_id.into(),
        status: Some(status as i32),
        drain_policy: Some(v1::AccountDrainPolicy::AccountDrainKeepPins as i32),
    };
    daemon.submit(actor, request).await.expect("set status")
}

fn account(daemon: &AkortDaemon, id: &str) -> v1::Account {
    let stored = daemon.read(|state| state.get::<v1::Account>(id).cloned());
    stored.expect("account")
}

/// The account's outage start and retry hold.
fn holds(daemon: &AkortDaemon, id: &str) -> (Option<i64>, Option<i64>) {
    daemon.read(|state| {
        let meta = &state.internal.accounts[id];
        (meta.outage_since_ms, meta.retry_after_until_ms)
    })
}

fn reason(receipt: &v1::Receipt) -> &str {
    let provider = receipt.issue.as_ref().and_then(|i| i.provider.as_ref());
    &provider.expect("a refusal with a reason").reason_code
}

/// Disconnects the seeded account through the command and checks that it holds.
async fn disconnect(daemon: &AkortDaemon) {
    let receipt = set_status(daemon, &owner(), ACCOUNT, Status::AccountStatusDisconnected).await;
    assert_accepted(&receipt);
    assert_eq!(
        account(daemon, ACCOUNT).status,
        Some(Status::AccountStatusDisconnected as i32)
    );
}

/// Writes a login its provider accepts into the home of a seeded or added account.
pub(super) fn sign_in(daemon: &AkortDaemon, provider: &str, account_id: &str) {
    let (file, login) = match provider {
        "claude" => (
            ".credentials.json",
            format!(
                r#"{{"claudeAiOauth":{{"accessToken":"a-{account_id}","refreshToken":"r-{account_id}"}}}}"#
            ),
        ),
        "codex" => (
            "auth.json",
            format!(r#"{{"OPENAI_API_KEY":"sk-{account_id}"}}"#),
        ),
        other => panic!("no login known for {other}"),
    };
    let home = daemon.state_dir().join("accounts").join(provider);
    let file = home.join(account_id).join(file);
    std::fs::write(&file, login).expect("write the login");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let private = std::fs::Permissions::from_mode(0o600);
        std::fs::set_permissions(&file, private).expect("private login");
    }
}

/// Leaves the seeded account degraded, in an outage and in a retry hold far past the test clock.
async fn degrade(daemon: &AkortDaemon) {
    let degraded = daemon.host(|tx| {
        let now_ms = tx.now.timestamp_millis();
        let mut row = tx.get::<v1::Account>(ACCOUNT).cloned().expect("account");
        row.health = Some(v1::AccountHealth::Degraded as i32);
        tx.put(row);
        let meta = tx.internal().accounts.get_mut(ACCOUNT).expect("meta");
        meta.outage_since_ms = Some(now_ms - 1_000);
        meta.retry_after_until_ms = Some(now_ms + 3_600_000);
        Ok(())
    });
    degraded.await.expect("host").expect("degrade");
}

#[tokio::test]
async fn a_reconnect_clears_the_outage_the_retry_hold_and_the_health() {
    let dir = TestDir::new("reconnect-clears");
    let daemon = open_seeded(&dir, clock());
    sign_in(&daemon, "claude", ACCOUNT);
    degrade(&daemon).await;
    disconnect(&daemon).await;
    let before = account(&daemon, ACCOUNT);
    assert_eq!(before.health, Some(v1::AccountHealth::Degraded as i32));
    assert!(before.measured_at.is_some());
    assert!(matches!(holds(&daemon, ACCOUNT), (Some(_), Some(_))));

    let receipt = set_status(&daemon, &owner(), ACCOUNT, Status::AccountStatusActive).await;
    assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed, "{receipt:?}");
    let after = account(&daemon, ACCOUNT);
    assert_eq!(receipt.result, after.r#ref);
    let revision = |row: &v1::Account| row.r#ref.as_ref().expect("ref").revision;
    assert_eq!(revision(&after), revision(&before) + 1);
    assert_eq!(after.status, Some(Status::AccountStatusActive as i32));
    assert_eq!(after.pending_status, None);
    assert_eq!(after.health, Some(v1::AccountHealth::Unknown as i32));
    assert_eq!(after.measured_at, None);
    assert_eq!(holds(&daemon, ACCOUNT), (None, None));
    shutdown(daemon);
}

#[tokio::test]
async fn a_reconnect_of_a_turned_off_source_is_refused_and_changes_nothing() {
    let dir = TestDir::new("reconnect-disabled");
    let daemon = open_seeded(&dir, clock());
    degrade(&daemon).await;
    disconnect(&daemon).await;
    let turned_off = daemon.host(|tx| {
        tx.sql
            .execute(
                "UPDATE account_sources SET enabled = 0 WHERE account_id = ?1",
                [ACCOUNT],
            )
            .map_err(|_| akort_daemon_kernel::error::issue(v1::IssueCode::Unsupported))
    });
    assert_eq!(turned_off.await.expect("host").expect("turn off"), 1);
    let before = (account(&daemon, ACCOUNT), holds(&daemon, ACCOUNT));

    let refused = set_status(&daemon, &owner(), ACCOUNT, Status::AccountStatusActive).await;
    assert_rejected(&refused, v1::IssueCode::GateBlocked);
    assert_eq!(reason(&refused), "turn this account on first");
    assert_eq!((account(&daemon, ACCOUNT), holds(&daemon, ACCOUNT)), before);
    shutdown(daemon);
}

#[tokio::test]
async fn a_reconnect_without_a_login_is_refused_until_the_account_is_signed_in() {
    let dir = TestDir::new("reconnect-no-login");
    let daemon = open_seeded(&dir, clock());
    degrade(&daemon).await;
    disconnect(&daemon).await;
    let before = (account(&daemon, ACCOUNT), holds(&daemon, ACCOUNT));
    let refused = set_status(&daemon, &owner(), ACCOUNT, Status::AccountStatusActive).await;
    assert_rejected(&refused, v1::IssueCode::GateBlocked);
    assert_eq!(reason(&refused), "sign in to this account again");
    assert_eq!((account(&daemon, ACCOUNT), holds(&daemon, ACCOUNT)), before);

    sign_in(&daemon, "claude", ACCOUNT);
    let receipt = set_status(&daemon, &owner(), ACCOUNT, Status::AccountStatusActive).await;
    assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed, "{receipt:?}");
    shutdown(daemon);
}

#[tokio::test]
async fn draining_a_disconnected_account_stays_blocked() {
    let dir = TestDir::new("reconnect-draining");
    let daemon = open_seeded(&dir, clock());
    disconnect(&daemon).await;
    let before = account(&daemon, ACCOUNT);
    let refused = set_status(&daemon, &owner(), ACCOUNT, Status::AccountStatusDraining).await;
    assert_rejected(&refused, v1::IssueCode::GateBlocked);
    assert_eq!(account(&daemon, ACCOUNT), before);
    shutdown(daemon);
}

#[tokio::test]
async fn an_account_in_a_second_pool_of_its_harness_reconnects_there() {
    const SECOND: &str = "claude-second";
    let dir = TestDir::new("reconnect-second-pool");
    let daemon = open_seeded(&dir, clock());
    sign_in(&daemon, "claude", ACCOUNT);
    let moved = daemon.host(|tx| {
        tx.put(v1::Pool {
            r#ref: Some(tx.make_ref("pools", SECOND, 1)),
            pool_key: SECOND.into(),
            harness_key: ids::HARNESS_CLAUDE.into(),
            label: "Second".into(),
            account_count: 1,
        });
        let meta = tx.internal().accounts.get_mut(ACCOUNT).expect("meta");
        meta.pool_key = SECOND.into();
        Ok(())
    });
    moved.await.expect("host").expect("second pool");
    let now_ms = daemon.now().timestamp_millis();
    let ranked = || {
        daemon.read(|state| scheduler::ranked_accounts(state, &Default::default(), SECOND, now_ms))
    };
    disconnect(&daemon).await;
    assert!(ranked().is_empty());

    let receipt = set_status(&daemon, &owner(), ACCOUNT, Status::AccountStatusActive).await;
    assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed, "{receipt:?}");
    assert_eq!(ranked(), [ACCOUNT]);
    shutdown(daemon);
}

#[tokio::test]
async fn a_paired_device_may_reconnect_an_account() {
    let dir = TestDir::new("reconnect-device");
    let daemon = open_seeded(&dir, clock());
    sign_in(&daemon, "claude", ACCOUNT);
    disconnect(&daemon).await;
    let phone = Actor::device("principal-owner", ids::DEVICE_PHONE);
    let receipt = set_status(&daemon, &phone, ACCOUNT, Status::AccountStatusActive).await;
    assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed, "{receipt:?}");
    assert_eq!(
        account(&daemon, ACCOUNT).status,
        Some(Status::AccountStatusActive as i32)
    );
    shutdown(daemon);
}

#[tokio::test]
async fn an_account_without_a_source_row_is_not_found() {
    const LOST: &str = "claude-without-source";
    let dir = TestDir::new("reconnect-no-source");
    let daemon = open_seeded(&dir, clock());
    let seeded = daemon.host(|tx| {
        tx.put(v1::Account {
            r#ref: Some(tx.make_ref("accounts", LOST, 1)),
            harness_key: ids::HARNESS_CLAUDE.into(),
            label: LOST.into(),
            status: Some(Status::AccountStatusDisconnected as i32),
            health: Some(v1::AccountHealth::Healthy as i32),
            ..Default::default()
        });
        let meta = AccountMeta {
            pool_key: ids::POOL_CLAUDE.into(),
            ..Default::default()
        };
        tx.internal().accounts.insert(LOST.into(), meta);
        Ok(())
    });
    seeded.await.expect("host").expect("account");
    let has_source = || daemon.query_ledger(|sql| Ok(get(sql, LOST).expect("read").is_some()));
    assert!(!has_source().await.expect("source"));
    let before = account(&daemon, LOST);

    let refused = set_status(&daemon, &owner(), LOST, Status::AccountStatusActive).await;
    assert_rejected(&refused, v1::IssueCode::NotFound);
    assert_eq!(account(&daemon, LOST), before);
    assert!(
        !has_source().await.expect("source"),
        "a refused reconnect must not invent a source row"
    );
    shutdown(daemon);
}

/// An agent on Claude whose first turn has ended, so any admitted switch may land.
async fn settled_claude_agent(daemon: &AkortDaemon) -> String {
    install_probe_policy(daemon).await;
    let agent = spawn(daemon, ids::ROLE_PROBE, None).await;
    end_turn(daemon, &agent).await.expect("settle first turn");
    agent
}

fn pin(daemon: &AkortDaemon, agent: &str) -> Option<v1::Pin> {
    daemon.read(|state| state.get::<v1::Pin>(agent).cloned())
}

/// Asks for GPT-5 on the Codex team account by name.
async fn choose_codex_team(daemon: &AkortDaemon, agent: &str) -> v1::Receipt {
    let request = v1::SetAgentRouteRequest {
        meta: meta(entity(agent), 0),
        agent_id: agent.into(),
        target_route: Some(v1::RouteTarget {
            environment_id: ids::ENV_LOCAL.into(),
            harness_key: ids::HARNESS_CODEX.into(),
            model_key: ids::MODEL_GPT5.into(),
            pool_key: ids::POOL_CODEX_ATLAS.into(),
            effort_key: None,
            execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
        }),
        context_policy: Some(v1::ContextPolicy::Compact as i32),
        apply_timing: Some(v1::RouteApplyTiming::NextTurn as i32),
        expected_generation: pin(daemon, agent).expect("pin").generation,
        target_account_key: Some(ids::ACCOUNT_CODEX_TEAM.into()),
    };
    daemon.submit(&owner(), request).await.expect("set route")
}

#[tokio::test]
async fn choosing_an_account_that_is_off_says_what_to_do_once_it_is_back() {
    let dir = TestDir::new("named-account-off");
    let daemon = open_seeded(&dir, clock());
    let agent = settled_claude_agent(&daemon).await;
    let before = pin(&daemon, &agent);
    let label = account(&daemon, ids::ACCOUNT_CODEX_TEAM).label;
    let model = ids::MODEL_GPT5;
    for status in [
        Status::AccountStatusDisabled,
        Status::AccountStatusDisconnected,
    ] {
        let off = daemon.host(move |tx| {
            let stored = tx.get::<v1::Account>(ids::ACCOUNT_CODEX_TEAM).cloned();
            let mut row = stored.expect("account");
            row.status = Some(status as i32);
            tx.put(row);
            Ok(())
        });
        off.await.expect("host").expect("turn off");
        let refused = choose_codex_team(&daemon, &agent).await;
        assert_rejected(&refused, v1::IssueCode::GateBlocked);
        assert_eq!(
            reason(&refused),
            format!(
                "account {label} is disabled, busy or rate limited. When it is available again, choose {model} on {label} for this agent to start it."
            ),
            "{status:?}"
        );
        assert_eq!(pin(&daemon, &agent), before, "{status:?}");
    }
    shutdown(daemon);
}

#[tokio::test]
async fn choosing_a_healthy_account_whose_complete_list_lacks_the_model_says_so() {
    let dir = TestDir::new("named-account-model");
    let daemon = open_seeded(&dir, clock());
    let agent = settled_claude_agent(&daemon).await;
    let before = pin(&daemon, &agent);
    let label = account(&daemon, ids::ACCOUNT_CODEX_TEAM).label;
    let list_other_model = async |partial: bool| {
        let listed = daemon.host(move |tx| {
            let accounts = &mut tx.internal().accounts;
            let meta = accounts.get_mut(ids::ACCOUNT_CODEX_TEAM).expect("meta");
            let served = meta.served_models.insert(Default::default());
            served.endpoint = meta.endpoint.clone();
            served.models = [("gpt-other".to_owned(), "Other".to_owned())].into();
            served.partial = partial;
            Ok(())
        });
        listed.await.expect("host").expect("list models");
    };

    list_other_model(false).await;
    let refused = choose_codex_team(&daemon, &agent).await;
    assert_rejected(&refused, v1::IssueCode::GateBlocked);
    assert_eq!(
        reason(&refused),
        format!(
            "account {label} does not offer {}. Choose another model or account for this agent.",
            ids::MODEL_GPT5
        )
    );
    assert_eq!(pin(&daemon, &agent), before);

    // A list that was cut short proves nothing, so the same request lands.
    list_other_model(true).await;
    let landed = choose_codex_team(&daemon, &agent).await;
    assert_eq!(phase(&landed), v1::ReceiptPhase::Completed, "{landed:?}");
    let now = pin(&daemon, &agent).expect("pin");
    assert_eq!(now.account_key, ids::ACCOUNT_CODEX_TEAM);
    shutdown(daemon);
}

/// Leaves [`ACCOUNT`] as the only account that is not off, on the only connected harness.
async fn leave_one_account(daemon: &AkortDaemon) {
    let left = daemon.host(|tx| {
        let others: Vec<v1::Account> = tx
            .rows::<v1::Account>()
            .iter()
            .filter(|(key, _)| key.as_str() != ACCOUNT)
            .map(|(_, row)| row.clone())
            .collect();
        for mut other in others {
            other.status = Some(Status::AccountStatusDisabled as i32);
            tx.put(other);
        }
        let harnesses: Vec<_> = tx.rows::<v1::Harness>().values().cloned().collect();
        for mut harness in harnesses {
            harness.connection = Some(match harness.harness_key == ids::HARNESS_CLAUDE {
                true => v1::HarnessConnection::Connected as i32,
                false => v1::HarnessConnection::Available as i32,
            });
            tx.put(harness);
        }
        Ok(())
    });
    left.await.expect("host").expect("one account");
}

/// A new thread's root agent and the target that addresses it.
async fn new_thread(daemon: &AkortDaemon) -> (String, v1::Target) {
    let project = v1::Target {
        project_id: Some(ids::PROJECT_ATLAS.into()),
        ..local()
    };
    let request = v1::CreateMissionRequest {
        meta: meta(project, 0),
        title: Some("Waits for an account".into()),
        runtime_mode: Some(v1::RuntimeMode::ApprovalRequired as i32),
        interaction_mode: Some(v1::InteractionMode::Default as i32),
        worktree_policy: Some(v1::WorktreePolicy::SharedCheckout as i32),
        ..Default::default()
    };
    let created = daemon.submit(&owner(), request).await.expect("create");
    assert_accepted(&created);
    let mission = created.result.expect("mission").id;
    daemon.read(|state| {
        let row = state.get::<v1::Mission>(&mission).expect("mission");
        let agent = row.root_id.clone();
        let root = state.get::<v1::Agent>(&agent).expect("agent");
        let target = v1::Target {
            mission_id: Some(mission.clone()),
            thread_id: Some(root.thread_id.clone()),
            entity_id: Some(agent.clone()),
            ..local()
        };
        (agent, target)
    })
}

#[tokio::test]
async fn an_agent_waiting_for_a_disconnected_account_goes_on_once_after_the_reconnect() {
    let dir = TestDir::new("reconnect-waiting");
    let daemon = open_seeded(&dir, clock());
    sign_in(&daemon, "claude", ACCOUNT);
    leave_one_account(&daemon).await;
    disconnect(&daemon).await;
    let (agent, target) = new_thread(&daemon).await;
    let message = staged_message(&daemon, &owner(), target.clone(), "wait for it").await;
    let queued = daemon.submit(&owner(), queue_send(target, message)).await;
    let queued = queued.expect("queue");
    assert_accepted(&queued);
    let item = queued.result.expect("queue item").id;
    let sends = format!(
        "SELECT COUNT(*) FROM outbox WHERE kind = 'send_agent' AND target_kind = 'agents' AND target_id = '{agent}'"
    );
    let is_claimed = || {
        let row = daemon.read(|state| state.get::<v1::QueueItem>(&item).cloned());
        row.expect("queue item").claim_id.is_some()
    };
    assert_eq!(pin(&daemon, &agent), None);
    assert!(!is_claimed());
    assert_eq!(count(&daemon, &sends), 0);

    let receipt = set_status(&daemon, &owner(), ACCOUNT, Status::AccountStatusActive).await;
    assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed, "{receipt:?}");
    let pinned = pin(&daemon, &agent).expect("the reconnect routes the waiting agent");
    assert_eq!(pinned.account_key, ACCOUNT);
    assert!(is_claimed());
    assert_eq!(count(&daemon, &sends), 1);

    // The next event of the same account starts nothing beside it.
    daemon.report_green(ACCOUNT).await.expect("green");
    assert_eq!(pin(&daemon, &agent), Some(pinned));
    assert_eq!(count(&daemon, &sends), 1);
    shutdown(daemon);
}
