//! T10: whatever order things happen in, no ending is lost or told twice and no wake is forgotten.

use akort_daemon_kernel::transcript::test_support::Rng;

use super::rig::{self, A, B, C, LEAD, ROOT, Rig, begin, deliver, end_turn, message, refuse};
use super::*;
use crate::mission::pause_phase;

const TREE: [&str; 5] = [ROOT, LEAD, A, B, C];
const STEPS: u64 = 120;
const SEEDS: [u64; 4] = [1, 42, 65_537, 9_000_001];

fn live(tx: &Tx) -> bool {
    let mission = tx.get::<v1::Mission>(rig::MISSION).expect("mission");
    pause_phase(mission) == v1::PausePhase::Live
}

/// One event on one agent; an event that cannot happen now does nothing.
fn happen(tx: &mut Tx, event: u64, id: &'static str) -> Result<(), Rejection> {
    let open = rule::turn_open(tx, id);
    let ended = rule::has_ended(tx, id);
    let stopped = rig::state_of(tx, id) == AgentState::Stopped;
    match event {
        0..=2 if open && !ended => {
            rig::say(tx, id, "words");
            end_turn(tx, id, None)
        }
        3 if open && !ended => end_turn(tx, id, Some("broke")),
        4..=6 if !open && !ended && live(tx) => deliver(tx, id).map(drop),
        7 if !open && !ended && live(tx) => refuse(tx, id, "refused").map(drop),
        8 if !open && !stopped => message(tx, id).map(drop),
        9 if !ended => rig::stop_as(tx, "owner", id),
        10 if !ended && id != ROOT && id != LEAD => rig::stop_as(tx, LEAD, id),
        11 | 12 if stopped => rig::resume(tx, id),
        // A restart: every open Send is closed and the next turn is open at once.
        13 if !stopped => {
            reopen(tx, id, Cause::Message)?;
            tx.sql
                .execute(
                    "UPDATE outbox SET state = 'done' WHERE target_id = ?1",
                    [id],
                )
                .expect("close rows");
            begin(tx, id)
        }
        14 => {
            let next = match live(tx) {
                true => v1::PausePhase::Paused,
                false => v1::PausePhase::Live,
            };
            rig::set_phase(tx, next);
            if next == v1::PausePhase::Live {
                for id in TREE {
                    waves::on_parent_resumed(tx, id)?;
                }
            }
            Ok(())
        }
        15 => backstop(tx).map(drop),
        _ => Ok(()),
    }
}

#[tokio::test]
async fn t10_every_order_of_events_keeps_the_invariants() {
    for seed in SEEDS {
        let rig = Rig::open("property").await;
        rig.children(&[A, B], Some("w1")).await;
        rig.children(&[C], None).await;
        rig.step(|tx| {
            rig::put_wave(tx, "w1", 2, false, v1::WaveFailurePolicy::WaitAllTerminal);
            for id in [LEAD, A, B, C] {
                begin(tx, id)?;
            }
            Ok(())
        })
        .await;
        let mut rng = Rng(seed);
        for _ in 0..STEPS {
            let (event, id) = (rng.below(16), TREE[rng.below(5) as usize]);
            rig.step(move |tx| happen(tx, event, id)).await;
        }
        settle_down(&rig).await;
        rig.close();
    }
}

/// Lets everything still running end well: then every live agent below the root is `Done` and no result waits.
async fn settle_down(rig: &Rig) {
    rig.step(|tx| {
        rig::set_phase(tx, v1::PausePhase::Live);
        for id in TREE {
            match rig::state_of(tx, id) {
                AgentState::Stopped => rig::resume(tx, id)?,
                _ => waves::on_parent_resumed(tx, id)?,
            }
            if !rule::turn_open(tx, id) {
                message(tx, id)?;
            }
        }
        Ok(())
    })
    .await;
    for _ in 0..20 {
        for id in [A, B, C, LEAD, ROOT] {
            rig.step(move |tx| {
                if !rule::turn_open(tx, id) && !rule::has_ended(tx, id) {
                    deliver(tx, id)?;
                }
                match rule::turn_open(tx, id) {
                    true => end_turn(tx, id, None),
                    false => Ok(()),
                }
            })
            .await;
        }
    }
    rig.step(|tx| {
        for id in [LEAD, A, B, C] {
            assert_eq!(rig::state_of(tx, id), AgentState::Done, "{id}");
            assert!(rig::open_results(tx, id).is_empty(), "{id}");
        }
        assert!(tx.internal_ref().agents[ROOT].system_inbox.is_empty());
        Ok(())
    })
    .await;
}
