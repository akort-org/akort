use std::sync::Arc;

use akort_client::OlderState;
use gpui::{Context, Entity, Render, TestAppContext, VisualTestContext, Window, px, size};

use super::*;
use crate::layout::compute_layout;
use crate::session::{AgentPresentation, AgentTarget, DesktopSession};
use crate::v1;
use crate::views::agent_chat::render_agent_chat_for_window;
use crate::views::agent_chat::window::{DEFAULT_VISIBLE_ITEMS, expand_visible_limit};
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
fn the_chat_says_so_only_when_older_messages_exist_and_all_loaded_ones_show(
    cx: &mut TestAppContext,
) {
    let (host, mut vcx) = open(false, cx);
    assert!(!show(&host, 3, false, &mut vcx));
    assert!(show(&host, 3, true, &mut vcx));

    let more = DEFAULT_VISIBLE_ITEMS + 1;
    assert!(
        !show(&host, more, true, &mut vcx),
        "loaded items are hidden"
    );
    vcx.update(|_, cx| expand_visible_limit(THREAD, cx));
    assert!(show(&host, more, true, &mut vcx));
}

#[gpui::test]
fn the_live_coordinator_chat_says_so_too(cx: &mut TestAppContext) {
    let (host, mut vcx) = open(true, cx);
    assert!(!show(&host, 3, false, &mut vcx));
    assert!(show(&host, 3, true, &mut vcx));
    assert!(!show(&host, 3, false, &mut vcx));
}
