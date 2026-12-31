//! A view that follows random changes shows the same rows as a new view of the same thread.
//!
//! The rows of a new view are checked against fixed orders in `coordinator/live_rows_tests.rs`.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use gpui::SharedString;

use super::model::{ChatModel, CoordinatorModel, RouteSwitch};
use super::registry::Surface;
use super::rows::RowId;
use super::test_rows::{REPLY_ROWS_BEFORE, Random, TestThread, text};
use super::view::ChatView;
use crate::coordinator::JumpFilter;
use crate::v1::{self, transcript_item::Body};

const ROOT: &str = "agent-root";
const FILTERS: [JumpFilter; 3] = [
    JumpFilter::Latest,
    JumpFilter::Decisions,
    JumpFilter::Errors,
];

/// A row, the message behind it and the number of workers it stands for.
type Shown = (RowId, Option<String>, usize);

struct Fixture {
    agents: Arc<BTreeMap<String, v1::Agent>>,
    waves: Arc<BTreeMap<String, v1::Wave>>,
    switch: Option<RouteSwitch>,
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
        Self {
            agents: Arc::default(),
            waves: Arc::default(),
            switch: None,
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
                Arc::make_mut(&mut self.agents).insert(id, agent);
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
                Arc::make_mut(&mut self.waves).insert(id, wave);
            }
            _ => {
                self.made += 1;
                let seconds = i64::try_from(random.below(70)).unwrap();
                self.switch = (!random.one_in(8)).then(|| RouteSwitch {
                    key: SharedString::from(format!("switch-{}", self.made)),
                    occurred_at: (!random.one_in(5)).then_some((seconds, 0)),
                });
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
    }

    fn model(&self, filter: JumpFilter) -> ChatModel {
        ChatModel {
            window: self.thread.window(),
            coordinator: Some(CoordinatorModel {
                root_id: ROOT.into(),
                filter,
                agents: Arc::clone(&self.agents),
                waves: Arc::clone(&self.waves),
                route_switch: self.switch.clone(),
            }),
            ..Default::default()
        }
    }
}

fn new_view() -> ChatView {
    ChatView::new(Surface::Coordinator, |_, _, _| 0.0)
}

/// The rows after a sync; `None` when there is no error to list.
fn synced(view: &mut ChatView, model: &ChatModel, filter: JumpFilter) -> Option<Vec<Shown>> {
    view.sync(model);
    let rows = view.rows();
    let shown = (0..rows.len()).filter_map(|position| rows.row(position));
    let shown = shown.map(|row| {
        let item = row.item.and_then(|index| rows.window().id(index).cloned());
        (row.id, item, row.hidden_workers)
    });
    let shown: Vec<Shown> = shown.collect();
    if view.filter() != filter {
        assert_eq!(filter, JumpFilter::Errors, "only an empty list is refused");
        return None;
    }
    Some(shown)
}

#[test]
fn a_view_follows_random_changes_like_a_new_one() {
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
            let turned_to = fixture.random.below(3);
            for (ix, (view, filter)) in views.iter_mut().zip(FILTERS).enumerate() {
                let model = fixture.model(filter);
                let expected = synced(&mut new_view(), &model, filter);
                let at = format!("{filter:?}, seed {seed}, step {step}");
                let followed = synced(view, &model, filter);
                // Once errors were listed, an empty list stays one.
                assert_eq!(
                    followed.unwrap_or_default(),
                    expected.clone().unwrap_or_default(),
                    "{at}"
                );
                if ix == turned_to {
                    let shown = synced(&mut switching, &model, filter);
                    assert_eq!(
                        shown.unwrap_or_default(),
                        expected.clone().unwrap_or_default(),
                        "switching to {at}"
                    );
                }
                for (id, _, _) in expected.into_iter().flatten() {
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
    }
    assert_eq!(kinds.len(), 5, "every kind of row was compared: {kinds:?}");
    assert!(kinds.values().all(|count| *count > 500), "{kinds:?}");
}

/// A trim is left out: the rows after it stay as they were, and a new view would wait for their start.
#[test]
fn a_view_follows_a_reply_like_a_new_one() {
    let (mut waited, mut resolved) = (0, 0);
    for seed in 0..80 {
        let mut fixture = Fixture::new(seed);
        fixture.thread = TestThread::of_reply();
        let mut view = new_view();
        let mut was_waiting = false;
        for step in 0..30 {
            let Fixture { thread, random, .. } = &mut fixture;
            let count = 1 + random.below(12);
            let first = thread.ordinals.front().copied().unwrap_or(1_000_000);
            let before = first + REPLY_ROWS_BEFORE - 1_000_000;
            let older = count.min(usize::try_from(before).expect("small"));
            let last = thread.ordinals.back().copied();
            match (random.below(4), last) {
                (0, _) | (_, None) => thread.append(count, |_| reply_row(random)),
                (1, Some(last)) => thread.put(last, reply_row(random)),
                (_, Some(_)) => thread.prepend(older, |_| reply_row(random)),
            }
            let mut model = fixture.model(JumpFilter::Latest);
            if seed % 2 == 0 {
                model.coordinator = None;
            }
            let expected = synced(&mut new_view(), &model, JumpFilter::Latest);
            let followed = synced(&mut view, &model, JumpFilter::Latest);
            assert_eq!(followed, expected, "seed {seed}, step {step}");
            let is_waiting = view.rows().replies().waiting() > 0;
            waited += usize::from(is_waiting);
            resolved += usize::from(was_waiting && !is_waiting);
            was_waiting = is_waiting;
        }
    }
    assert!(waited > 100 && resolved > 20, "{waited}, {resolved}");
}

fn reply_row(random: &mut Random) -> v1::TranscriptItem {
    let mut item = text("words ");
    if random.one_in(15) {
        item.body = Some(Body::Tool(v1::ToolSummary::default()));
    }
    item
}
