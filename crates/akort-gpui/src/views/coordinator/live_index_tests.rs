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

    fn live_rows(&self, filter: JumpFilter) -> Vec<LiveRow> {
        let keys: Vec<String> = self.snapshot.transcript.keys().cloned().collect();
        live_rows(&self.snapshot, ROOT, &keys, filter)
    }

    /// One label per row; neighbouring workers share one.
    fn rows(&self, filter: JumpFilter) -> Vec<String> {
        let rows = self.live_rows(filter);
        rows.chunk_by(|a, b| a.is_worker() && b.is_worker())
            .map(|group| match &group[0] {
                LiveRow::Batch(id) => format!("batch:{id}"),
                LiveRow::OlderNotLoaded => "older".to_owned(),
                LiveRow::Entry(_) | LiveRow::Outgoing(_) => group[0].id().1.to_owned(),
                LiveRow::Worker { .. } | LiveRow::MoreWorkers { .. } => {
                    let mut ids = Vec::new();
                    let mut hidden_total = 0;
                    for row in group {
                        match row {
                            LiveRow::MoreWorkers { hidden, .. } => hidden_total += hidden,
                            _ => ids.push(row.id().1),
                        }
                    }
                    format!("workers:{}+{hidden_total}", ids.join(","))
                }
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
fn route_event_row_claims_only_what_the_event_records() {
    let mut f = Fixture::new();
    f.worker("a", None);
    f.text("ask", 10, None);
    f.route_switch("switch", "a", 20);
    let notice = |f: &Fixture| {
        f.live_rows(JumpFilter::Errors)
            .into_iter()
            .find_map(|row| match row {
                LiveRow::Entry(CoordinatorTimelineEntry::FallbackHandoff {
                    notice,
                    occurred_at,
                    ..
                }) => Some((notice, occurred_at)),
                _ => None,
            })
    };
    let expected = v1::HandoffNotice {
        from_account_key: "first".to_owned(),
        to_account_key: "second".to_owned(),
        ..Default::default()
    };
    assert_eq!(
        notice(&f),
        Some((Box::new(expected.clone()), Some((20, 0))))
    );

    let edit = |f: &mut Fixture, change: &dyn Fn(&mut v1::RouteEvent)| {
        let events = Arc::make_mut(&mut f.snapshot.route_events);
        change(events.get_mut("switch").expect("switch"));
    };
    for (kind, cause, reason) in [
        (
            v1::RouteEventKind::Rollover,
            Some(v1::ErrorClass::MacroQuotaExhausted),
            v1::HandoffReason::Quota,
        ),
        (
            v1::RouteEventKind::Rollover,
            Some(v1::ErrorClass::ProviderOutage),
            v1::HandoffReason::Outage,
        ),
        (
            v1::RouteEventKind::ManualSwitch,
            None,
            v1::HandoffReason::Manual,
        ),
        (
            v1::RouteEventKind::Failback,
            None,
            v1::HandoffReason::Failback,
        ),
    ] {
        edit(&mut f, &|event| {
            event.kind = Some(kind as i32);
            event.cause = cause.map(|cause| cause as i32);
        });
        let (recorded, _) = notice(&f).expect("route event");
        assert_eq!(recorded.reason, Some(reason as i32));
        assert_eq!(
            (recorded.context_policy, recorded.cache_impact),
            (None, None)
        );
    }

    edit(&mut f, &|event| {
        event.kind = Some(v1::RouteEventKind::Released as i32);
        event.to_account_key.clear();
    });
    assert_eq!(notice(&f), None, "a released route is not a switch");
}
