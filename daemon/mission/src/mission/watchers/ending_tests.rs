//! A watcher agent runs again at its next trigger: no turn or delivery ends it, and its parent never hears of a stop.

use super::*;
use crate::mission::completion::DeliveryEnd;
use crate::mission::interrupted_turn::tests::{
    CHILD, TURN, assert_goes_on, child_state, completed_at, in_ledger, notices, put_family,
};
use crate::state::TurnEnd;

const WATCHER: &str = "watcher-1";

#[test]
fn no_turn_or_delivery_ends_a_watcher() {
    let failed = TurnEnd {
        turn_id: TURN.to_owned(),
        turn_generation: 1,
        completed: false,
        reason: Some("codex failed".to_owned()),
    };
    for end in [completed_at(1), failed] {
        in_ledger(|tx| {
            put_family(tx, "watcher", 1, true);
            assert!(is_watcher_agent(tx.state(), CHILD));
            completion::on_attempt_settled(tx, CHILD, end)?;
            assert_goes_on(tx, "turn");
            let reason = "refused".to_owned();
            completion::on_delivery_ended(tx, CHILD, "send:1", DeliveryEnd::Refused { reason })?;
            assert_goes_on(tx, "delivery");
            Ok(())
        });
    }
}

/// The removal deletes the `Watcher` row before it stops the agent.
#[test]
fn a_removed_watcher_stops_without_a_notice() {
    in_ledger(|tx| {
        put_family(tx, "watcher", 1, true);
        tx.put(v1::Watcher {
            r#ref: Some(tx.make_ref("watchers", WATCHER, 1)),
            rule_ref: Some(tx.make_ref("watch_rules", "rule", 1)),
            root_id: CHILD.to_owned(),
            enabled: true,
            last_run_at: None,
            generation: 1,
        });
        let request = v1::SetWatcherRequest {
            meta: Some(v1::CommandMeta {
                target: Some(v1::Target {
                    entity_id: Some(WATCHER.to_owned()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            action: Some(v1::WatcherAction::Remove as i32),
            ..Default::default()
        };
        set_watcher(tx, &request)?;
        assert!(tx.get::<v1::Watcher>(WATCHER).is_none());
        assert_eq!(child_state(tx), Some(AgentState::Stopped));
        assert_eq!(notices(tx), Vec::<String>::new());
        Ok(())
    });
}
