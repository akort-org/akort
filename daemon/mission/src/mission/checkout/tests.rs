use chrono::{TimeZone, Utc};

use super::*;
use crate::state::AgentMeta;
use crate::storage::run_detached;

#[test]
fn a_checkout_is_wanted_while_its_owner_or_a_sharer_is_live() {
    use v1::AgentState::{Done, Running, Waiting};
    let now = Utc.timestamp_opt(0, 0).unwrap();
    for (owner, sharer, expected) in [
        (Running, Done, true),
        (Done, Waiting, true),
        (Done, Done, false),
    ] {
        let mut state = DaemonState::default();
        run_detached(&mut state, "env", now, |tx| {
            for (id, agent, from) in [("a", owner, None), ("b", sharer, Some("a".to_owned()))] {
                tx.put(v1::Agent {
                    r#ref: Some(tx.make_ref("agents", id, 1)),
                    state: Some(agent as i32),
                    ..Default::default()
                });
                let meta = AgentMeta {
                    checkout_from: from,
                    ..Default::default()
                };
                tx.internal().agents.insert(id.into(), meta);
            }
            Ok(())
        })
        .expect("ledger")
        .expect("seed");
        assert_eq!(wanted(&state, "a"), expected, "{owner:?} {sharer:?}");
    }
}
