//! A spawn that fires its own wave and so brings back the parent it was made for.

use super::*;
use crate::mission::waves::open_wave;

#[test]
fn a_spawn_that_fires_its_wave_keeps_the_parent_it_brought_back() {
    world(|tx| {
        let opened = v1::OpenWaveRequest {
            parent_id: PARENT.into(),
            rule: Some(v1::WaveRule::Any as i32),
            expected_count: Some(2),
            ..Default::default()
        };
        let wave_id = open_wave(tx, &opened).expect("wave").result.expect("id").id;
        let member = v1::SpawnRequest {
            wave_id: Some(wave_id.clone()),
            ..request(ROLE, Some("work"))
        };
        let first = spawned(tx, &member);
        completion::finish(tx, &first, AgentState::Done, None).expect("first member");
        completion::finish(tx, PARENT, AgentState::Done, None).expect("parent");

        spawned(tx, &member);
        let fired = tx.get::<v1::Wave>(&wave_id).expect("wave");
        assert!(fired.wake_receipt.is_some(), "the second member fills it");
        let parent = tx.get::<v1::Agent>(PARENT).expect("parent");
        assert_eq!(agent_state(parent), Some(AgentState::Waiting));
        assert_eq!(parent.child_count, 2);
        assert_eq!(meta(tx, PARENT).system_inbox.len(), 1);
    });
}
