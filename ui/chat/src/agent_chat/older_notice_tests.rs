use std::sync::Arc;

use akort_client::{OlderState, StoreSnapshot};
use gpui::{
    Context, Entity, PlatformInput, Render, ScrollDelta, ScrollEvent, TestAppContext,
    VisualTestContext, Window, point, px, size,
};

use super::*;
use crate::agent_chat::render_agent_chat_for_window;
use crate::coordinator::render_coordinator_with_state;
use crate::v1;
use akort_ui_kit::layout::compute_layout;
use akort_ui_session::session::{AgentPresentation, AgentTarget, DesktopSession};
use akort_ui_session::test_support::test_session;

const THREAD: &str = "thread-long";

/// Shows the thread in a pop-out agent chat, or as the live Coordinator conversation.
struct Host {
    session: Entity<DesktopSession>,
    coordinator: bool,
    frames: usize,
}

impl Render for Host {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.frames += 1;
        let layout = compute_layout(1512.0, 960.0, false, false);
        let target = AgentTarget {
            mission_id: "mission-long".to_owned(),
            agent_id: "agent-long".to_owned(),
            thread_id: THREAD.to_owned(),
        };
        let coordinator = self.coordinator;
        let body = self.session.update(cx, |session, cx| {
            if coordinator {
                render_coordinator_with_state(session, &layout, None, cx)
            } else {
                let detached = AgentPresentation::Detached;
                render_agent_chat_for_window(session, &target, detached, None, &layout, cx)
            }
        });
        div().size_full().child(body)
    }
}

fn snapshot(items: usize, has_older: bool) -> StoreSnapshot {
    let mut snapshot = StoreSnapshot::default();
    Arc::make_mut(&mut snapshot.missions).insert(
        "mission-long".to_owned(),
        v1::Mission {
            root_id: "agent-long".to_owned(),
            ..Default::default()
        },
    );
    Arc::make_mut(&mut snapshot.agents).insert(
        "agent-long".to_owned(),
        v1::Agent {
            thread_id: THREAD.to_owned(),
            ..Default::default()
        },
    );
    for ix in 0..items {
        Arc::make_mut(&mut snapshot.transcript).insert(
            format!("item-{ix}"),
            v1::TranscriptItem {
                thread_id: THREAD.to_owned(),
                ordinal: ix as u64,
                body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                    text: format!("Message {ix}"),
                    ..Default::default()
                })),
                ..Default::default()
            },
        );
    }
    if has_older {
        snapshot.set_thread_older(THREAD, older(|_| ()));
    }
    snapshot
}

fn older(change: impl FnOnce(&mut OlderState)) -> OlderState {
    let mut older = OlderState::default();
    older.has_more = true;
    change(&mut older);
    older
}

fn show(host: &Entity<Host>, items: usize, has_older: bool, vcx: &mut VisualTestContext) -> bool {
    host.update(vcx, |host, cx| {
        host.session.update(cx, |session, _| {
            session.active_mission_id = "mission-long".to_owned();
            session.snapshot = Arc::new(snapshot(items, has_older));
        });
        cx.notify();
    });
    vcx.run_until_parked();
    vcx.debug_bounds("older-messages").is_some()
}

fn open(coordinator: bool, cx: &mut TestAppContext) -> (Entity<Host>, VisualTestContext) {
    let session = test_session(cx, true);
    let (host, vcx) = cx.add_window_view(|_, _| Host {
        session,
        coordinator,
        frames: 0,
    });
    let vcx = vcx.clone();
    vcx.simulate_resize(size(px(1512.0), px(960.0)));
    (host, vcx)
}

#[gpui::test]
fn the_chat_says_so_above_the_oldest_loaded_message_and_only_when_older_ones_exist(
    cx: &mut TestAppContext,
) {
    let (host, mut vcx) = open(false, cx);
    assert!(!show(&host, 3, false, &mut vcx));
    assert!(show(&host, 3, true, &mut vcx));

    assert!(
        !show(&host, 61, true, &mut vcx),
        "the end of the thread is on screen"
    );
    let bounds = vcx
        .debug_bounds("agent-chat-transcript")
        .expect("the chat is drawn");
    for _ in 0..40 {
        vcx.update(|window, cx| {
            let wheel = ScrollEvent {
                position: bounds.center(),
                delta: ScrollDelta::Pixels(point(px(0.0), px(500.0))),
                ..Default::default()
            };
            window.dispatch_event(PlatformInput::Scroll(wheel), cx);
        });
        vcx.run_until_parked();
    }
    let notice = vcx
        .debug_bounds("older-messages")
        .expect("above the oldest loaded message");
    let oldest = vcx
        .debug_bounds("agent-chat-row-item-0")
        .expect("the oldest loaded message");
    assert!(notice.bottom() <= oldest.top());
}

#[gpui::test]
fn the_live_coordinator_chat_says_so_too(cx: &mut TestAppContext) {
    let (host, mut vcx) = open(true, cx);
    assert!(!show(&host, 3, false, &mut vcx));
    assert!(show(&host, 3, true, &mut vcx));
    assert!(!show(&host, 3, false, &mut vcx));
}

fn show_older(host: &Entity<Host>, older: OlderState, vcx: &mut VisualTestContext) {
    host.update(vcx, |host, cx| {
        host.session.update(cx, |session, _| {
            session.detach_store_feed();
            session.active_mission_id = "mission-long".to_owned();
            let mut snapshot = snapshot(61, false);
            snapshot.set_thread_older(THREAD, older);
            session.snapshot = Arc::new(snapshot);
        });
        cx.notify();
    });
    vcx.run_until_parked();
}

fn scroll_to_top(coordinator: bool, vcx: &mut VisualTestContext) {
    let list = if coordinator {
        "coordinator-thread"
    } else {
        "agent-chat-transcript"
    };
    let position = vcx.debug_bounds(list).expect("the chat is drawn").center();
    for _ in 0..40 {
        vcx.update(|window, cx| {
            let wheel = ScrollEvent {
                position,
                delta: ScrollDelta::Pixels(point(px(0.0), px(500.0))),
                ..Default::default()
            };
            window.dispatch_event(PlatformInput::Scroll(wheel), cx);
        });
        vcx.run_until_parked();
    }
}

#[gpui::test]
fn the_row_is_as_high_in_every_state_and_nothing_below_it_moves(cx: &mut TestAppContext) {
    for coordinator in [false, true] {
        let (host, mut vcx) = open(coordinator, cx);
        let failed = |reason: &str| older(|older| older.error = Some(reason.to_owned()));
        show_older(&host, failed("link down"), &mut vcx);
        scroll_to_top(coordinator, &mut vcx);
        let first = if coordinator {
            "conversation-row-item-0"
        } else {
            "agent-chat-row-item-0"
        };
        let places = |vcx: &mut VisualTestContext| {
            let row = vcx.debug_bounds("older-messages").expect("the row");
            (row, vcx.debug_bounds(first).expect("the oldest message"))
        };
        let before = places(&mut vcx);
        let states = [
            (
                older(|older| older.loading = true),
                "older-messages-loading",
            ),
            (
                failed(&"no route to host ".repeat(40)),
                "older-messages-failed",
            ),
            (failed("link down"), "older-messages-retry"),
            (older(|_| ()), "older-messages-load"),
        ];
        for (state, shows) in states {
            show_older(&host, state, &mut vcx);
            assert!(vcx.debug_bounds(shows).is_some(), "{shows}");
            assert_eq!(
                places(&mut vcx),
                before,
                "{shows}, coordinator: {coordinator}"
            );
        }
    }
}

/// The runtime of the test session never runs, so a request stays on its way.
#[gpui::test]
fn a_request_made_by_the_layout_leaves_the_window_idle(cx: &mut TestAppContext) {
    for coordinator in [false, true] {
        let (host, mut vcx) = open(coordinator, cx);
        host.update(&mut vcx, |host, cx| {
            host.session
                .update(cx, |session, _| session.detach_store_feed());
        });
        let before = host.read_with(&vcx, |host, _| host.frames);
        assert!(show(&host, 3, true, &mut vcx));
        assert!(vcx.debug_bounds("older-messages-loading").is_some());
        let drawn = host.read_with(&vcx, |host, _| host.frames) - before;
        assert!(drawn <= 3, "coordinator: {coordinator}, {drawn} frames");
        for _ in 0..5 {
            vcx.run_until_parked();
        }
        let after = host.read_with(&vcx, |host, _| host.frames) - before;
        assert_eq!(after, drawn, "coordinator: {coordinator}");
    }
}
