//! Which regions one message repaints.

use gpui::{Context, TestAppContext};

use super::super::tests::{assert_fresh, open};
use akort_ui_kit::scale_counters::{REGIONS, Region};
use akort_ui_session::session::{DesktopSession, DetailsSubView, PanelTab};
use akort_ui_session::test_support::scale::{coordinator_id, put_row};

/// The panel shows thread 0 beside its chat, then thread 1; thread 2 is on neither.
#[gpui::test]
fn a_row_repaints_only_the_regions_that_show_its_thread(cx: &mut TestAppContext) {
    type Show = fn(&mut DesktopSession, usize, &mut Context<DesktopSession>);
    let pages: [(&str, Show); 4] = [
        ("tree", |s, thread, cx| {
            s.set_tab(PanelTab::Tree, cx);
            s.tree_focused_subtree = Some(coordinator_id(thread));
        }),
        ("grid", |s, thread, cx| {
            s.pinned_grid_ids = vec![coordinator_id(thread)];
            s.set_tab(PanelTab::Grid, cx);
        }),
        ("details", |s, thread, cx| {
            s.selected_agent_id = Some(coordinator_id(thread));
            s.set_tab(PanelTab::Details, cx);
            s.active_details = DetailsSubView::Log;
        }),
        ("inline chat", |s, thread, cx| {
            assert!(s.open_agent_inline_by_id(&coordinator_id(thread), cx));
        }),
    ];
    for (name, show) in pages {
        for shown in [0, 1] {
            let mut app = open(cx);
            app.act(|session, cx| {
                show(session, shown, cx);
                cx.notify();
            });
            app.take_counts();
            for thread in 0..3 {
                for text in ["One more row", "A longer row\n\n- a\n- b"] {
                    app.publish(|snapshot| put_row(snapshot, thread, 90, text.to_owned()));
                    let renders = app.take_counts().renders;
                    let chat = usize::from(thread == 0);
                    // The mission's own agents stay in the Tree's key under a focused subtree.
                    let panel = usize::from(thread == shown || name == "tree" && thread == 0);
                    let mut expected = [0; REGIONS];
                    expected[Region::Chat as usize] = chat;
                    expected[Region::Panel as usize] = panel;
                    assert_eq!(renders, expected, "{name}, {thread}");
                    assert_fresh(&mut app, name);
                    app.take_counts();
                }
            }
        }
    }
}
