//! Provider permission cards offer a third session-scope button that sends `ALLOW_SCOPE`.

use std::sync::Arc;

use crate::home_support::*;
use akort_client::shadow::atlas::REQUEST_SNAPSHOTS;
use akort_client::v1;
use akort_client::v1::request_answer::Answer;
use akort_gpui::session::{DesktopSession, PanelTab};
use gpui::{Entity, TestAppContext, VisualTestContext};

fn set_provider_request_ref(
    session: &Entity<DesktopSession>,
    vcx: &mut VisualTestContext,
    value: Option<&str>,
) {
    session.update(vcx, |s, cx| {
        let snapshot = Arc::make_mut(&mut s.snapshot);
        let requests = Arc::make_mut(&mut snapshot.requests);
        let req = requests
            .get_mut(REQUEST_SNAPSHOTS)
            .expect("seeded approval");
        let Some(v1::owner_request::Body::Approval(body)) = &mut req.body else {
            panic!("approval body");
        };
        body.provider_request_ref = value.map(str::to_owned);
        cx.notify();
    });
    vcx.run_until_parked();
}

#[gpui::test]
fn provider_permission_card_shows_allow_scope_button_only_with_ref_and_sends_allow_scope(
    cx: &mut TestAppContext,
) {
    let (session, mut vcx) = open_home(cx, true, |_| {});
    session.update(&mut vcx, |s, cx| s.set_tab(PanelTab::NeedsYou, cx));
    vcx.run_until_parked();

    let card = leak(format!("inbox-card-{REQUEST_SNAPSHOTS}"));
    let allow_scope = leak(format!("approval-allow-scope-{REQUEST_SNAPSHOTS}"));
    assert!(vcx.debug_bounds(card).is_some(), "approval card on screen");
    assert!(
        vcx.debug_bounds(allow_scope).is_none(),
        "no third button without provider_request_ref"
    );

    set_provider_request_ref(&session, &mut vcx, Some(""));
    assert!(
        vcx.debug_bounds(allow_scope).is_none(),
        "no third button with empty provider_request_ref"
    );

    set_provider_request_ref(&session, &mut vcx, Some("ask-1"));
    assert!(
        vcx.debug_bounds(allow_scope).is_some(),
        "third button appears with provider_request_ref"
    );

    click(&mut vcx, allow_scope);
    settle(&session, &mut vcx, |s| {
        s.store
            .snapshot()
            .requests
            .get(REQUEST_SNAPSHOTS)
            .and_then(|r| r.resolution.as_ref())
            .is_some()
    });
    let answer = session.read_with(&vcx, |s, _| {
        s.store.snapshot().requests[REQUEST_SNAPSHOTS]
            .resolution
            .clone()
            .expect("answered")
            .answer
    });
    assert_eq!(
        answer.and_then(|a| a.answer),
        Some(Answer::Approval(v1::ApprovalDecision::AllowScope as i32))
    );
}
