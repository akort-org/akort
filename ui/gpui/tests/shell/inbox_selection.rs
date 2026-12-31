//! The inbox confirms the request the user selected, whatever happens to the list around it.

use std::sync::Arc;

use crate::home_support::*;
use akort_client::shadow::atlas::AGENT_CLIENT;
use akort_client::v1;
use akort_gpui::session::{DesktopSession, PanelTab};
use akort_gpui::views::needs_you::focused_request_id;
use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext, point, px, size};

fn request(id: &str, seconds: i64) -> v1::OwnerRequest {
    let mut request = v1::OwnerRequest {
        r#ref: Some(v1::Ref {
            kind: "requests".to_owned(),
            id: id.to_owned(),
            revision: 1,
            environment_id: "env-home-test".to_owned(),
        }),
        source_id: AGENT_CLIENT.to_owned(),
        created_at: Some(Default::default()),
        body: Some(v1::owner_request::Body::Approval(v1::ApprovalBody {
            summary: format!("Run {id}"),
            ..Default::default()
        })),
        ..Default::default()
    };
    if let Some(created_at) = request.created_at.as_mut() {
        created_at.seconds = seconds;
    }
    request
}

fn set_requests(session: &Entity<DesktopSession>, vcx: &mut VisualTestContext, ids: &[&str]) {
    session.update(vcx, |s, cx| {
        let rows = ids.iter().map(|id| {
            let seconds = i64::from(id.as_bytes()[0]);
            ((*id).to_owned(), request(id, seconds))
        });
        Arc::make_mut(&mut s.snapshot).requests = Arc::new(rows.collect());
        cx.notify();
    });
    vcx.run_until_parked();
}

fn open_inbox(cx: &mut TestAppContext) -> (Entity<DesktopSession>, VisualTestContext) {
    let (session, mut vcx) = open_home(cx, true, |_| {});
    set_requests(&session, &mut vcx, &["a", "b", "c"]);
    session.update(&mut vcx, |s, cx| s.set_tab(PanelTab::NeedsYou, cx));
    vcx.run_until_parked();
    (session, vcx)
}

/// Clicks the quiet corner of a card, away from its buttons.
fn click_card(vcx: &mut VisualTestContext, id: &str) {
    let card = vcx
        .debug_bounds(leak(format!("inbox-card-{id}")))
        .expect("card on screen");
    vcx.simulate_click(
        point(card.left() + px(6.0), card.top() + px(6.0)),
        Modifiers::default(),
    );
    vcx.run_until_parked();
}

fn selected(vcx: &mut VisualTestContext) -> Option<String> {
    vcx.update(|window, cx| focused_request_id(window, cx))
}

/// Presses the confirm chord and counts what reached the backend, refusals included.
fn confirm(session: &Entity<DesktopSession>, vcx: &mut VisualTestContext) -> usize {
    let before = session.read_with(vcx, |s, _| s.store.snapshot().receipts.len());
    session.update(vcx, |s, _| s.clear_last_error());
    vcx.simulate_keystrokes("ctrl-enter");
    let rt = session.read_with(vcx, |s, _| s.rt.clone());
    for _ in 0..20 {
        rt.block_on(async {
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
        });
        vcx.run_until_parked();
    }
    session.read_with(vcx, |s, _| {
        let receipts = s.store.snapshot().receipts.len() - before;
        receipts.max(usize::from(s.last_error.is_some()))
    })
}

#[gpui::test]
fn the_selection_follows_its_request_when_others_come_and_go(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_inbox(cx);
    click_card(&mut vcx, "b");
    assert_eq!(selected(&mut vcx).as_deref(), Some("b"));
    set_requests(&session, &mut vcx, &["b", "c"]);
    assert_eq!(selected(&mut vcx).as_deref(), Some("b"));
    set_requests(&session, &mut vcx, &["0", "a", "b", "c"]);
    assert_eq!(selected(&mut vcx).as_deref(), Some("b"));
    vcx.simulate_keystrokes("j");
    assert_eq!(selected(&mut vcx).as_deref(), Some("c"));
    vcx.simulate_keystrokes("k k");
    assert_eq!(selected(&mut vcx).as_deref(), Some("a"));
}

#[gpui::test]
fn nothing_is_confirmed_after_the_selected_request_disappears(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_inbox(cx);
    click_card(&mut vcx, "b");
    set_requests(&session, &mut vcx, &["a", "c"]);
    assert_eq!(selected(&mut vcx), None);

    set_requests(&session, &mut vcx, &["a", "b", "c"]);
    assert_eq!(
        selected(&mut vcx),
        None,
        "a returning request is not picked"
    );
    assert_eq!(confirm(&session, &mut vcx), 0);
    assert_eq!(
        selected(&mut vcx).as_deref(),
        Some("c"),
        "the chord chose the highlighted neighbour"
    );

    vcx.simulate_keystrokes("k");
    assert_eq!(selected(&mut vcx).as_deref(), Some("b"));
    assert_ne!(confirm(&session, &mut vcx), 0);
}

#[gpui::test]
fn a_change_between_two_frames_confirms_nothing(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_inbox(cx);
    click_card(&mut vcx, "a");
    session.update(&mut vcx, |s, _| {
        let snapshot = Arc::make_mut(&mut s.snapshot);
        Arc::make_mut(&mut snapshot.requests).remove("a");
    });
    assert_eq!(confirm(&session, &mut vcx), 0);
}

#[gpui::test]
fn stepping_scrolls_the_selected_card_into_view(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_inbox(cx);
    vcx.simulate_resize(size(px(1440.0), px(500.0)));
    set_requests(&session, &mut vcx, &["a", "b", "c", "d", "e", "f", "g"]);
    click_card(&mut vcx, "a");
    vcx.simulate_keystrokes("j j j j j j");
    vcx.run_until_parked();
    assert_eq!(selected(&mut vcx).as_deref(), Some("g"));
    let card = vcx.debug_bounds("inbox-card-g").expect("card laid out");
    assert!(card.bottom() <= px(500.0), "{card:?}");
    assert!(card.top() > px(0.0), "{card:?}");
}
