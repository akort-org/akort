//! What may start, and on which route, while an agent is held for a rejected login.

use std::sync::Arc;

use akort_daemon_kernel::clock::SystemClock;
use akort_daemon_kernel::staging::{digest, stage_batch};
use akort_daemon_kernel::storage::{OpenOptions, Store};
use akort_daemon_kernel::test_support::TempDir;

use super::*;
use crate::capacity::DEFAULT_ACCOUNT_CAPACITY;
use crate::harness::session_store::DispatchBlock;
use crate::ledger::revision;
use crate::mission::completion::Cause;
use crate::mission::{IntentClaim, blockers, claim_intent, delivery, waves};
use crate::state::AccountMeta;
use crate::storage::Decision;

const HEALTHY: &str = "acct-2";

fn route() -> v1::RouteTarget {
    v1::RouteTarget {
        harness_key: "codex".into(),
        model_key: "gpt".into(),
        pool_key: "pool".into(),
        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
        ..Default::default()
    }
}

/// A healthy account an ordinary re-pin would pick, and the last route of the agent it would restore.
fn free_account(tx: &mut Tx) {
    tx.put(v1::Account {
        r#ref: Some(tx.make_ref("accounts", HEALTHY, 1)),
        harness_key: "codex".into(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
        health: Some(v1::AccountHealth::Healthy as i32),
        ..Default::default()
    });
    let meta = AccountMeta {
        pool_key: "pool".into(),
        aimd_window: DEFAULT_ACCOUNT_CAPACITY,
        aimd_capacity: DEFAULT_ACCOUNT_CAPACITY,
        ..Default::default()
    };
    tx.internal().accounts.insert(HEALTHY.into(), meta);
    tx.sql
        .execute(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind, priority, enabled,
               refresh_owner, home_path, generation, created_at_ms, updated_at_ms)
             VALUES (?1, 'codex', ?1, 'local', 1, 1, 'local_harness', '/home/x', 1, 0, 0)",
            params![HEALTHY],
        )
        .expect("source");
    tx.put(v1::RouteEvent {
        r#ref: Some(tx.make_ref("route_events", "e1", 1)),
        agent_id: AGENT.into(),
        to_route: Some(route()),
        pin_generation: 1,
        ..Default::default()
    });
}

fn pin(tx: &mut Tx, account: &str) {
    tx.put(v1::Pin {
        r#ref: Some(tx.make_ref("pins", AGENT, 1)),
        agent_id: AGENT.into(),
        route: Some(route()),
        account_key: account.into(),
        generation: 1,
        ..Default::default()
    });
}

fn stopped(tx: &mut Tx, hold: Option<HoldReason>) {
    seed(tx, AgentState::Stopped, hold);
    tx.internal()
        .agents
        .get_mut(AGENT)
        .expect("meta")
        .explicit_stop = true;
}

fn send(tx: &mut Tx, mode: Option<v1::SendDeliveryMode>) -> Decision {
    let body = b"go".to_vec();
    let target = v1::Target {
        environment_id: "env".into(),
        mission_id: Some("m1".into()),
        thread_id: Some("thread-1".into()),
        entity_id: Some(AGENT.into()),
        ..Default::default()
    };
    let meta = Some(v1::CommandMeta {
        target: Some(target),
        ..Default::default()
    });
    let staged = stage_batch(
        tx,
        &v1::StageBatchRequest {
            meta: meta.clone(),
            batch_id: "b1".into(),
            purpose: Some(v1::StagePurpose::MessageBody as i32),
            ordinal: 0,
            digest: digest(&body),
            chunk: body,
            final_chunk: true,
        },
    )?;
    let request = v1::SendRequest {
        meta,
        message_ref: staged.result,
        delivery_mode: mode.map(|mode| mode as i32),
        ..Default::default()
    };
    delivery::send(tx, &request)
}

fn send_staged(tx: &Tx) -> bool {
    tx.has_staged_outbox_for(("agents", AGENT), &[OUTBOX_KIND_SEND])
}

/// The item's body cannot be read, so an entry that reaches the queue leaves its mark: the item is held.
#[test]
fn a_queue_item_is_left_alone_on_every_way_to_it() {
    type Entry = fn(&mut Tx);
    let entries: [(&str, Entry); 4] = [
        ("wake", |tx| waves::wake_if_idle(tx, AGENT).expect("wake")),
        ("route", |tx| {
            waves::continue_on_route(tx, AGENT).expect("route")
        }),
        ("account", |tx| blockers::account_freed(tx, HEALTHY, None)),
        ("queue edit", |tx| {
            delivery::start_queued_work(tx, AGENT)
                .map(drop)
                .expect("queue")
        }),
    ];
    for (name, entry) in entries {
        for reason in [Some(credential()), None] {
            held(AgentState::Queued, reason.clone(), |tx| {
                match reason {
                    // Another account that is free would take the agent and end the hold.
                    Some(_) => pin(tx, ACCOUNT),
                    None => {
                        free_account(tx);
                        pin(tx, HEALTHY);
                    }
                }
                let item = v1::QueueItem {
                    r#ref: Some(tx.make_ref("queue", "q1", 1)),
                    thread_id: "thread-1".into(),
                    ..Default::default()
                };
                tx.internal()
                    .queued_send_meta
                    .insert("q1".into(), Default::default());
                tx.put(item.clone());
                entry(tx);
                let after = tx.get::<v1::QueueItem>("q1").expect("item");
                assert_eq!(*after == item, reason.is_some(), "{name} {reason:?}");
                assert!(!send_staged(tx));
            });
        }
    }
}

#[test]
fn an_inbox_alone_starts_no_send() {
    for state in [
        AgentState::NeedsYou,
        AgentState::Waiting,
        AgentState::Running,
    ] {
        for reason in [Some(credential()), None] {
            held(state, reason.clone(), |tx| {
                pin(tx, HEALTHY);
                waves::enqueue_system_wake(tx, AGENT, "k", "news".into(), None).expect("wake");
                assert!(waves::inbox_holds(tx, AGENT, "k"));
                assert_eq!(send_staged(tx), reason.is_none(), "{state:?} {reason:?}");
                let retry = tx.internal_ref().agents[AGENT].wake_retry_at_ms;
                assert_eq!(retry.is_none(), reason.is_some(), "{state:?} {reason:?}");
            });
        }
    }
}

/// An unrelated answer can leave a held agent Running, where a plain message would start at once.
#[test]
fn a_direct_message_is_refused_or_queued() {
    held(AgentState::Running, Some(credential()), |tx| {
        pin(tx, HEALTHY);
        names_the_account(send(tx, None).err());
        assert!(!send_staged(tx));
    });
    held(AgentState::Running, Some(credential()), |tx| {
        send(tx, Some(v1::SendDeliveryMode::Auto)).expect("queued");
        let mut items = tx.rows::<v1::QueueItem>().values();
        assert_eq!(items.next().expect("item").claim_id, None);
        assert!(!send_staged(tx));
        assert_eq!(tx.get::<v1::Pin>(AGENT), None, "the hold decides the route");
    });
    held(AgentState::Running, None, |tx| {
        pin(tx, HEALTHY);
        send(tx, None).expect("sent");
        assert!(send_staged(tx));
    });
}

#[test]
fn a_delegated_parent_cannot_resume_past_the_hold() {
    held(AgentState::Stopped, Some(credential()), |tx| {
        stopped(tx, Some(credential()));
        tx.put(v1::Agent {
            r#ref: Some(tx.make_ref("agents", "parent", 1)),
            ..Default::default()
        });
        tx.actor = "parent";
        names_the_account(resume(tx).err());
        assert_eq!(hold(tx), Some(credential()));
        assert_eq!(tx.get::<v1::Pin>(AGENT), None);
    });
}

fn restart(tx: &mut Tx) -> Decision {
    let request = v1::RestartAgentRequest {
        meta: command(),
        context_policy: Some(v1::ContextPolicy::Keep as i32),
    };
    crate::mission::restart_agent(tx, &request)
}

/// The restart a route change stages, which no command guards.
fn staged_restart(tx: &mut Tx) -> Decision {
    let keep = v1::ContextPolicy::Keep;
    crate::mission::restart_seeded_in_tx(tx, AGENT.into(), keep, None, None, None, Cause::System)
}

/// An open restart would make the handoff gate refuse the account that could take the agent over.
#[test]
fn a_restart_command_is_refused_while_the_agent_is_held() {
    for on_rejected_account in [false, true] {
        for before in [AgentState::Stopped, AgentState::NeedsYou] {
            for run in [restart, staged_restart] {
                held(before, Some(credential()), |tx| {
                    free_account(tx);
                    if on_rejected_account {
                        pin(tx, ACCOUNT);
                    }
                    names_the_account(run(tx).err());
                    assert!(!crate::handoff::restart_open(tx, AGENT).expect("outbox"));
                    assert_eq!(hold(tx), Some(credential()));
                    assert_eq!(state(tx), Some(before));
                    assert_eq!(tx.get::<v1::Pin>(AGENT).is_some(), on_rejected_account);
                });
            }
        }
    }
}

/// A route change pins another account first and then stages its restart: that restart must be free to run.
#[test]
fn a_restart_on_another_account_ends_the_hold() {
    for run in [restart, staged_restart] {
        held(AgentState::NeedsYou, Some(credential()), |tx| {
            free_account(tx);
            pin(tx, HEALTHY);
            let accepted = run(tx).expect("restarted");
            assert!(crate::handoff::restart_open(tx, AGENT).expect("outbox"));
            assert_eq!(hold(tx), None);
            assert_eq!(state(tx), Some(AgentState::Running));
            let agent = tx.get::<v1::Agent>(AGENT).expect("agent");
            assert_eq!(accepted.revision, revision(&agent.r#ref));
        });
    }
}

#[test]
fn a_refused_resume_of_a_stopped_agent_changes_nothing() {
    let now = Utc.timestamp_opt(0, 0).unwrap();
    let mut state = DaemonState::default();
    run_detached(&mut state, "env", now, |tx| {
        stopped(tx, Some(credential()));
        Ok(())
    })
    .expect("ledger")
    .expect("seed");
    let before = state.clone();
    let refused = run_detached(&mut state, "env", now, |tx| {
        let refused = resume(tx);
        assert_eq!(
            tx.get::<v1::Pin>(AGENT),
            None,
            "no pin even before the rollback"
        );
        refused.map(drop)
    });
    names_the_account(refused.expect("ledger").err());
    assert_eq!(state.internal, before.internal);
    assert!(state.internal.agents[AGENT].explicit_stop);
    let agent = |state: &DaemonState| state.get::<v1::Agent>(AGENT).cloned().expect("agent");
    assert_eq!(agent(&state), agent(&before));
    assert_eq!(agent_state(&agent(&state)), Some(AgentState::Stopped));
    assert_eq!(state.get::<v1::Pin>(AGENT), None);
    let mission = |state: &DaemonState| state.get::<v1::Mission>("m1").cloned();
    assert_eq!(mission(&state), mission(&before));

    held(AgentState::Stopped, None, |tx| {
        stopped(tx, None);
        free_account(tx);
        resume(tx).expect("resumed");
        let pin = tx.get::<v1::Pin>(AGENT).expect("the ordinary re-pin");
        assert_eq!(pin.account_key, HEALTHY);
    });
}

#[tokio::test]
async fn a_restart_message_to_a_stopped_agent_waits_behind_the_hold() {
    let dir = TempDir::new("credential-restart-send");
    let options = OpenOptions {
        state_dir: &dir.0,
        environment_id: Some("env"),
        clock: Arc::new(SystemClock),
        outbox_notify: Default::default(),
        mesh: Default::default(),
    };
    let store = Store::open(options, |_| Ok(())).expect("open store");
    store
        .run(|writer| {
            writer.internal(|tx| {
                stopped(tx, Some(credential()));
                send(tx, Some(v1::SendDeliveryMode::Restart))?;
                assert!(send_staged(tx));
                Ok(())
            })
        })
        .await
        .expect("run")
        .expect("storage")
        .expect("accepted");
    store
        .run(|writer| {
            writer.internal(|tx| {
                let row = |tx: &Tx| -> (String, String) {
                    let sql = "SELECT intent_key, state FROM outbox WHERE kind = 'send_agent'";
                    let read = |row: &rusqlite::Row<'_>| Ok((row.get(0)?, row.get(1)?));
                    tx.sql.query_row(sql, [], read).expect("one Send")
                };
                let (key, _) = row(tx);
                waves::wake_if_idle(tx, AGENT)?;
                let claim = claim_intent(tx, &key, true)?;
                assert!(matches!(
                    claim,
                    IntentClaim::Blocked(DispatchBlock::RecoveryHold)
                ));
                assert_eq!(row(tx), (key, "pending".to_owned()));
                assert_eq!(hold(tx), Some(credential()));
                assert_eq!(tx.get::<v1::Pin>(AGENT), None);
                Ok(())
            })
        })
        .await
        .expect("run")
        .expect("storage")
        .expect("claim");
}
