use super::*;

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
            from_account_key: "first".to_owned(),
            ..Default::default()
        };
        event.occurred_at.get_or_insert_default().seconds = seconds;
        Arc::make_mut(&mut self.snapshot.route_events).insert(id.to_owned(), event);
    }

    fn rows(&self, filter: JumpFilter) -> Vec<String> {
        let keys: Vec<String> = self.snapshot.transcript.keys().cloned().collect();
        live_rows(&self.snapshot, ROOT, &keys, filter)
            .into_iter()
            .map(|row| match row {
                LiveRow::Batch(id) => format!("batch:{id}"),
                LiveRow::Workers { workers, hidden } => {
                    let ids: Vec<&str> = workers.iter().map(|w| w.agent_id.as_str()).collect();
                    format!("workers:{}+{hidden}", ids.join(","))
                }
                LiveRow::Entry(
                    CoordinatorTimelineEntry::Transcript { key, .. }
                    | CoordinatorTimelineEntry::FallbackHandoff { key, .. },
                ) => key,
            })
            .collect()
    }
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
    for ix in 0..UNANNOUNCED_WORKER_LIMIT {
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
fn batch_progress_comes_from_the_wave_row() {
    let mut wave = v1::Wave {
        finished_count: 1,
        required_count: 3,
        ..Default::default()
    };
    assert_eq!(batch_status(&wave).as_deref(), Some("Waiting on 1/3 leads"));
    wave.wake_receipt = Some(v1::Receipt::default());
    assert_eq!(batch_status(&wave).as_deref(), Some("1/3 leads done"));
    wave.required_count = 0;
    assert_eq!(batch_status(&wave), None);
}
