use std::time::{Duration, Instant};

use gpui::{Pixels, Render, TestAppContext, Window};

use super::*;
use crate::chat_view::registry::Surface;
use akort_ui_session::test_support::test_session;

const THREAD: &str = "thread-a";
const KEY: &str = "item-a";
const ROWS: [&str; 2] = ["agent-row", "coordinator-row"];

/// Shows one item as an agent chat does, then as the Coordinator does.
struct Host {
    session: Entity<DesktopSession>,
    view: Entity<ChatView>,
    item: v1::TranscriptItem,
}

impl Render for Host {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let target = AgentTarget {
            mission_id: "mission-a".to_owned(),
            agent_id: "agent-a".to_owned(),
            thread_id: THREAD.to_owned(),
        };
        let surfaces = [
            RowSurface::Agent(&target),
            RowSurface::Coordinator("agent-a"),
        ];
        let rows = self.session.update(cx, |session, cx| {
            surfaces.map(|surface| {
                let row = RowContext {
                    session,
                    surface,
                    thread_id: THREAD,
                    window_id: None,
                    view: &self.view,
                    row: None,
                    bump: 0.0,
                };
                row.render_item(KEY, &self.item, None, cx)
            })
        });
        let rows = ROWS.into_iter().zip(rows).filter_map(|(name, row)| {
            let shown = div().w_full().flex_none().child(row?);
            Some(shown.debug_selector(|| name.to_owned()))
        });
        div().size_full().flex().flex_col().children(rows)
    }
}

/// The height of the row on each surface, `None` where the item draws nothing.
fn heights(body: Body, highlighted: Option<&str>, cx: &mut TestAppContext) -> [Option<Pixels>; 2] {
    let session = test_session(cx, true);
    let highlighted_item = highlighted.map(|key| {
        let until = Instant::now() + Duration::from_secs(3600);
        (THREAD.to_owned(), key.to_owned(), until)
    });
    cx.update(|cx| {
        cx.default_global::<TranscriptCitationUiState>()
            .highlighted_item = highlighted_item;
    });
    let item = v1::TranscriptItem {
        thread_id: THREAD.to_owned(),
        body: Some(body),
        ..Default::default()
    };
    let (_, vcx) = cx.add_window_view(|_, cx| Host {
        session,
        view: cx.new(|_| ChatView::new(Surface::Coordinator, |_, _, _| 0.0)),
        item,
    });
    vcx.run_until_parked();
    ROWS.map(|name| vcx.debug_bounds(name).map(|bounds| bounds.size.height))
}

#[gpui::test]
fn only_an_agent_chat_draws_a_spawn_notice(cx: &mut TestAppContext) {
    let notice = v1::SpawnNotice {
        child_agent_id: "agent-child".to_owned(),
        ..Default::default()
    };
    let [agent, coordinator] = heights(Body::Spawn(notice), None, cx);
    assert!(agent.is_some_and(|height| height > px(0.0)));
    assert_eq!(coordinator, None);
}

#[gpui::test]
fn both_surfaces_box_the_cited_item_and_no_other(cx: &mut TestAppContext) {
    let tool = || Body::Tool(v1::ToolSummary::default());
    let plain = heights(tool(), None, cx);
    assert!(plain.iter().all(Option::is_some));
    assert_eq!(heights(tool(), Some("item-b"), cx), plain);
    // Padding of 6 and a border of 1 above and below.
    let boxed = plain.map(|height| height.map(|height| height + px(14.0)));
    assert_eq!(heights(tool(), Some(KEY), cx), boxed);
}

#[gpui::test]
fn a_long_refusal_wraps_instead_of_being_cut(cx: &mut TestAppContext) {
    let marker = |label: String| {
        Body::Marker(v1::MarkerNotice {
            marker_id: "marker-a".to_owned(),
            label,
        })
    };
    let refusal = "Not delivered: launch refused: launch spec: unknown workspace";
    let short = heights(marker("Not delivered: busy".to_owned()), None, cx);
    let path = format!("{refusal} \"/home/{}\"", "long-folder-name/".repeat(30));
    for (row, long) in short.into_iter().zip(heights(marker(path), None, cx)) {
        let (short, long) = (row.expect("a row"), long.expect("a row"));
        assert!(long >= short * 2.0, "{long:?} against {short:?}");
    }
}
