use std::collections::HashSet;

use akort_proto::utc_to_timestamp;
use chrono::{DateTime, Utc};

use super::*;
use akort_ui_session::test_support::scale::summarize_threads;

/// The per-mission walk this module replaced, kept as the reference for its results.
fn thread_latest_timestamp(snapshot: &StoreSnapshot, mission_id: &str) -> (i64, i32, u64) {
    let mut best = (0i64, 0i32);
    let mut consider = |ts: (i64, i32)| {
        if ts > best {
            best = ts;
        }
    };

    if let Some(mission) = snapshot.missions.get(mission_id)
        && let Some(ts) = mission.stale_since.as_ref()
    {
        consider((ts.seconds, ts.nanos));
    }

    let mission_threads: HashSet<&str> = snapshot
        .agents
        .iter()
        .filter(|(agent_id, _)| snapshot.agent_mission(agent_id).as_deref() == Some(mission_id))
        .map(|(_, a)| a.thread_id.as_str())
        .collect();

    for item in snapshot.transcript.values() {
        if mission_threads.contains(item.thread_id.as_str())
            && let Some(ts) = item.occurred_at.as_ref()
        {
            consider((ts.seconds, ts.nanos));
        }
    }

    for event in snapshot.route_events.values() {
        if snapshot.agent_mission(&event.agent_id).as_deref() == Some(mission_id)
            && let Some(ts) = event.occurred_at.as_ref()
        {
            consider((ts.seconds, ts.nanos));
        }
    }

    for req in snapshot.requests.values() {
        let source = snapshot.needs_you_source(req);
        if source.mission_id == Some(mission_id)
            && let Some(ts) = req.created_at.as_ref()
        {
            consider((ts.seconds, ts.nanos));
        }
    }

    let rev = snapshot
        .missions
        .get(mission_id)
        .and_then(|m| m.r#ref.as_ref())
        .map_or(0, |r| r.revision);
    (best.0, best.1, rev)
}

fn at(seconds: i64, nanos: u32) -> Option<DateTime<Utc>> {
    DateTime::from_timestamp(seconds, nanos)
}

/// Deterministic pseudo-random numbers below `bound`.
struct Numbers(u64);

impl Numbers {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % bound
    }

    fn stamp(&mut self) -> Option<DateTime<Utc>> {
        let seconds = self.below(6) as i64 - 1;
        let nanos = self.below(3) as u32;
        (self.below(5) > 0).then(|| at(seconds, nanos)).flatten()
    }
}

/// Small id and time ranges, so ties, shared threads, orphans and parent cycles all occur.
fn varied_snapshot(seed: u64) -> StoreSnapshot {
    let mut n = Numbers(seed);
    let mut snapshot = StoreSnapshot::default();
    let missions = Arc::make_mut(&mut snapshot.missions);
    for ix in 0..8 {
        missions.insert(
            format!("mission-{ix}"),
            v1::Mission {
                root_id: format!("agent-{}", n.below(7)),
                stale_since: (n.below(3) == 0)
                    .then(|| n.stamp())
                    .flatten()
                    .map(utc_to_timestamp),
                r#ref: (n.below(4) > 0).then(|| v1::Ref {
                    revision: n.below(3),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
    }
    let agents = Arc::make_mut(&mut snapshot.agents);
    for ix in 0..24 {
        let parent_id = match n.below(8) {
            0 => None,
            1 => Some(String::new()),
            2 => Some("agent-missing".to_owned()),
            _ if ix < 5 => None,
            _ => Some(format!("agent-{}", n.below(24))),
        };
        let thread_id = match n.below(6) {
            0 => String::new(),
            _ => format!("thread-{}", n.below(16)),
        };
        agents.insert(
            format!("agent-{ix}"),
            v1::Agent {
                parent_id,
                thread_id,
                ..Default::default()
            },
        );
    }
    let transcript = Arc::make_mut(&mut snapshot.transcript);
    for ix in 0..40 {
        let thread_id = match n.below(8) {
            0 => String::new(),
            _ => format!("thread-{}", n.below(18)),
        };
        transcript.insert(
            format!("item-{ix}"),
            v1::TranscriptItem {
                thread_id,
                occurred_at: n.stamp().map(utc_to_timestamp),
                ..Default::default()
            },
        );
    }
    summarize_threads(&mut snapshot);
    let events = Arc::make_mut(&mut snapshot.route_events);
    for ix in 0..6 {
        events.insert(
            format!("event-{ix}"),
            v1::RouteEvent {
                agent_id: format!("agent-{}", n.below(26)),
                occurred_at: n.stamp().map(utc_to_timestamp),
                ..Default::default()
            },
        );
    }
    let requests = Arc::make_mut(&mut snapshot.requests);
    for ix in 0..6 {
        requests.insert(
            format!("request-{ix}"),
            v1::OwnerRequest {
                source_id: format!("agent-{}", n.below(26)),
                source_mission_id: match n.below(4) {
                    0 => Some(String::new()),
                    1 => Some(format!("mission-{}", n.below(9))),
                    _ => None,
                },
                created_at: n.stamp().map(utc_to_timestamp),
                ..Default::default()
            },
        );
    }
    snapshot
}

#[test]
fn one_pass_gives_every_mission_the_recency_of_the_old_walk() {
    let mut distinct = HashSet::new();
    for seed in 0..300 {
        let snapshot = varied_snapshot(seed);
        let recency = cached_thread_recency(&snapshot);
        assert_eq!(recency.len(), snapshot.missions.len());
        for id in snapshot.missions.keys() {
            let expected = thread_latest_timestamp(&snapshot, id);
            assert_eq!(recency[id], expected, "seed {seed}, {id}");
            distinct.insert(expected);
        }
    }
    assert!(
        distinct.len() > 20,
        "the fixture varies: {}",
        distinct.len()
    );
}

#[test]
fn recency_is_computed_once_per_snapshot_and_holds_no_old_rows() {
    let mut snapshot = varied_snapshot(7);
    PASSES.set(0);
    for _ in 0..5 {
        cached_thread_recency(&snapshot);
        snapshot.revision += 1;
        snapshot = snapshot.clone();
    }
    assert_eq!(PASSES.get(), 1, "one pass for all missions and renders");
    assert_eq!(Arc::strong_count(&snapshot.thread_summaries), 1);

    Arc::make_mut(&mut snapshot.transcript).insert(
        "item-new".to_owned(),
        v1::TranscriptItem {
            thread_id: snapshot.agents["agent-0"].thread_id.clone(),
            occurred_at: at(99, 0).map(utc_to_timestamp),
            ..Default::default()
        },
    );
    summarize_threads(&mut snapshot);
    let recency = cached_thread_recency(&snapshot);
    assert_eq!(PASSES.get(), 2);
    for id in snapshot.missions.keys() {
        assert_eq!(recency[id], thread_latest_timestamp(&snapshot, id));
    }
}
