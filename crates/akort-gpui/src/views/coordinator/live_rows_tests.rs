//! Rows of a live conversation, in order, as `ChatView` shows what `chat_model` gives it.

use super::*;
use crate::views::chat_view::{ChatView, Row};
use crate::views::scale_counters;

const ROOT: &str = "agent-billing";
const THREAD: &str = "thread-billing";
const MISSION: &str = "mission-billing";

struct Fixture {
    snapshot: StoreSnapshot,
    ordinal: u64,
}

impl Fixture {
    fn new() -> Self {
        let mut fixture = Self {
            snapshot: StoreSnapshot::default(),
            ordinal: 0,
        };
        Arc::make_mut(&mut fixture.snapshot.missions).insert(
            MISSION.to_owned(),
            v1::Mission {
                root_id: ROOT.to_owned(),
                ..Default::default()
            },
        );
        fixture.agent(ROOT, None, None, v1::AgentState::Running);
        fixture
    }

    fn agent(&mut self, id: &str, parent: Option<&str>, wave: Option<&str>, state: v1::AgentState) {
        Arc::make_mut(&mut self.snapshot.agents).insert(
            id.to_owned(),
            v1::Agent {
                parent_id: parent.map(str::to_owned),
                wave_id: wave.map(str::to_owned),
                thread_id: format!("thread-{id}"),
                state: Some(state as i32),
                ..Default::default()
            },
        );
    }

    fn worker(&mut self, id: &str, wave: Option<&str>) {
        self.agent(id, Some(ROOT), wave, v1::AgentState::Running);
    }

    fn wave(&mut self, id: &str, parent: &str, generation: u64, wake: Option<v1::Receipt>) {
        Arc::make_mut(&mut self.snapshot.waves).insert(
            id.to_owned(),
            v1::Wave {
                parent_id: parent.to_owned(),
                generation,
                finished_count: 1,
                required_count: 2,
                wake_receipt: wake,
                ..Default::default()
            },
        );
    }

    fn item(&mut self, id: &str, seconds: i64, body: v1::transcript_item::Body) {
        self.ordinal += 1;
        let mut item = v1::TranscriptItem {
            thread_id: THREAD.to_owned(),
            ordinal: self.ordinal,
            body: Some(body),
            ..Default::default()
        };
        item.occurred_at.get_or_insert_default().seconds = seconds;
        Arc::make_mut(&mut self.snapshot.transcript).insert(id.to_owned(), item);
    }

    fn text(&mut self, id: &str, seconds: i64, continuation: Option<&str>) {
        self.item(
            id,
            seconds,
            v1::transcript_item::Body::Text(v1::TextSegment {
                text: id.to_owned(),
                continuation_ref: continuation.map(reference),
                ..Default::default()
            }),
        );
    }

    fn spawn(&mut self, id: &str, seconds: i64, child: &str) {
        self.item(
            id,
            seconds,
            v1::transcript_item::Body::Spawn(v1::SpawnNotice {
                child_agent_id: child.to_owned(),
                ..Default::default()
            }),
        );
    }

    fn tool(&mut self, id: &str, seconds: i64, outcome: v1::ToolOutcome) {
        self.item(
            id,
            seconds,
            v1::transcript_item::Body::Tool(v1::ToolSummary {
                outcome: Some(outcome as i32),
                ..Default::default()
            }),
        );
    }

    fn route_switch(&mut self, id: &str, agent: &str, seconds: i64) {
        let mut event = v1::RouteEvent {
            r#ref: Some(reference(id)),
            agent_id: agent.to_owned(),
            kind: Some(v1::RouteEventKind::Rollover as i32),
            from_account_key: "first".to_owned(),
            to_account_key: "second".to_owned(),
            ..Default::default()
        };
        event.occurred_at.get_or_insert_default().seconds = seconds;
        Arc::make_mut(&mut self.snapshot.route_events).insert(id.to_owned(), event);
    }

    fn undated(&mut self, id: &str) {
        self.text(id, 0, None);
        Arc::make_mut(&mut self.snapshot.transcript)
            .get_mut(id)
            .expect(id)
            .occurred_at = None;
    }

    fn model(&self, filter: JumpFilter) -> ChatModel {
        let switch = UnrecordedSwitch::find(&self.snapshot, ROOT);
        let switch = switch.as_ref();
        chat_model(
            &self.snapshot,
            ROOT,
            THREAD,
            filter,
            switch,
            Vec::new(),
            0.0,
        )
    }

    /// One label per row; neighbouring workers share one.
    fn rows(&self, filter: JumpFilter) -> Vec<String> {
        let mut view = new_view();
        view.sync(&self.model(filter));
        labels(&view)
    }
}

fn new_view() -> ChatView {
    ChatView::new(Surface::Coordinator, row_gap)
}

fn rows_of(view: &ChatView) -> Vec<Row> {
    let rows = view.rows();
    (0..rows.len()).filter_map(|at| rows.row(at)).collect()
}

fn is_worker(row: &Row) -> bool {
    matches!(row.id, RowId::Worker(_) | RowId::MoreWorkers(_))
}

fn labels(view: &ChatView) -> Vec<String> {
    let rows = rows_of(view);
    rows.chunk_by(|a, b| is_worker(a) && is_worker(b))
        .map(|group| match &group[0].id {
            RowId::Batch(id) => format!("batch:{id}"),
            RowId::Older => "older".to_owned(),
            RowId::Item(id) | RowId::RouteSwitch(id) | RowId::Outgoing(id) => id.to_string(),
            RowId::Verification(id) => panic!("no verification card here: {id}"),
            RowId::Worker(_) | RowId::MoreWorkers(_) => {
                let listed = group.iter().filter_map(|row| match &row.id {
                    RowId::Worker(id) => Some(id.as_ref()),
                    _ => None,
                });
                let ids: Vec<&str> = listed.collect();
                let hidden: usize = group.iter().map(|row| row.hidden_workers).sum();
                format!("workers:{}+{hidden}", ids.join(","))
            }
        })
        .collect()
}

fn reference(id: &str) -> v1::Ref {
    v1::Ref {
        id: id.to_owned(),
        ..Default::default()
    }
}

#[test]
fn announced_workers_stay_in_place_once_and_lead_their_batch() {
    let mut f = Fixture::new();
    f.worker("a", Some("w1"));
    f.worker("b", Some("w1"));
    f.wave("w1", ROOT, 1, None);
    f.wave("w-other", "agent-elsewhere", 1, None);
    f.text("z-ask", 10, None);
    f.spawn("y-spawn-a", 20, "a");
    f.spawn("x-spawn-b", 21, "b");
    f.spawn("w-spawn-a-again", 22, "a");
    f.text("a-report", 30, None);
    assert_eq!(
        f.rows(JumpFilter::Latest),
        ["z-ask", "batch:w1", "workers:a,b+0", "a-report"]
    );
    assert_eq!(
        f.rows(JumpFilter::Decisions),
        ["z-ask", "batch:w1", "a-report"]
    );

    let mut view = new_view();
    view.sync(&f.model(JumpFilter::Latest));
    let notice = |row: &Row| view.rows().window().id(row.item?).cloned();
    let workers = rows_of(&view).into_iter().filter(is_worker);
    let notices: Vec<_> = workers.map(|row| notice(&row)).collect();
    assert_eq!(
        notices,
        ["y-spawn-a", "x-spawn-b"].map(|id| Some(id.to_owned())),
        "each card keeps the first notice of its worker"
    );
}

#[test]
fn unannounced_workers_follow_their_batch_and_loose_ones_close_the_thread() {
    let mut f = Fixture::new();
    let woken = v1::Receipt {
        result: Some(reference("artifact-1")),
        ..Default::default()
    };
    f.wave("w1", ROOT, 1, Some(woken));
    f.wave("w2", ROOT, 2, None);
    f.worker("done", Some("w1"));
    f.worker("busy", Some("w2"));
    f.worker("loose", None);
    f.agent("nested", Some("busy"), None, v1::AgentState::Running);
    f.text("ask", 10, None);
    f.text("wake", 20, Some("artifact-1"));
    f.text("reply", 30, None);
    assert_eq!(
        f.rows(JumpFilter::Latest),
        [
            "ask",
            "batch:w1",
            "workers:done+0",
            "wake",
            "reply",
            "workers:loose+0",
            "batch:w2",
            "workers:busy+0",
        ]
    );
}

#[test]
fn overflowing_workers_are_counted_not_dropped() {
    let mut f = Fixture::new();
    f.agent("a-finished", Some(ROOT), None, v1::AgentState::Done);
    for ix in 0..8 {
        f.worker(&format!("w{ix}"), None);
    }
    f.text("ask", 10, None);
    assert_eq!(
        f.rows(JumpFilter::Latest),
        ["ask", "workers:w0,w1,w2,w3,w4,w5,w6,w7+1"]
    );
}

#[test]
fn errors_keep_only_failures_and_handoffs_of_this_thread() {
    let mut f = Fixture::new();
    f.worker("a", None);
    f.agent("stranger", None, None, v1::AgentState::Running);
    f.text("ask", 10, None);
    f.tool("ok", 20, v1::ToolOutcome::Succeeded);
    f.tool("failed", 30, v1::ToolOutcome::Failed);
    f.route_switch("theirs", "stranger", 50);
    assert_eq!(f.rows(JumpFilter::Errors), ["failed"]);

    f.route_switch("ours", "a", 25);
    assert_eq!(f.rows(JumpFilter::Errors), ["ours", "failed"]);
    assert_eq!(
        f.rows(JumpFilter::Latest),
        ["ask", "ok", "ours", "failed", "workers:a+0"]
    );
    assert_eq!(f.rows(JumpFilter::Decisions), ["ask", "ok", "failed"]);
}

#[test]
fn ordinals_order_rows_even_when_imported_rows_lack_dates() {
    let mut f = Fixture::new();
    f.worker("a", None);
    f.undated("z-imported");
    f.text("y-late-clock", 90, None);
    f.undated("x-imported");
    f.text("w-reply", 20, None);
    let rows = ["z-imported", "y-late-clock", "x-imported", "w-reply"];
    assert_eq!(f.rows(JumpFilter::Decisions), rows);

    f.route_switch("switch", "a", 30);
    assert_eq!(
        f.rows(JumpFilter::Latest),
        [&rows[..], &["switch", "workers:a+0"]].concat()
    );
}

#[test]
fn a_route_switch_goes_after_earlier_messages_until_a_message_records_it() {
    let (t_0953, t_1042, t_1050) = (1_796_464_380, 1_796_467_320, 1_796_467_800);
    let mut f = Fixture::new();
    f.worker("map-view", None);
    f.text("ti-update-0953", t_0953, None);
    f.route_switch("route-map-view-2", "map-view", t_1042);
    let workers = "workers:map-view+0";
    assert_eq!(
        f.rows(JumpFilter::Latest),
        ["ti-update-0953", "route-map-view-2", workers]
    );

    let handoff = v1::transcript_item::Body::Handoff(v1::HandoffNotice::default());
    f.item("ti-handoff-1042", t_1042, handoff);
    f.text("ti-update-1050", t_1050, None);
    assert_eq!(
        f.rows(JumpFilter::Latest),
        [
            "ti-update-0953",
            "ti-handoff-1042",
            "ti-update-1050",
            workers
        ]
    );
}

#[test]
fn messages_are_read_once_and_then_only_when_they_change() {
    let mut f = Fixture::new();
    f.text("ti-1", 10, None);
    let mut view = new_view();
    let mut read_by_sync = |f: &Fixture| {
        scale_counters::take();
        view.sync(&f.model(JumpFilter::Latest));
        let read = scale_counters::take().rows(scale_counters::Surface::Coordinator);
        (labels(&view), read.visited)
    };
    assert_eq!(read_by_sync(&f), (vec!["ti-1".to_owned()], 1));
    assert_eq!(read_by_sync(&f).1, 0);
    f.snapshot.revision += 1;
    assert_eq!(read_by_sync(&f).1, 0, "a new revision of the same rows");

    f.text("ti-2", 20, None);
    let (rows, read) = read_by_sync(&f);
    assert_eq!(rows, ["ti-1", "ti-2"]);
    assert_eq!(read, 1, "only the new message");
}
