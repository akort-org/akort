use gpui::TestAppContext;

use super::*;
use crate::command_center::InboxFilter;

#[gpui::test]
fn banner_prompt_hidden_by_inbox_filter_is_not_listed_so_banner_stays(cx: &mut TestAppContext) {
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
        vec![prompt],
        vec![make_recovery("rec-1", 2, 5)],
    );

    session.update(cx, |s, cx| {
        s.select_mission("m1".to_owned(), cx);
        s.open_command_center(CommandCenterView::NeedsYou, cx);
        s.center.project = None;

        // Under CI filter, the banner prompt has no card so it is not listed and its banner stays.
        s.set_inbox_filter(InboxFilter::Ci, cx);
        assert!(!s.request_is_listed("r-banner"));
        assert!(s.active_action_prompt_banner().is_some());
        // Paused leads under NeedsScope::All stay listed regardless of the request filter.
        assert!(s.request_is_listed("rec-1"));

        // Under a fitting filter (Blocking or All), the prompt is listed.
        s.set_inbox_filter(InboxFilter::Blocking, cx);
        assert!(s.request_is_listed("r-banner"));

        s.set_inbox_filter(InboxFilter::All, cx);
        assert!(s.request_is_listed("r-banner"));
    });
}
