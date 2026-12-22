use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{AkortStore, BackendMode, DeviceScope, InterestPhase, InterestStatus, connect};
use gpui::{AppContext as _, Render, TestAppContext, VisualTestContext, Window, size};

use super::super::timeline::ITEM_LOOKUPS;
use super::*;
use crate::layout::compute_layout;
use crate::session::TURN_ITEMS_READ;
use crate::session::bootstrap_store;
use crate::views::agent_chat::delivery::{ActiveTurn, TurnState};

const ITEMS: usize = 30_000;
const WAVES: usize = 200;
const AGENTS: usize = 400;
const ROOT: &str = "agent-big";
const THREAD: &str = "thread-big";
const MISSION: &str = "mission-big";

struct Host(Entity<DesktopSession>);

impl Render for Host {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let layout = compute_layout(1512.0, 960.0, false, false);
        let body = self
            .0
            .update(cx, |session, cx| render_coordinator(session, &layout, cx));
        div().size_full().child(body)
    }
}

fn text_item(ordinal: usize, text: String) -> v1::TranscriptItem {
    v1::TranscriptItem {
        thread_id: THREAD.to_owned(),
        turn_id: format!("turn-{}", ordinal / 10),
        ordinal: ordinal as u64,
        body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
            text,
            ..Default::default()
        })),
        ..Default::default()
    }
}

fn big_snapshot() -> StoreSnapshot {
    let mut snapshot = StoreSnapshot::default();
    Arc::make_mut(&mut snapshot.missions).insert(
        MISSION.to_owned(),
        v1::Mission {
            root_id: ROOT.to_owned(),
            ..Default::default()
        },
    );
    let agents = Arc::make_mut(&mut snapshot.agents);
    agents.insert(
        ROOT.to_owned(),
        v1::Agent {
            thread_id: THREAD.to_owned(),
            state: Some(v1::AgentState::Running as i32),
            ..Default::default()
        },
    );
    for ix in 0..AGENTS {
        agents.insert(
            format!("worker-{ix}"),
            v1::Agent {
                parent_id: Some(ROOT.to_owned()),
                wave_id: Some(format!("wave-{}", ix % WAVES)),
                ..Default::default()
            },
        );
    }
    let waves = Arc::make_mut(&mut snapshot.waves);
    for ix in 0..WAVES {
        waves.insert(
            format!("wave-{ix}"),
            v1::Wave {
                parent_id: ROOT.to_owned(),
                generation: ix as u64,
                ..Default::default()
            },
        );
    }
    let transcript = Arc::make_mut(&mut snapshot.transcript);
    for ix in 0..ITEMS {
        transcript.insert(format!("item-{ix}"), text_item(ix, format!("Turn {ix}")));
    }
    snapshot
}

/// Transcript lookups, index rebuilds, rows built and items read for turns since the last call.
fn take_counts(vcx: &mut VisualTestContext) -> (usize, usize, usize, usize) {
    vcx.update(|_, cx| {
        let state = cx.default_global::<LiveConversations>();
        (
            ITEM_LOOKUPS.take(),
            std::mem::take(&mut state.index.rebuilds),
            std::mem::take(&mut state.rows_built),
            TURN_ITEMS_READ.take(),
        )
    })
}

#[gpui::test]
fn long_conversation_is_indexed_once_and_builds_only_rows_near_the_viewport(
    cx: &mut TestAppContext,
) {
    let rt = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
    let store = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let scope = DeviceScope {
            environment_id: ENV_LOCAL.to_owned(),
            principal_id: "owner-test".to_owned(),
            device_id: "desktop-local".to_owned(),
        };
        let store = AkortStore::new(connected.client.clone(), scope);
        bootstrap_store(&store).await.expect("store bootstraps");
        store
    });
    let session = cx.new(|cx| {
        let mut session =
            DesktopSession::new(rt, store, None, "live", MISSION.to_owned(), false, cx);
        session.assume_transcript_interest("big-transcript", THREAD);
        let mut snapshot = big_snapshot();
        snapshot.interests = Arc::new(vec![InterestStatus {
            interest_id: "big-transcript".to_owned(),
            generation: 1,
            phase: InterestPhase::Live,
            applied_cursor: Some(1),
            caught_up: true,
        }]);
        session.snapshot = Arc::new(snapshot);
        session
    });
    let running = |turn: usize| {
        TurnState::Running(ActiveTurn {
            agent_id: ROOT.to_owned(),
            turn_id: format!("turn-{turn}"),
        })
    };
    let turn_state = |vcx: &VisualTestContext| session.read_with(vcx, |s, _| s.turn_state(THREAD));
    ITEM_LOOKUPS.take();
    TURN_ITEMS_READ.take();
    let (host, vcx) = cx.add_window_view(|_, _| Host(session.clone()));
    let mut vcx = vcx.clone();
    vcx.simulate_resize(size(px(1512.0), px(960.0)));
    vcx.run_until_parked();

    let (lookups, rebuilds, built, turn_items) = take_counts(&mut vcx);
    println!("first frames: {lookups} lookups, {rebuilds} rebuilds, {built} rows built");
    assert_eq!(rebuilds, 1);
    assert_eq!(lookups, 2 * ITEMS, "one ordering and one indexing pass");
    assert!((1..200).contains(&built), "{built} rows built");
    assert!(vcx.debug_bounds("delivery-mode-Restart").is_some());
    assert_eq!(turn_items, ITEMS, "one pass finds every thread's turn");
    assert_eq!(turn_state(&vcx), running((ITEMS - 1) / 10));

    for _ in 0..5 {
        session.update(&mut vcx, |session, _| {
            let mut snapshot = (*session.snapshot).clone();
            snapshot.revision += 1;
            session.snapshot = Arc::new(snapshot);
        });
        host.update(&mut vcx, |_, cx| cx.notify());
        vcx.run_until_parked();
    }
    let (lookups, rebuilds, built, turn_items) = take_counts(&mut vcx);
    println!("five unchanged frames: {lookups} lookups, {rebuilds} rebuilds, {built} rows built");
    assert_eq!((lookups, rebuilds, turn_items), (0, 0, 0));
    assert!((5..500).contains(&built), "{built} rows built");

    session.update(&mut vcx, |session, _| {
        let mut snapshot = (*session.snapshot).clone();
        let last = ITEMS - 1;
        Arc::make_mut(&mut snapshot.transcript)
            .insert(format!("item-{last}"), text_item(last, "Longer".repeat(40)));
        Arc::make_mut(&mut snapshot.transcript).insert(
            format!("item-{ITEMS}"),
            text_item(ITEMS, "Next turn".into()),
        );
        session.snapshot = Arc::new(snapshot);
    });
    host.update(&mut vcx, |_, cx| cx.notify());
    vcx.run_until_parked();
    let (lookups, rebuilds, built, turn_items) = take_counts(&mut vcx);
    println!("one streamed update: {lookups} lookups, {rebuilds} rebuilds, {built} rows built");
    assert_eq!((lookups, rebuilds), (2 * (ITEMS + 1), 1));
    assert_eq!(turn_items, ITEMS + 1);
    assert_eq!(turn_state(&vcx), running(ITEMS / 10));
    assert!(built < 100, "{built} rows built");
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
