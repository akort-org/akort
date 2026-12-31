//! "Thread finished" needs a noted turn and the final state.

use super::*;
use crate::state::{AgentHold, AgentMeta, HoldReason, PendingRouteSwitch};

fn settle(tx: &mut Tx) {
    set_state(tx, "root", AgentState::Waiting);
    root_meta(tx, |meta| {
        meta.turn_id = "turn".into();
        meta.turn_settled = true;
    });
}

fn root_meta(tx: &mut Tx, change: impl FnOnce(&mut AgentMeta)) {
    change(tx.internal().agents.get_mut("root").expect("root"));
}

#[tokio::test]
async fn a_thread_is_finished_only_with_a_noted_turn_and_the_final_state() {
    type Blocker = fn(&mut Tx);
    let blockers: [(&str, Blocker); 9] = [
        ("a hold", |tx| {
            root_meta(tx, |meta| {
                meta.hold = Some(AgentHold {
                    reason: HoldReason::Outage {
                        account: "account".into(),
                        class: 0,
                        retry_after_until_ms: None,
                        resets_at: None,
                    },
                    since_ms: 1,
                });
            });
        }),
        ("a held session", |tx| {
            root_meta(tx, |meta| {
                meta.session_holds.insert("slot".into(), 1);
            });
        }),
        ("a parked route", |tx| {
            root_meta(tx, |meta| {
                meta.pending_route = Some(PendingRouteSwitch {
                    route_bytes: Vec::new(),
                    account_key: None,
                    context_policy: 0,
                    requested_generation: 1,
                    command_id: String::new(),
                    actor: String::new(),
                    device_id: String::new(),
                    target_bytes: Vec::new(),
                });
            });
        }),
        ("a running child", |tx| {
            put_agent(tx, "child", "mission", Some("root"), AgentState::Running);
        }),
        ("a queued agent", |tx| {
            put_agent(tx, "child", "mission", Some("root"), AgentState::Queued);
        }),
        ("a paused thread", |tx| {
            let mut mission = tx.get::<v1::Mission>("mission").cloned().expect("mission");
            mission.pause_phase = Some(v1::PausePhase::Paused as i32);
            tx.put(mission);
        }),
        ("a newer turn", |tx| {
            root_meta(tx, |meta| meta.turn_id = "newer".into());
        }),
        ("an unsettled turn", |tx| {
            root_meta(tx, |meta| meta.turn_settled = false);
        }),
        ("another state", |tx| {
            set_state(tx, "root", AgentState::NeedsYou)
        }),
    ];
    for (what, block) in blockers {
        let host = Host::open();
        host.write(seed_quiet).await;
        host.write(move |tx| {
            settle(tx);
            tx.note_turn_completed("root", "turn");
            block(tx);
        })
        .await;
        assert_eq!(host.kinds(), [], "{what}");
    }

    let host = Host::open();
    host.write(seed_quiet).await;
    host.write(settle).await;
    assert_eq!(host.kinds(), [], "no note");
    host.write(|tx| {
        let refused = tx.savepoint(|tx| {
            tx.note_turn_completed("root", "turn");
            Err::<(), _>(DaemonError::Invalid("refused".into()))
        });
        assert!(refused.expect("rolled back").is_err());
    })
    .await;
    assert_eq!(host.kinds(), [], "the note rolled back");
    host.write(|tx| {
        put_agent(tx, "child", "mission", Some("root"), AgentState::Waiting);
        let child = tx.internal().agents.get_mut("child").expect("child");
        child.turn_id = "turn".into();
        child.turn_settled = true;
        tx.note_turn_completed("child", "turn");
    })
    .await;
    assert_eq!(host.kinds(), [], "a child");
    host.write(|tx| {
        let kept = tx.savepoint(|tx| {
            tx.note_turn_completed("root", "turn");
            Ok::<_, DaemonError>(())
        });
        kept.expect("released").expect("kept");
        tx.note_turn_completed("root", "turn");
    })
    .await;
    assert_eq!(host.kinds(), [ActivityKind::ThreadFinished]);
}

#[tokio::test]
async fn many_finished_threads_cost_one_pass_over_the_agents() {
    use crate::state::test_support::{reset_visited, visited};
    const AGENTS: usize = 20_000;
    let host = Host::open();
    host.write(|tx| {
        for n in 0..AGENTS {
            let (thread, id) = (format!("mission-{:03}", n % 200), format!("agent-{n:05}"));
            let parent = (n >= 200).then(|| format!("agent-{:05}", n % 200));
            put_agent(tx, &id, &thread, parent.as_deref(), AgentState::Waiting);
            if n < 200 {
                put_mission(tx, &thread, "project");
                let meta = tx.internal().agents.get_mut(&id).expect("meta");
                meta.turn_id = "turn".into();
                meta.turn_settled = true;
            }
        }
        set_state(tx, "agent-19999", AgentState::Running);
    })
    .await;
    let done = host.store.run(|writer| {
        writer.internal(|tx| {
            for n in 100..200 {
                tx.note_turn_completed(&format!("agent-{n:05}"), "turn");
            }
            reset_visited();
            tx.write_journal();
            Ok(visited())
        })
    });
    let visits = done.await.expect("run").expect("no storage error");
    assert_eq!(visits.expect("accepted"), AGENTS, "one pass");
    let finished = host.rows();
    let is_marker = |row: &v1::ActivityEvent| row.known() == ActivityKind::EventsNotRecorded;
    assert_eq!(finished.iter().filter(|row| !is_marker(row)).count(), 63);
    let is_busy = |row: &v1::ActivityEvent| row.mission_id.as_deref() == Some("mission-199");
    assert!(!finished.iter().any(is_busy), "a running child");
}
