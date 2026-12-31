use gpui::{Entity, TestAppContext};

use super::*;
use crate::command_center::InboxFilter;

fn banner_session(cx: &mut TestAppContext) -> Entity<DesktopSession> {
    let prompt = make_request(
        "r-banner",
        Some("m1"),
        true,
        10,
        Some(prompt_body(v1::PromptSurface::Banner, vec![])),
    );
    let session = session_with(
        cx,
        vec![make_mission("m1", "proj-a")],
        vec![prompt, make_request("r1", Some("m1"), true, 20, None)],
        vec![make_recovery("rec-1", 2, 5)],
    );
    session.update(cx, |s, cx| {
        s.select_mission("m1".to_owned(), cx);
        s.open_command_center(CommandCenterView::Overview, cx);
    });
    session
}

fn ids(ids: &[&str]) -> Option<BTreeSet<String>> {
    Some(ids.iter().map(|id| (*id).to_owned()).collect())
}

fn banners(s: &DesktopSession) -> (bool, bool) {
    (
        s.shown_prompt_banner().is_some(),
        s.shown_recovery_banner().is_some(),
    )
}

#[gpui::test]
fn a_banner_is_hidden_on_the_page_only_while_its_card_is_built(cx: &mut TestAppContext) {
    let session = banner_session(cx);
    session.update(cx, |s, cx| {
        assert_eq!(banners(s), (false, false), "no frame yet, no flash");

        s.set_drawn_requests(ids(&["r-banner", "r1", "rec-1"]), cx);
        assert_eq!(banners(s), (false, false));
        s.set_drawn_requests(ids(&["r1"]), cx);
        assert_eq!(banners(s), (true, true));
        s.set_drawn_requests(ids(&["elsewhere", "rec-1"]), cx);
        assert_eq!(s.listed_requests(), ids(&["rec-1"]).unwrap_or_default());

        s.set_drawn_requests(None, cx);
        assert_eq!(banners(s), (false, false));
    });
}

#[gpui::test]
fn a_report_counts_only_for_the_view_and_filters_it_was_made_with(cx: &mut TestAppContext) {
    let session = banner_session(cx);
    session.update(cx, |s, cx| {
        s.set_drawn_requests(ids(&[]), cx);
        assert_eq!(banners(s), (true, true));

        s.center.view = CommandCenterView::NeedsYou;
        assert_eq!(s.drawn_requests(), None);
        assert_eq!(banners(s), (true, true), "nobody knows yet what is built");

        s.set_drawn_requests(ids(&[]), cx);
        s.set_inbox_filter(InboxFilter::Blocking, cx);
        assert_eq!(s.drawn_requests(), None);
        s.set_drawn_requests(ids(&[]), cx);
        s.center.project = Some("proj-a".to_owned());
        assert_eq!(s.drawn_requests(), None);
    });
}

#[gpui::test]
fn the_drawer_lists_its_rows_whatever_the_page_built(cx: &mut TestAppContext) {
    let session = banner_session(cx);
    session.update(cx, |s, cx| {
        s.set_drawn_requests(ids(&[]), cx);
        s.center.drawer_open = true;
        assert!(s.request_is_listed("r-banner"));
    });
}

#[gpui::test]
fn a_report_wakes_the_window_only_if_a_banner_changes(cx: &mut TestAppContext) {
    let session = banner_session(cx);
    cx.run_until_parked();
    let woken = std::rc::Rc::new(std::cell::Cell::new(0));
    let count = woken.clone();
    let _observer = cx.update(|cx| cx.observe(&session, move |_, _| count.set(count.get() + 1)));
    let mut report = |built: &[&str]| {
        session.update(cx, |s, cx| s.set_drawn_requests(ids(built), cx));
        cx.run_until_parked();
        woken.get()
    };
    assert_eq!(report(&["r-banner", "r1", "rec-1"]), 0, "as the page opens");
    assert_eq!(report(&["r-banner", "rec-1"]), 0);
    assert_eq!(report(&["rec-1"]), 1);
    assert_eq!(report(&["rec-1", "r1"]), 1);
    assert_eq!(report(&[]), 2);
}
