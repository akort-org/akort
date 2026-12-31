//! The page keeps its list of events until something it was made from changes.

use std::collections::HashSet;
use std::sync::Arc;

use gpui::TestAppContext;

use super::*;
use crate::v1;
use akort_ui_session::command_center::Jump;
use akort_ui_session::test_support::test_session;

fn failed_run() -> (String, v1::ActivityEvent) {
    let id = format!("{:020}-{:032x}", 1, 1);
    let reference = |kind: &str, id: &str| v1::Ref {
        kind: kind.to_owned(),
        id: id.to_owned(),
        ..Default::default()
    };
    let row = v1::ActivityEvent {
        r#ref: Some(reference("activity", &id)),
        kind: Some(v1::ActivityKind::ScheduledRunFailed as i32),
        severity: Some(v1::ActivitySeverity::Error as i32),
        subject: Some(reference("schedule_run", "nightly#1")),
        count: 1,
        ..Default::default()
    };
    (id, row)
}

#[gpui::test]
fn the_kept_list_notices_a_link_that_goes_and_comes_back(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    session.update(cx, |s, cx| {
        s.detach_store_feed();
        s.publish_edit_for_test(
            |next| Arc::make_mut(&mut next.activity).rows = [failed_run()].into(),
            cx,
        );
        let mut page = RecentState::default();
        let link = Jump::Schedule("nightly".to_owned());
        let first = page.view(s);
        assert_eq!(first.items[0].jump.as_ref(), Some(&link));
        assert!(Rc::ptr_eq(&first, &page.view(s)), "nothing has changed");

        s.center.gone_targets = Arc::new(HashSet::from([link.clone()]));
        let gone = page.view(s);
        assert!(!Rc::ptr_eq(&first, &gone));
        assert_eq!(gone.items[0].jump, None);
        s.center.gone_targets = Arc::default();
        assert_eq!(page.view(s).items[0].jump.as_ref(), Some(&link));
    });
}

#[gpui::test]
fn the_kept_list_reuses_entries_for_a_selected_project_and_rebuilds_on_change(
    cx: &mut TestAppContext,
) {
    let session = test_session(cx, false);
    session.update(cx, |s, cx| {
        s.detach_store_feed();
        s.publish_edit_for_test(
            |next| Arc::make_mut(&mut next.activity).rows = [failed_run()].into(),
            cx,
        );
        s.center.project = Some("proj-alpha".to_owned());
        let mut page = RecentState::default();
        let first = page.view(s);
        assert!(Rc::ptr_eq(&first, &page.view(s)));

        s.center.project = Some("proj-beta".to_owned());
        let switched = page.view(s);
        assert!(!Rc::ptr_eq(&first, &switched));
        assert!(Rc::ptr_eq(&switched, &page.view(s)));

        page.set_filter(RecentFilter::Failures);
        assert!(!Rc::ptr_eq(&switched, &page.view(s)));
    });
}
