//! What one change costs in a short and in a very long thread.

use std::collections::BTreeMap;
use std::sync::Arc;

use akort_client::transcripts::{Counters, measure};
use gpui::TestAppContext;

use super::counters::take_sparse_built;
use super::model::{ChatModel, CoordinatorModel, RouteSwitch};
use super::registry::Surface;
use super::replies::counters::take_computed;
use super::test_host::{Screen, sized, style};
use super::test_rows::{REPLY_ROWS_BEFORE, TestThread, text};
use super::view::ChatView;
use crate::coordinator::JumpFilter;
use crate::v1::{self, transcript_item::Body};
use akort_ui_kit::scale_counters;

const SIZES: [usize; 2] = [1_000, 100_000];
const SPAWNS: usize = 20;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Cost {
    /// Messages the view reads outside rendering.
    read: usize,
    /// Messages the client reads to compare the two windows.
    compared: usize,
    /// Entries of the row map that are built again.
    built: usize,
    /// Pointers of the window that are copied.
    copied: usize,
}

struct Bench {
    thread: TestThread,
    model: ChatModel,
    view: ChatView,
}

fn spawn(child: usize) -> v1::TranscriptItem {
    let mut item = text("");
    item.body = Some(Body::Spawn(v1::SpawnNotice {
        child_agent_id: format!("worker-{child}"),
        ..Default::default()
    }));
    item
}

impl Bench {
    /// The same batches, workers and route switch at any size; the messages between them are more.
    fn new(messages: usize) -> Self {
        let every = messages / SPAWNS;
        let thread = TestThread::filled(messages, |index| match index % every {
            0 => spawn(index / every),
            1 => v1::TranscriptItem {
                wave_id: format!("wave-{}", index / every),
                ..text("In a batch")
            },
            _ => text("Words"),
        });
        let agent = |ix: usize| v1::Agent {
            parent_id: Some("root".to_owned()),
            wave_id: Some(format!("wave-{}", ix % SPAWNS)),
            ..Default::default()
        };
        let wave = |ix: usize| v1::Wave {
            parent_id: "root".to_owned(),
            generation: ix as u64,
            ..Default::default()
        };
        let agents: BTreeMap<_, _> = (0..60)
            .map(|ix| (format!("worker-{ix}"), agent(ix)))
            .collect();
        let waves: BTreeMap<_, _> = (0..SPAWNS)
            .map(|ix| (format!("wave-{ix}"), wave(ix)))
            .collect();
        let model = ChatModel {
            window: thread.window(),
            coordinator: Some(CoordinatorModel {
                root_id: "root".into(),
                filter: JumpFilter::Latest,
                agents: Arc::new(agents),
                waves: Arc::new(waves),
                route_switch: Some(RouteSwitch {
                    key: "switch".into(),
                    occurred_at: Some((1, 0)),
                }),
            }),
            style: style(0.0),
            ..Default::default()
        };
        let mut view = ChatView::new(Surface::Coordinator, |_, _, _| 0.0);
        view.sync(&model);
        Self {
            thread,
            model,
            view,
        }
    }

    fn cost(&mut self, change: impl FnOnce(&mut TestThread, &mut ChatModel)) -> Cost {
        change(&mut self.thread, &mut self.model);
        self.model.window = self.thread.window();
        scale_counters::take();
        take_sparse_built();
        let ((), client): ((), Counters) = measure(|| {
            self.view.sync(&self.model);
        });
        assert_eq!(self.view.rows().window().len(), self.thread.ordinals.len());
        let counts = scale_counters::take();
        Cost {
            read: counts.rows(scale_counters::Surface::Coordinator).visited,
            compared: client.rows_visited,
            built: take_sparse_built(),
            copied: client.row_pointers_cloned
                + client.spine_pointers_cloned
                + client.trie_entries_cloned,
        }
    }
}

type Change = fn(&mut TestThread, &mut ChatModel);

#[test]
fn a_change_costs_the_same_at_a_thousand_and_a_hundred_thousand_messages() {
    let changes: [(&str, Change); 9] = [
        ("append 1", |thread, _| thread.append(1, |_| text("New"))),
        ("change the last", |thread, _| {
            let last = *thread.ordinals.back().expect("a message");
            thread.put(last, text("Longer words"));
        }),
        ("change one inside", |thread, _| {
            let inside = thread.ordinals[thread.ordinals.len() / 2 + 5];
            thread.put(inside, text("Other words"));
        }),
        ("name a batch later", |thread, _| {
            let inside = thread.ordinals[thread.ordinals.len() / 2 + 6];
            let named = v1::TranscriptItem {
                wave_id: "wave-new".to_owned(),
                ..text("Words")
            };
            thread.put(inside, named);
        }),
        ("append a spawn", |thread, _| {
            thread.append(1, |_| spawn(50))
        }),
        ("prepend 50", |thread, _| {
            thread.prepend(50, |_| text("Old"))
        }),
        ("change an agent", |_, model| {
            let coordinator = model.coordinator.as_mut().expect("a Coordinator");
            let agents = Arc::make_mut(&mut coordinator.agents);
            agents.entry("worker-55".to_owned()).or_default().title = "Renamed".to_owned();
        }),
        ("show the errors", |_, model| {
            model.coordinator.as_mut().expect("a Coordinator").filter = JumpFilter::Errors;
        }),
        ("no change", |_, _| ()),
    ];
    let mut benches = SIZES.map(Bench::new);
    println!("change: cost at {SIZES:?} messages");
    for (name, change) in changes {
        let [short, long] = benches.each_mut().map(|bench| bench.cost(change));
        println!("{name}: {short:?} / {long:?}");
        // How a window is cut into chunks differs, and the client reads up to one chunk around a change.
        let same = |cost: Cost| (cost.read, cost.built, cost.copied);
        assert_eq!(same(short), same(long), "{name}");
        assert!(short.compared <= 128 && long.compared <= 128, "{name}");
        assert!(long.read <= 3 * 50, "{name} reads {} messages", long.read);
        assert_eq!(long.copied, 0, "{name} copies nothing of the window");
        assert!(
            name != "change an agent" || long.read == 0,
            "agents are not in messages"
        );
    }
}

/// The most text that one row lays out: its own 8 KiB and 2 KiB of the row before it.
const MAX_SHOWN: usize = 10 * 1_024;

#[test]
fn a_change_to_a_long_reply_reads_and_computes_only_the_rows_it_reaches() {
    let full = |_: u64| text(&"Some words, **bold** ones too. ".repeat(300)[..8 * 1_024]);
    let mut thread = TestThread::of_reply();
    let mut view = ChatView::new(Surface::InlineAgent, |_, _, _| 0.0);
    let mut cost = |thread: &TestThread| {
        scale_counters::take();
        take_computed();
        let model = ChatModel {
            window: thread.window(),
            ..Default::default()
        };
        view.sync(&model);
        for (id, item) in model.window.ids().zip(model.window.rows()) {
            let Some(Body::Text(own)) = &item.body else {
                panic!("only text");
            };
            let replies = view.rows().replies();
            let shown = replies.body(id, &own.text);
            assert!(shown.is_none_or(|body| body.moved.len() + body.own.len() <= MAX_SHOWN));
        }
        let read = scale_counters::take().rows(scale_counters::Surface::AgentChat);
        (read.visited, take_computed())
    };
    thread.append(10, full);
    assert_eq!(cost(&thread), (10, 0), "its start is not loaded");
    thread.prepend(64, full);
    assert_eq!(cost(&thread), (64, 0), "a page without the start");
    let left = REPLY_ROWS_BEFORE as usize - 64;
    thread.prepend(left, full);
    let rows = thread.ordinals.len();
    assert_eq!(cost(&thread), (left, rows), "each row behind it once");

    let last = *thread.ordinals.back().expect("a row");
    thread.append(1, |_| text("The next row "));
    assert_eq!(cost(&thread), (1, 2), "the row before it is cut");
    thread.put(last + 1, text("The next row grows"));
    assert_eq!(cost(&thread), (1, 1), "a delta");
    thread.trim(30);
    assert_eq!(cost(&thread), (0, 0), "a trim");
    assert_eq!(cost(&thread), (0, 0), "no change");
}

#[gpui::test]
fn a_frame_builds_the_rows_near_the_viewport_whatever_the_thread_holds(cx: &mut TestAppContext) {
    let mut built = SIZES.map(|messages| {
        let mut screen = Screen::new(0, Surface::Coordinator, cx);
        screen.thread = TestThread::filled(messages, |_| sized(40));
        screen.show();
        scale_counters::take();
        let frame = |screen: &mut Screen| {
            screen.show();
            scale_counters::take()
                .rows(scale_counters::Surface::Coordinator)
                .built
        };
        screen.thread.append(1, |_| sized(40));
        let append = frame(&mut screen);
        screen.scroll(3_000.0);
        screen.thread.prepend(50, |_| sized(40));
        let prepend = frame(&mut screen);
        screen.scroll_to_top(0.0);
        scale_counters::take();
        screen.thread.prepend(50, |_| sized(40));
        [append, prepend, frame(&mut screen)]
    });
    println!("rows built by append, prepend, prepend under the control: {built:?}");
    built.sort_unstable();
    assert_eq!(built[0], built[1]);
    assert!(built[1].iter().all(|rows| *rows < 80), "{built:?}");
}
