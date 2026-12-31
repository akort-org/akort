//! A banner is hidden while its row is drawn, and ends only after that row was on screen.

use std::sync::Arc;

use akort_client::shadow::atlas::PROJECT_BEACON;
use akort_client::{StoreSnapshot, v1};
use akort_gpui::theme;
use gpui::TestAppContext;

use super::super::{Center, prompt};

fn put_banner(next: &mut StoreSnapshot, id: &str) {
    let requests = Arc::make_mut(&mut next.requests);
    requests.insert(id.to_owned(), prompt(id, v1::PromptSurface::Banner));
}

fn banner_button(id: &str) -> String {
    format!("action-prompt-banner-btn-{id}-retry")
}

fn put_batch(next: &mut StoreSnapshot, id: &str, created_at: i64) {
    let batch = v1::RecoveryBatch {
        recovery_id: id.to_owned(),
        revision: 1,
        created_at: chrono::DateTime::from_timestamp(created_at, 0)
            .map(akort_proto::utc_to_timestamp),
        total_leads: 2,
        unresolved_count: 2,
    };
    Arc::make_mut(&mut next.recovery_batches).insert(id.to_owned(), batch);
}

/// The batch whose banner the last frame shows.
fn recovery_banner(app: &mut Center) -> Option<String> {
    let batch = app.read(|s| s.shown_recovery_banner().map(|banner| banner.recovery_id));
    let is_drawn = app.vcx.update(|window, _| {
        let fill = gpui::solid_background(theme::WARN.hsla());
        let width = 560.0 * window.scale_factor();
        let mut quads = window.painted_quads().into_iter();
        quads.any(|q| q.background == fill && q.bounds.size.width.as_f32() == width)
    });
    assert_eq!(is_drawn, batch.is_some(), "{batch:?}");
    batch
}

#[gpui::test]
fn a_prompt_in_fourth_place_keeps_its_banner(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.edit(|next| (0..4).for_each(|n| put_banner(next, &format!("p{n}"))));
    app.open_drawer();
    assert!((0..3).all(|n| app.shows(&format!("cc-req-p{n}"))));
    assert!(!app.shows("cc-req-p3"));
    assert!(app.shows(&banner_button("p3")));
}

#[gpui::test]
fn a_prompt_outside_the_project_filter_keeps_its_banner(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.edit(|next| put_banner(next, "atlas"));
    app.vcx.deactivate_window();
    app.open_page();
    assert!(
        !app.shows("action-prompt-banner"),
        "its card is on the page"
    );
    app.click(&format!("home-filter-{PROJECT_BEACON}"));
    assert!(app.shows(&banner_button("atlas")));
    app.click("home-filter-all");
    assert!(!app.shows("action-prompt-banner"));
}

#[gpui::test]
fn a_banner_whose_row_was_on_screen_does_not_return(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.edit(|next| put_banner(next, "one"));
    assert!(app.shows(&banner_button("one")));
    app.open_drawer();
    assert!(app.is_painted_in("cc-req-one", "cc-drawer-body"));
    assert!(!app.shows("action-prompt-banner"));
    app.press("escape");
    assert!(!app.drawer_open() && !app.shows("action-prompt-banner"));
    assert!(app.shows("cc-trigger-needs"), "the request is still open");
}

#[gpui::test]
fn a_banner_returns_when_the_drawer_closes_before_its_row_was_seen(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.edit(|next| put_banner(next, "one"));
    assert!(app.shows(&banner_button("one")));
    app.vcx.deactivate_window();
    app.open_drawer();
    assert!(!app.shows("action-prompt-banner"));
    app.press("escape");
    assert!(app.shows(&banner_button("one")));
}

#[gpui::test]
fn a_recovery_batch_seen_in_the_drawer_does_not_hide_the_next(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.edit(|next| put_batch(next, "first", super::BASE_S));
    assert_eq!(recovery_banner(&mut app).as_deref(), Some("first"));
    app.open_drawer();
    assert!(app.is_painted_in("cc-recovery-first", "cc-drawer-body"));
    app.press("escape");
    assert_eq!(recovery_banner(&mut app), None);
    app.edit(|next| put_batch(next, "second", super::BASE_S + 60));
    assert_eq!(recovery_banner(&mut app).as_deref(), Some("second"));
}
