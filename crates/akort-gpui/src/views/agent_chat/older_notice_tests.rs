use std::sync::Arc;

use akort_client::{OlderState, StoreSnapshot};
use gpui::{
    Context, Entity, PlatformInput, Render, ScrollDelta, ScrollEvent, TestAppContext,
    VisualTestContext, Window, point, px, size,
};

use super::*;
use crate::layout::compute_layout;
use crate::session::{AgentPresentation, AgentTarget, DesktopSession};
use crate::v1;
use crate::views::agent_chat::render_agent_chat_for_window;
use crate::views::coordinator::render_coordinator;
use crate::views::test_support::test_session;

const THREAD: &str = "thread-long";

/// Shows the thread in a pop-out agent chat, or as the live Coordinator conversation.
struct Host {
    session: Entity<DesktopSession>,
    coordinator: bool,
}

impl Render for Host {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let layout = compute_layout(1512.0, 960.0, false, false);
        let target = AgentTarget {
            mission_id: "mission-long".to_owned(),
            agent_id: "agent-long".to_owned(),
            thread_id: THREAD.to_owned(),
        };
        let coordinator = self.coordinator;
        let body = self.session.update(cx, |session, cx| {
            if coordinator {
                render_coordinator(session, &layout, cx)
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
        let mut older = OlderState::default();
        older.has_more = true;
        snapshot.set_thread_older(THREAD, older);
    }
    snapshot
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
    vcx.debug_bounds("older-messages-not-loaded").is_some()
}

fn open(coordinator: bool, cx: &mut TestAppContext) -> (Entity<Host>, VisualTestContext) {
    let session = test_session(cx, true);
    let (host, vcx) = cx.add_window_view(|_, _| Host {
        session,
        coordinator,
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
        .debug_bounds("older-messages-not-loaded")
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
