//! What asks for a failed worktree again, and what a settled turn wakes.

use std::sync::Arc;
use std::time::Duration;

use akort_daemon_kernel::clock::SystemClock;
use akort_daemon_kernel::staging::{digest, stage_batch};
use akort_daemon_kernel::storage::{OpenOptions, Store};
use akort_daemon_kernel::test_support::TempDir;

use super::*;
use crate::mission::completion::{on_attempt_settled, reopen};
use crate::mission::interrupted_turn::tests::{CHILD, LEAD, TURN, in_ledger, put_family};
use crate::mission::{send, steer, waves};
use crate::state::{MissionMeta, TurnEnd};
use crate::storage::Accepted;
use tokio::sync::Notify;

fn failed() -> AgentCheckout {
    worktree(CheckoutState::Failed, Path::new("/nowhere"))
}

fn assert_retried(tx: &Tx, owner: &str, case: &str) {
    let expected = AgentCheckout {
        state: CheckoutState::Provisioning,
        generation: 5,
        error: None,
        ..failed()
    };
    assert_eq!(stored(tx, owner), expected, "{case}");
}

fn set_state(tx: &mut Tx, agent_id: &str, state: v1::AgentState) {
    let mut agent = tx.get::<v1::Agent>(agent_id).cloned().expect("agent");
    agent.state = Some(state as i32);
    tx.put(agent);
}

#[test]
fn a_message_retries_a_failed_worktree_and_a_notice_does_not() {
    use v1::AgentState::{Failed, Stopped, Waiting};
    for state in [Waiting, Failed, Stopped] {
        for owner in [CHILD, LEAD] {
            in_ledger(|tx| {
                put_family(tx, "implementer", 1, true);
                own(tx, owner, failed());
                if owner != CHILD {
                    share(tx, CHILD, owner);
                }
                set_state(tx, CHILD, state);
                let case = format!("{state:?}, folder of {owner}");
                waves::push_system_notice(tx, CHILD, "news", "news".into(), None)?;
                assert_eq!(stored(tx, owner), failed(), "{case}: a notice");
                assert!(reopen(tx, CHILD, Cause::Message)?, "{case}");
                assert_retried(tx, owner, &case);
                reopen(tx, CHILD, Cause::Message)?;
                assert_retried(tx, owner, &format!("{case}: a second message"));
                Ok(())
            });
        }
    }
}

fn meta() -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        target: Some(v1::Target {
            environment_id: "env".into(),
            mission_id: Some("mission".into()),
            thread_id: Some(format!("thread-{CHILD}")),
            entity_id: Some(CHILD.into()),
            ..Default::default()
        }),
        ..Default::default()
    })
}

fn stage(tx: &mut Tx) -> Option<v1::Ref> {
    let body = b"go on".to_vec();
    let request = v1::StageBatchRequest {
        meta: meta(),
        batch_id: "b1".into(),
        purpose: Some(v1::StagePurpose::MessageBody as i32),
        ordinal: 0,
        digest: digest(&body),
        chunk: body,
        final_chunk: true,
    };
    stage_batch(tx, &request).expect("staged").result
}

fn send_as(tx: &mut Tx, mode: v1::SendDeliveryMode, turn: &str) -> Result<Accepted, Rejection> {
    let request = v1::SendRequest {
        meta: meta(),
        message_ref: stage(tx),
        delivery_mode: Some(mode as i32),
        expected_turn_id: Some(turn.to_owned()),
        ..Default::default()
    };
    send(tx, &request)
}

fn steer_as(tx: &mut Tx, method: v1::SteerMethod, turn: &str) -> Result<Accepted, Rejection> {
    let request = v1::SteerRequest {
        meta: meta(),
        turn_id: turn.to_owned(),
        method: Some(method as i32),
        message_ref: stage(tx),
        ..Default::default()
    };
    steer(tx, &request)
}

#[test]
fn only_an_accepted_safe_restart_steer_retries_a_failed_worktree() {
    type Steer = fn(&mut Tx, &str) -> Result<Accepted, Rejection>;
    let safe: [Steer; 2] = [
        |tx, turn| send_as(tx, v1::SendDeliveryMode::Restart, turn),
        |tx, turn| steer_as(tx, v1::SteerMethod::SafeRestart, turn),
    ];
    let joining: [Steer; 2] = [
        |tx, turn| send_as(tx, v1::SendDeliveryMode::Steer, turn),
        |tx, turn| steer_as(tx, v1::SteerMethod::SendNow, turn),
    ];
    let running = |tx: &mut Tx| {
        put_family(tx, "implementer", 1, false);
        let missions = &mut tx.internal().missions;
        missions.insert("mission".into(), MissionMeta::default());
        own(tx, CHILD, failed());
    };
    for steer in safe {
        in_ledger(|tx| {
            running(tx);
            assert!(steer(tx, "another-turn").is_err());
            assert_eq!(stored(tx, CHILD), failed(), "a refused steer");
            Ok(())
        });
        in_ledger(|tx| {
            running(tx);
            steer(tx, TURN)?;
            assert_retried(tx, CHILD, "safe restart");
            Ok(())
        });
    }
    for steer in joining {
        in_ledger(|tx| {
            running(tx);
            steer(tx, TURN)?;
            assert_eq!(stored(tx, CHILD), failed(), "it joins the running turn");
            Ok(())
        });
    }
}

#[tokio::test]
async fn a_settled_turn_wakes_the_outbox_only_for_a_user_of_a_worktree() {
    for uses in [true, false] {
        let dir = TempDir::new("checkout-wake");
        let notify = Arc::new(Notify::new());
        let options = OpenOptions {
            state_dir: &dir.0,
            environment_id: Some("env"),
            clock: Arc::new(SystemClock),
            outbox_notify: notify.clone(),
            mesh: Default::default(),
        };
        let store = Store::open(options, |_| Ok(())).expect("open store");
        let ran = store.run(move |writer| {
            writer.internal(move |tx| {
                put_family(tx, "implementer", 1, true);
                if uses {
                    own(tx, LEAD, failed());
                    share(tx, CHILD, LEAD);
                }
                // An ending of an older turn: the hook returns early, but the wake must not depend on that.
                on_attempt_settled(tx, CHILD, TurnEnd::default())
            })
        });
        ran.await.expect("run").expect("storage").expect("settled");
        let woken = tokio::time::timeout(Duration::from_millis(200), notify.notified()).await;
        assert_eq!(woken.is_ok(), uses);
        store.shutdown();
    }
}
