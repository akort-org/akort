use gpui::{Render, TestAppContext, Window, size};

use super::*;
use crate::layout::compute_layout;
use crate::views::test_support::test_session;

struct Host(Entity<DesktopSession>);

impl Render for Host {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let layout = compute_layout(1512.0, 960.0, false, false);
        let body = self.0.update(cx, |session, cx| {
            render_projects_section(session, &layout, None, false, cx)
        });
        div().flex().flex_col().w(px(280.0)).h_full().child(body)
    }
}

#[gpui::test]
fn the_sidebar_says_so_only_when_a_list_was_cut_off(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    let (host, vcx) = cx.add_window_view(|_, _| Host(session.clone()));
    let mut vcx = vcx.clone();
    vcx.simulate_resize(size(px(1512.0), px(960.0)));
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("rail-lists-truncated").is_none());

    session.update(&mut vcx, |session, _| {
        let mut snapshot = (*session.snapshot).clone();
        Arc::make_mut(&mut snapshot.truncated_lists).insert("missions".to_owned(), 5_000);
        session.snapshot = Arc::new(snapshot);
    });
    host.update(&mut vcx, |_, cx| cx.notify());
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("rail-lists-truncated").is_some());
}
