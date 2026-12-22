//! The Coordinator's rows in `ChatView` against `live_rows`, which scans the whole snapshot.

use super::live_index::{LiveRow, live_rows};
use super::*;
use crate::v1::transcript_item::Body;
use crate::views::chat_view::registry::Surface;
use crate::views::chat_view::test_rows::{Random, THREAD, TestThread, text};
use crate::views::chat_view::{
    ChatModel, ChatStyle, ChatView, CoordinatorModel, RouteSwitch, RowId,
};

const ROOT: &str = "agent-root";
const MISSION: &str = "mission-root";
const FILTERS: [JumpFilter; 3] = [
    JumpFilter::Latest,
    JumpFilter::Decisions,
    JumpFilter::Errors,
];

struct Fixture {
    snapshot: StoreSnapshot,
    thread: TestThread,
    random: Random,
    made: u64,
}

fn reference(id: String) -> Option<v1::Ref> {
    Some(v1::Ref {
        id,
        ..Default::default()
    })
}

fn random_item(random: &mut Random, has_handoffs: bool) -> v1::TranscriptItem {
    let mut item = text("words");
    item.body = Some(match random.below(if has_handoffs { 40 } else { 39 }) {
        0..=5 => Body::Spawn(v1::SpawnNotice {
            child_agent_id: format!("worker-{}", random.below(14)),
            ..Default::default()
        }),
        6..=12 => {
            let outcomes = [
                v1::ToolOutcome::Failed,
                v1::ToolOutcome::Ambiguous,
                v1::ToolOutcome::Succeeded,
            ];
            Body::Tool(v1::ToolSummary {
                outcome: Some(outcomes[random.below(3)] as i32),
                ..Default::default()
            })
        }
        13..=16 => Body::Text(v1::TextSegment {
            continuation_ref: reference(format!("result-{}", random.below(6))),
            ..Default::default()
        }),
        39 => Body::Handoff(v1::HandoffNotice::default()),
        ix => Body::Text(v1::TextSegment {
            text: format!("Words {ix}"),
            ..Default::default()
        }),
    });
    if random.one_in(6) {
        item.wave_id = format!("wave-{}", random.below(9));
    }
    if random.one_in(2) {
        item.occurred_at.get_or_insert_default().seconds = i64::try_from(random.below(60)).unwrap();
    }
    item
}

impl Fixture {
    fn new(seed: u64) -> Self {
        let mut snapshot = StoreSnapshot::default();
        let mission = v1::Mission {
            root_id: ROOT.to_owned(),
            ..Default::default()
        };
        Arc::make_mut(&mut snapshot.missions).insert(MISSION.to_owned(), mission);
        Arc::make_mut(&mut snapshot.agents).insert(ROOT.to_owned(), v1::Agent::default());
        Self {
            snapshot,
            thread: TestThread::new(0),
            random: Random::new(seed),
            made: 0,
        }
    }

    fn change_group(&mut self) {
        let random = &mut self.random;
        match random.below(3) {
            0 => {
                let state = [v1::AgentState::Running, v1::AgentState::Done][random.below(2)];
                let parent = if random.one_in(6) { "worker-0" } else { ROOT };
                let wave = random.below(18);
                let agent = v1::Agent {
                    parent_id: Some(parent.to_owned()),
                    wave_id: (wave < 9).then(|| format!("wave-{wave}")),
                    state: Some(state as i32),
                    ..Default::default()
                };
                let id = format!("worker-{}", random.below(60));
                Arc::make_mut(&mut self.snapshot.agents).insert(id, agent);
            }
            1 => {
                let parent = if random.one_in(5) { "elsewhere" } else { ROOT };
                let receipt = v1::Receipt {
                    result: reference(format!("result-{}", random.below(6))),
                    ..Default::default()
                };
                let wave = v1::Wave {
                    parent_id: parent.to_owned(),
                    generation: random.below(6) as u64,
                    wake_receipt: random.one_in(2).then_some(receipt),
                    ..Default::default()
                };
                let id = format!("wave-{}", random.below(9));
                Arc::make_mut(&mut self.snapshot.waves).insert(id, wave);
            }
            _ => {
                self.made += 1;
                let mut event = v1::RouteEvent {
                    r#ref: reference(format!("switch-{}", self.made)),
                    agent_id: ROOT.to_owned(),
                    from_account_key: "first".to_owned(),
                    to_account_key: "second".to_owned(),
                    pin_generation: self.made,
                    ..Default::default()
                };
                if !random.one_in(5) {
                    let seconds = i64::try_from(random.below(70)).unwrap();
                    event.occurred_at.get_or_insert_default().seconds = seconds;
                }
                let events = Arc::make_mut(&mut self.snapshot.route_events);
                if random.one_in(2) {
                    events.clear();
                }
                events.insert(format!("switch-{}", self.made), event);
            }
        }
    }

    fn change_thread(&mut self, has_handoffs: bool) {
        let Self { thread, random, .. } = self;
        let loaded = thread.ordinals.len();
        match random.below(8) {
            0..=2 => {
                let count = random.below(12);
                thread.append(count, |_| random_item(random, has_handoffs));
            }
            3 | 4 => {
                let count = random.below(12);
                thread.prepend(count, |_| random_item(random, has_handoffs));
            }
            5 if loaded > 0 => thread.trim(random.below(loaded.min(9))),
            6 if random.one_in(3) => thread.remove(random.below(loaded)),
            _ if loaded > 0 => {
                let ordinal = thread.ordinals[random.below(loaded)];
                thread.put(ordinal, random_item(random, has_handoffs));
            }
            _ => {}
        }
        self.snapshot.transcript = Arc::clone(&self.thread.transcripts);
    }

    fn model(&self, filter: JumpFilter) -> ChatModel {
        let snapshot = &self.snapshot;
        // Without messages the timeline holds nothing but the route switch.
        let switch = ordered_coordinator_timeline(snapshot, ROOT, &[], true).pop();
        let route_switch = switch.map(|entry| match entry {
            CoordinatorTimelineEntry::FallbackHandoff {
                key, occurred_at, ..
            } => RouteSwitch {
                key: key.into(),
                occurred_at,
            },
            CoordinatorTimelineEntry::Transcript { key } => panic!("no message was given: {key}"),
        });
        let mut model = ChatModel::of(snapshot, THREAD, ChatStyle::default());
        model.coordinator = Some(CoordinatorModel {
            root_id: ROOT.into(),
            filter,
            agents: Arc::clone(&snapshot.agents),
            waves: Arc::clone(&snapshot.waves),
            route_switch,
        });
        model
    }

    /// Each row with the message behind it and the number of workers it stands for.
    fn expected(&self, filter: JumpFilter) -> Vec<(RowId, Option<String>, usize)> {
        let keys: Vec<String> = self.thread.window().ids().cloned().collect();
        let rows = live_rows(&self.snapshot, ROOT, &keys, filter).into_iter();
        rows.map(|row| match row {
            LiveRow::Batch(id) => (RowId::Batch(id.into()), None, 0),
            LiveRow::Worker {
                agent_id,
                notice_key,
            } => (RowId::Worker(agent_id.into()), notice_key, 0),
            LiveRow::MoreWorkers { batch, hidden } => {
                (RowId::MoreWorkers(batch.map(Into::into)), None, hidden)
            }
            LiveRow::Entry(CoordinatorTimelineEntry::Transcript { key }) => {
                (RowId::Item(key.clone().into()), Some(key), 0)
            }
            LiveRow::Entry(CoordinatorTimelineEntry::FallbackHandoff { key, .. }) => {
                (RowId::RouteSwitch(key.into()), None, 0)
            }
            LiveRow::OlderNotLoaded | LiveRow::Outgoing(_) => panic!("not part of the index"),
        })
        .collect()
    }
}

fn check(view: &mut ChatView, fixture: &Fixture, filter: JumpFilter, step: &str) {
    view.sync(&fixture.model(filter));
    let expected = fixture.expected(filter);
    if view.filter() != filter {
        assert!(
            filter == JumpFilter::Errors && expected.is_empty(),
            "{step}"
        );
        return;
    }
    let rows = view.rows();
    let shown: Vec<_> = (0..rows.len())
        .filter_map(|position| rows.row(position))
        .map(|row| {
            let item = row.item.and_then(|index| rows.window().id(index).cloned());
            (row.id, item, row.hidden_workers)
        })
        .collect();
    assert_eq!(shown, expected, "{filter:?}, {step}");
}

#[test]
fn rows_follow_the_live_index_through_random_changes() {
    let new_view = || ChatView::new(Surface::Coordinator, |_, _, _| 0.0);
    let mut kinds = HashMap::<&str, usize>::new();
    for seed in 0..150 {
        let mut fixture = Fixture::new(seed);
        let mut views = FILTERS.map(|_| new_view());
        let mut switching = new_view();
        // A recorded handoff hides the route switch, so most runs have none.
        let has_handoffs = seed % 3 == 0;
        for _ in 0..seed {
            fixture.change_group();
        }
        for step in 0..40 {
            for _ in 0..=fixture.random.below(3) {
                if fixture.random.one_in(3) {
                    fixture.change_group();
                } else {
                    fixture.change_thread(has_handoffs);
                }
            }
            let step = format!("seed {seed}, step {step}");
            for (view, filter) in views.iter_mut().zip(FILTERS) {
                check(view, &fixture, filter, &step);
            }
            let filter = FILTERS[fixture.random.below(3)];
            check(&mut switching, &fixture, filter, &step);
            for (id, _, _) in fixture.expected(JumpFilter::Latest) {
                let kind = match id {
                    RowId::Batch(_) => "batch",
                    RowId::Worker(_) => "worker",
                    RowId::MoreWorkers(_) => "more workers",
                    RowId::RouteSwitch(_) => "route switch",
                    _ => "message",
                };
                *kinds.entry(kind).or_default() += 1;
            }
        }
    }
    assert_eq!(kinds.len(), 5, "every kind of row was compared: {kinds:?}");
    assert!(kinds.values().all(|count| *count > 500), "{kinds:?}");
}
