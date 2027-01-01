//! T41, T50, F22, F23: what waits behind a Stop, and what a resume brings back.

use akort_daemon_mission::mission::set_agent_state;

use super::after_claim::{Provider, promoted};
use super::held_route::queue_message;
use super::queue_effects::send_mode;
use super::queued_work::{claim, owner_meta, queue};
use super::second_blocker::close;
use super::start_gate::{
    Reason, agent_target_of, begin, end, host, pin_account, started, turn_boundary,
};
use super::*;
use crate::daemon::Actor;
use crate::state::{AgentHold, HoldReason};

/// T41.
#[tokio::test]
async fn a_resume_runs_untouched_messages_and_leaves_the_uncertain_one_held() {
    let (daemon, dir) = seeded_daemon("stop-uncertain");
    let (agent, _) = promoted(&daemon).await;
    let uncertain = queue(&daemon, &agent)[0].0.id.clone();
    claim(&daemon, &agent).await;
    queue_message(&daemon, &agent).await;
    queue_message(&daemon, &agent).await;
    let held = |daemon: &AkortDaemon| -> Vec<String> {
        let items = queue(daemon, &agent).into_iter();
        let held = items.filter(|(_, held, _)| *held);
        held.map(|(item, _, _)| item.id).collect()
    };

    begin(&daemon, &agent, Reason::Stopped).await;
    assert_eq!(held(&daemon), std::slice::from_ref(&uncertain));
    assert_eq!(started(&daemon, &agent), 0);
    end(&daemon, &agent, Reason::Stopped).await;
    let provider = Provider::default();
    for run in 1..=2 {
        assert_eq!(provider.drain(&daemon).await.len(), 1, "message {run}");
        turn_boundary(&daemon, &agent).await.expect("turn ends");
    }
    assert!(provider.drain(&daemon).await.is_empty());
    assert_eq!(held(&daemon), [uncertain], "only a person releases it");
    close(daemon, &dir);
}

async fn set_health(daemon: &AkortDaemon, health: v1::AccountHealth) {
    host(daemon, move |tx| {
        let accounts: Vec<v1::Account> = tx.rows::<v1::Account>().values().cloned().collect();
        for mut account in accounts {
            account.health = Some(health as i32);
            tx.put(account);
        }
        Ok(())
    })
    .await;
}

/// A child spawned while no account could take it.
async fn waiter(daemon: &AkortDaemon, task: Option<&str>) -> String {
    put_implementer_primary(daemon, ids::MODEL_CLAUDE_OPUS).await;
    set_health(daemon, v1::AccountHealth::Unhealthy).await;
    let agent = spawn_implementer(daemon, task).await;
    assert_eq!(state(daemon, &agent), Some(AgentState::Queued));
    assert!(waits_for_route(daemon, &agent));
    agent
}

fn state(daemon: &AkortDaemon, agent: &str) -> Option<AgentState> {
    daemon.read(|s| s.get::<v1::Agent>(agent).and_then(agent_state))
}

fn waits_for_route(daemon: &AkortDaemon, agent: &str) -> bool {
    daemon.read(|s| s.internal.agents[agent].spawn_route.is_some())
}

fn pinned(daemon: &AkortDaemon, agent: &str) -> bool {
    daemon.read(|s| s.get::<v1::Pin>(agent).is_some())
}

async fn accounts_recover(daemon: &AkortDaemon) {
    for account in [ids::ACCOUNT_CLAUDE_TEAM, ids::ACCOUNT_CLAUDE_MAX] {
        daemon.report_green(account).await.expect("recovery");
    }
}

/// T50, the stop and resume part.
#[tokio::test]
async fn a_stopped_waiter_keeps_its_spawns_decision_until_it_is_resumed() {
    for task in [Some("build it"), None] {
        for paused in [false, true] {
            let what = format!("task {task:?}, paused {paused}");
            let (daemon, dir) = seeded_daemon("stopped-waiter");
            let agent = waiter(&daemon, task).await;
            let fence = match paused {
                true => Reason::Paused,
                false => Reason::Stopped,
            };
            begin(&daemon, &agent, fence).await;
            let look = |daemon: &AkortDaemon| {
                daemon.read(|s| {
                    let meta = &s.internal.agents[&agent];
                    (
                        s.get::<v1::Agent>(&agent).and_then(agent_state),
                        meta.spawn_route.clone(),
                        meta.terminal_seq,
                    )
                })
            };
            let before = look(&daemon);
            assert!(before.1.is_some(), "{what}");
            accounts_recover(&daemon).await;
            assert_eq!(look(&daemon), before, "{what}: behind a fence");
            assert!(!pinned(&daemon, &agent), "{what}");

            end(&daemon, &agent, fence).await;
            assert!(!waits_for_route(&daemon, &agent), "{what}");
            let model = daemon.read(|s| {
                let pin = s.get::<v1::Pin>(&agent).expect("pin");
                pin.route.as_ref().expect("route").model_key.clone()
            });
            assert_eq!(
                model,
                ids::MODEL_CLAUDE_OPUS,
                "{what}: the spawn's own route"
            );
            let expected = match task {
                Some(_) => (AgentState::Running, 1),
                None => (AgentState::Waiting, 0),
            };
            let sends = send_outbox_count(&daemon, &agent).await;
            let now = (state(&daemon, &agent).expect("state"), sends);
            assert_eq!(now, expected, "{what}");
            close(daemon, &dir);
        }
    }
}

#[tokio::test]
async fn a_resumed_waiter_queues_again_while_no_account_is_free() {
    let (daemon, dir) = seeded_daemon("resumed-waiter");
    let agent = waiter(&daemon, Some("build it")).await;
    begin(&daemon, &agent, Reason::Stopped).await;
    let sent = send_mode(&daemon, &agent, Some(v1::SendDeliveryMode::Queue)).await;
    assert_eq!(rejected_with(&sent), None, "{sent:?}");
    assert_eq!(state(&daemon, &agent), Some(AgentState::Stopped));
    end(&daemon, &agent, Reason::Stopped).await;
    assert_eq!(state(&daemon, &agent), Some(AgentState::Queued));
    assert!(waits_for_route(&daemon, &agent) && !pinned(&daemon, &agent));
    assert_eq!(
        send_outbox_count(&daemon, &agent).await,
        0,
        "no Send without a pin"
    );
    accounts_recover(&daemon).await;
    assert_eq!(state(&daemon, &agent), Some(AgentState::Running));
    let items = queue(&daemon, &agent);
    let claimed: Vec<bool> = items.iter().map(|(_, _, claimed)| *claimed).collect();
    assert_eq!(claimed, [true, false], "the task first, then the message");
    close(daemon, &dir);
}

async fn resume(daemon: &AkortDaemon, agent: &str) -> v1::Receipt {
    let request = v1::ResumeAgentRequest {
        meta: owner_meta(agent_target_of(agent), 0),
        ..Default::default()
    };
    let resumed = daemon.submit(&Actor::owner(), request).await;
    resumed.expect("resume")
}

async fn hold_for_login(daemon: &AkortDaemon, agent: &str, account: String) {
    let id = agent.to_owned();
    host(daemon, move |tx| {
        let meta = tx.internal().agents.get_mut(&id).expect("meta");
        meta.hold = Some(AgentHold {
            reason: HoldReason::Credential { account },
            since_ms: 0,
        });
        Ok(())
    })
    .await;
}

/// F22: a stopped agent that starts at once, and a live one that leaves its credential hold.
#[tokio::test]
async fn a_resume_answers_with_the_agent_as_it_left_it() {
    for held in [false, true] {
        let (daemon, dir) = seeded_daemon("resume-revision");
        put_implementer_primary(&daemon, ids::MODEL_CLAUDE_OPUS).await;
        let agent = spawn_implementer(&daemon, None).await;
        if held {
            let account = pin_account(&daemon, &agent);
            hold_for_login(&daemon, &agent, account).await;
            let id = agent.clone();
            host(&daemon, move |tx| {
                set_agent_state(tx, &id, AgentState::NeedsYou).map(drop)
            })
            .await;
        } else {
            begin(&daemon, &agent, Reason::Stopped).await;
            queue_message(&daemon, &agent).await;
        }
        let receipt = resume(&daemon, &agent).await;
        assert_eq!(rejected_with(&receipt), None, "held {held}: {receipt:?}");
        let now = daemon.read(|s| s.get::<v1::Agent>(&agent).expect("agent").r#ref.clone());
        assert_eq!(receipt.result, now, "held {held}");
        assert_eq!(receipt.revision, now.expect("ref").revision, "held {held}");
        close(daemon, &dir);
    }
}

type Row = (String, String, Option<Vec<u8>>);

async fn outbox(daemon: &AkortDaemon) -> Vec<Row> {
    let rows = daemon.query_ledger(|conn| {
        let sql = "SELECT intent_key, state, payload FROM outbox ORDER BY intent_key";
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        rows.collect::<Result<_, _>>().map_err(Into::into)
    });
    rows.await.expect("outbox")
}

/// F23, through the real writer: the refusal comes after the resume has already written.
#[tokio::test]
async fn a_refused_resume_of_a_stopped_agent_leaves_nothing_behind() {
    let (daemon, dir) = seeded_daemon("resume-refused");
    put_implementer_primary(&daemon, ids::MODEL_CLAUDE_OPUS).await;
    let agent = spawn_implementer(&daemon, None).await;
    let account = pin_account(&daemon, &agent);
    begin(&daemon, &agent, Reason::Stopped).await;
    queue_message(&daemon, &agent).await;
    hold_for_login(&daemon, &agent, account.clone()).await;
    set_health(&daemon, v1::AccountHealth::Unhealthy).await;
    host(&daemon, move |tx| {
        let mut row = tx.get::<v1::Account>(&account).cloned().expect("account");
        row.sign_in_required = Some("Sign in again.".into());
        tx.put(row);
        Ok(())
    })
    .await;
    let look = || {
        daemon.read(|s| {
            (
                s.get::<v1::Agent>(&agent).cloned(),
                s.get::<v1::Pin>(&agent).cloned(),
                s.internal.agents[&agent].clone(),
                s.get::<v1::Mission>(ids::MISSION_LIVE).cloned(),
            )
        })
    };
    let before = (look(), queue(&daemon, &agent), outbox(&daemon).await);
    let refused = resume(&daemon, &agent).await;
    assert_eq!(rejected_with(&refused), Some(IssueCode::GateBlocked));
    let after = (look(), queue(&daemon, &agent), outbox(&daemon).await);
    assert_eq!(after, before);
    assert!(after.0.2.explicit_stop);
    assert_eq!(after.0.1, None, "no pin");
    close(daemon, &dir);
}
