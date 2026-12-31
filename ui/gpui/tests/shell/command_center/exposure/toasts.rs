//! An error skips its toast only if its own row gets painted on screen, and what toasts and banners cover is not seen.

use akort_client::shadow::atlas::PROJECT_BEACON;
use akort_client::{StoreSnapshot, v1};
use akort_gpui::session::Failure;
use gpui::{Bounds, Pixels, TestAppContext};

use super::super::{Center, prompt, put_running_threads};
use super::{event, event_row, exposed_events, put_event, put_events};
use std::sync::Arc;

const OLD: v1::ActivityKind = v1::ActivityKind::ThreadFinished;

#[gpui::test]
fn an_error_that_lands_on_screen_shows_no_toast(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.edit(|next| put_events(next, 1..4, OLD));
    app.open_drawer();
    app.fail("Send failed");
    let (row, unread) = app.newest_log_row();
    assert!(app.is_painted_in(&row, "cc-drawer-body"));
    assert!(!unread);
    app.pass(1_000);
    assert_eq!(app.toast_titles(), [""; 0]);
}

#[gpui::test]
fn an_error_above_a_list_that_is_scrolled_away_shows_a_toast(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.resize(1512.0, 600.0);
    app.edit(|next| put_events(next, 1..21, OLD));
    app.open_drawer();
    app.scroll("cc-drawer-body", -5_000.0);
    assert!(!app.is_painted_in(&event_row(20), "cc-drawer-body"));
    app.fail("Send failed");
    assert_eq!(app.toast_titles(), ["Send failed"]);
    let (row, unread) = app.newest_log_row();
    assert!(unread && !app.is_painted_in(&row, "cc-drawer-body"));
}

#[gpui::test]
fn an_error_below_twenty_rows_of_a_clock_that_runs_ahead_shows_a_toast(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.edit(|next| {
        let ahead = chrono::Utc::now() + chrono::Duration::hours(6);
        for cursor in 1..21 {
            let mut row = event(cursor, OLD);
            row.occurred_at = Some(akort_proto::utc_to_timestamp(ahead));
            put_event(next, row);
        }
    });
    app.open_drawer();
    assert!(app.is_painted_in(&event_row(20), "cc-drawer-body"));
    app.fail("Send failed");
    assert_eq!(app.toast_titles(), ["Send failed"]);
    let (row, unread) = app.newest_log_row();
    assert!(unread && !app.shows(&row), "it is row 21 of 20");
}

#[gpui::test]
fn an_error_that_the_routes_filter_hides_shows_a_toast(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.edit(|next| put_events(next, 1..4, v1::ActivityKind::RouteRollover));
    app.open_page();
    app.click("cc-seg-recent");
    app.click("home-recent-filter-routes");
    assert!(app.shows(&event_row(3)));
    app.fail("Send failed");
    assert_eq!(app.toast_titles(), ["Send failed"]);
    assert!(app.newest_log_row().1);

    app.click("home-recent-filter-all");
    let (row, unread) = app.newest_log_row();
    assert!(app.shows(&row) && !unread);
    app.fail("Send failed again");
    app.pass(1_000);
    assert!(!app.toast_titles().contains(&"Send failed again".to_owned()));
}

#[gpui::test]
fn an_error_shows_a_toast_while_only_the_heading_of_recent_is_visible(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.edit(|next| {
        put_running_threads(next, 3);
        put_events(next, 1..4, OLD);
    });
    app.open_drawer();
    let body = app.bounds("cc-drawer-body");
    let first = app.bounds(&event_row(3));
    // Ten pixels of the first row stay inside.
    let cut = f32::from(body.bottom() - first.top()) - 10.0;
    app.resize(1512.0, 960.0 - cut);
    let body = app.bounds("cc-drawer-body");
    assert!(app.bounds("cc-recent-header").bottom() <= body.bottom());
    assert!(!app.is_painted_in(&event_row(3), "cc-drawer-body"));
    app.fail("Send failed");
    assert_eq!(app.toast_titles(), ["Send failed"]);
    assert!(app.newest_log_row().1);
}

#[gpui::test]
fn an_error_shows_a_toast_when_its_section_did_not_exist_before(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.edit(|next| put_running_threads(next, 2));
    app.open_drawer();
    assert!(!app.shows("cc-recent-header"));
    app.fail("Send failed");
    assert_eq!(app.toast_titles(), ["Send failed"]);
}

#[gpui::test]
fn an_error_shows_its_toast_when_the_next_frame_covers_its_row(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.edit(|next| put_events(next, 1..4, OLD));
    app.open_drawer();
    // The list was in the open when the error came, and the dialog is part of the frame after it.
    app.act(|s, cx| {
        s.report_failure(Failure::action("Send failed", None), cx);
        assert!(s.toasts.is_empty(), "it waits for the frame");
        let modal = prompt("modal", v1::PromptSurface::Modal);
        let put = |next: &mut StoreSnapshot| {
            Arc::make_mut(&mut next.requests).insert("modal".to_owned(), modal);
        };
        s.publish_edit_for_test(put, cx);
    });
    assert!(app.shows("action-prompt-modal"));
    assert_eq!(app.toast_titles(), ["Send failed"]);
    let (row, unread) = app.newest_log_row();
    assert!(app.is_painted_in(&row, "cc-drawer-body") && unread);
}

#[gpui::test]
fn an_error_shows_its_toast_when_no_frame_is_painted_within_250_ms(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.edit(|next| put_events(next, 1..4, OLD));
    app.open_drawer();
    assert!(!exposed_events(&app).is_empty(), "a frame showed the list");
    // A closed window paints no more, and its last frame showed the list.
    app.vcx.update(|window, _| window.remove_window());
    // Nothing is drawn any more, so the session alone can tell.
    let toasts = |app: &Center| app.read(|s| s.toasts.len());
    app.fail("Send failed");
    let executor = app.vcx.executor();
    executor.advance_clock(std::time::Duration::from_millis(249));
    app.vcx.run_until_parked();
    assert_eq!(toasts(&app), 0);
    executor.advance_clock(std::time::Duration::from_millis(1));
    app.vcx.run_until_parked();
    assert_eq!(toasts(&app), 1);
}

/// The drawer over the full width, where toasts lie over its rows.
fn open_narrow(cx: &mut TestAppContext) -> Center {
    let mut app = Center::open_active(cx);
    app.resize(460.0, 700.0);
    app
}

#[gpui::test]
fn a_failure_under_a_toast_is_read_only_when_the_toast_leaves(cx: &mut TestAppContext) {
    let mut app = open_narrow(cx);
    app.act(|s, cx| {
        s.push_info_toast("Saved", None, cx);
    });
    app.edit(|next| put_events(next, 1..15, v1::ActivityKind::AgentFailed));
    app.open_drawer();
    let painted: Vec<u64> = (1..15)
        .filter(|cursor| app.is_painted_in(&event_row(*cursor), "cc-drawer-body"))
        .collect();
    let unread: Vec<u64> = painted
        .iter()
        .copied()
        .filter(|c| !app.is_read(*c))
        .collect();
    assert!(!unread.is_empty(), "the toast hides a row");
    assert!(unread.len() < painted.len(), "the others are in the open");

    app.act(|s, cx| {
        let shown: Vec<u64> = s.toasts.iter().map(|toast| toast.id).collect();
        for toast in shown {
            s.dismiss_toast(toast, cx);
        }
    });
    assert!(painted.iter().all(|cursor| app.is_read(*cursor)));
}

#[gpui::test]
fn a_failure_under_a_banner_is_read_only_with_half_its_area_in_the_open(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    // The fourth prompt keeps its banner over the drawer.
    app.edit(|next| {
        for n in 0..4 {
            let id = format!("p{n}");
            let requests = Arc::make_mut(&mut next.requests);
            requests.insert(id.clone(), prompt(&id, v1::PromptSurface::Banner));
        }
        put_events(next, 1..20, v1::ActivityKind::AgentFailed);
    });
    // Nothing counts as seen before the list stands where it is measured.
    app.vcx.deactivate_window();
    app.open_drawer();
    app.scroll("cc-drawer-body", -5_000.0);
    assert!((1..20).all(|cursor| !app.is_read(cursor)));
    app.set_active();
    let banner = app.bounds("action-prompt-banner");
    let hidden = hidden_rows(&mut app, 1..20, "cc-drawer-body", banner);
    assert!(hidden > 0, "the banner hides a row");
}

/// Unread failures in the Recent column of Overview, the page filtered to Beacon, all of them seen but the newest.
fn open_page_and_cover(cx: &mut TestAppContext, cover: impl FnOnce(&mut Center)) -> Center {
    let mut app = Center::open_active(cx);
    app.resize(1512.0, 700.0);
    app.open_page();
    app.click(&format!("home-filter-{PROJECT_BEACON}"));
    app.edit(|next| put_beacon_failures(next, 1..12));
    assert!(app.shows("home-recent-column"));
    cover(&mut app);
    app
}

fn put_beacon_failures(next: &mut StoreSnapshot, cursors: std::ops::Range<u64>) {
    for cursor in cursors {
        let row = v1::ActivityEvent {
            project_id: Some(PROJECT_BEACON.to_owned()),
            ..event(cursor, v1::ActivityKind::AgentFailed)
        };
        put_event(next, row);
    }
}

#[gpui::test]
fn a_failure_that_arrives_under_a_banner_of_the_page_is_read_once_it_is_free(
    cx: &mut TestAppContext,
) {
    // Of the open Atlas thread, so the filter on Beacon leaves it its banner.
    let mut app = open_page_and_cover(cx, |app| {
        app.edit(|next| {
            let banner = prompt("atlas", v1::PromptSurface::Banner);
            Arc::make_mut(&mut next.requests).insert("atlas".to_owned(), banner);
        });
    });
    assert!(app.shows("action-prompt-banner"));
    app.edit(|next| put_beacon_failures(next, 12..13));
    let (row, banner) = (
        app.bounds(&event_row(12)),
        app.bounds("action-prompt-banner"),
    );
    assert!(row.intersects(&banner), "{row:?} {banner:?}");
    assert!(!app.is_read(12));
    app.edit(|next| Arc::make_mut(&mut next.requests).clear());
    assert!(!app.shows("action-prompt-banner"));
    assert!(app.is_read(12), "it is free again");
}

#[gpui::test]
fn a_failure_stays_unread_while_a_banner_grows_over_it(cx: &mut TestAppContext) {
    let mut app = open_page_and_cover(cx, |_| {});
    let with_body = |app: &mut Center, lines: usize| {
        app.edit(|next| {
            let mut banner = prompt("atlas", v1::PromptSurface::Banner);
            if let Some(v1::owner_request::Body::ActionPrompt(body)) = &mut banner.body {
                body.body = "Something needs an answer.\n".repeat(lines);
            }
            Arc::make_mut(&mut next.requests).insert("atlas".to_owned(), banner);
        });
        app.bounds("action-prompt-banner")
    };
    let small = with_body(&mut app, 1);
    // Inactive, so that no failure is read before the banner has grown.
    app.vcx.deactivate_window();
    app.edit(|next| put_beacon_failures(next, 12..20));
    let large = with_body(&mut app, 5);
    let between = (12..20).find(|cursor| {
        let row = app.bounds(&event_row(*cursor));
        row.center().y > small.bottom() && row.center().y < large.bottom()
    });
    let covered = between.unwrap_or_else(|| {
        let rows: Vec<_> = (12..20).map(|c| app.bounds(&event_row(c))).collect();
        panic!("{small:?} grew to {large:?} over {rows:?}")
    });
    app.set_active();
    assert!(!app.is_read(covered), "{small:?} grew to {large:?}");
    with_body(&mut app, 1);
    assert!(app.is_read(covered), "the banner is small again");
}

#[gpui::test]
fn a_failure_is_read_when_the_banner_over_it_moves_away(cx: &mut TestAppContext) {
    let mut app = open_page_and_cover(cx, |app| {
        app.edit(|next| {
            let banner = prompt("atlas", v1::PromptSurface::Banner);
            Arc::make_mut(&mut next.requests).insert("atlas".to_owned(), banner);
        });
    });
    let above = app.bounds("action-prompt-banner");
    app.vcx.deactivate_window();
    app.edit(|next| put_beacon_failures(next, 12..20));
    // A recovery banner above pushes this one down.
    let batch = v1::RecoveryBatch {
        recovery_id: "batch".to_owned(),
        total_leads: 1,
        unresolved_count: 1,
        ..Default::default()
    };
    app.edit(|next| {
        Arc::make_mut(&mut next.recovery_batches).insert("batch".to_owned(), batch);
    });
    let below = app.bounds("action-prompt-banner");
    assert!(below.top() > above.top());
    let covered = (12..20).find(|cursor| {
        let row = app.bounds(&event_row(*cursor));
        row.top() >= above.bottom() && row.center().y < below.bottom()
    });
    let covered = covered.expect("a row only the lower place covers");
    app.set_active();
    assert!(!app.is_read(covered), "under {below:?}");
    app.edit(|next| Arc::make_mut(&mut next.recovery_batches).clear());
    assert_eq!(app.bounds("action-prompt-banner"), above);
    assert!(app.is_read(covered));
}

#[gpui::test]
fn a_failure_under_a_toast_of_the_page_is_read_once_the_toast_leaves(cx: &mut TestAppContext) {
    let mut toast = 0;
    let mut app = open_page_and_cover(cx, |app| {
        app.act(|s, cx| toast = s.push_info_toast("Saved", None, cx));
    });
    let place = app.bounds(&format!("toast-card-{toast}"));
    // A window lost its focus, and more failures arrive until one lies under the toast.
    app.vcx.deactivate_window();
    app.edit(|next| put_beacon_failures(next, 12..24));
    let covered = (12..24).find(|cursor| {
        let selector = event_row(*cursor);
        app.shows(&selector) && place.contains(&app.bounds(&selector).center())
    });
    let covered = covered.expect("a row under the toast");
    app.set_active();
    assert!(!app.is_read(covered));
    app.act(|s, cx| s.dismiss_toast(toast, cx));
    assert!(app.is_read(covered));
}

/// Checks each painted row: it is read exactly if half of its area is in the open. Returns how many were not.
fn hidden_rows(
    app: &mut Center,
    cursors: std::ops::Range<u64>,
    list: &str,
    cover: Bounds<Pixels>,
) -> usize {
    let area =
        |b: Bounds<Pixels>| f32::from(b.size.width).max(0.0) * f32::from(b.size.height).max(0.0);
    let list_area = app.bounds(list);
    let mut hidden = 0;
    for cursor in cursors {
        let selector = event_row(cursor);
        if !app.is_painted_in(&selector, list) {
            continue;
        }
        let row = app.bounds(&selector);
        let seen = row.intersect(&list_area);
        let open = area(seen) - area(seen.intersect(&cover));
        let is_open = open * 2.0 >= area(row);
        assert_eq!(
            app.is_read(cursor),
            is_open,
            "row {cursor}: {row:?} under {cover:?}"
        );
        hidden += usize::from(!is_open);
    }
    hidden
}

#[gpui::test]
fn a_failure_under_a_toast_over_the_pages_recent_column_stays_unread(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.resize(1512.0, 700.0);
    let mut toast = 0;
    app.act(|s, cx| toast = s.push_info_toast("Saved", None, cx));
    app.edit(|next| put_events(next, 1..20, v1::ActivityKind::AgentFailed));
    app.open_page();
    assert!(app.shows("home-recent-column"));
    let cover = app.bounds(&format!("toast-card-{toast}"));
    let hidden = hidden_rows(&mut app, 1..20, "home-recent", cover);
    assert!(hidden > 0, "the toast hides a row");
}

#[gpui::test]
fn a_failure_under_a_banner_over_the_pages_recent_column_stays_unread(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.edit(|next| {
        // Of the open Atlas thread, so the filter on Beacon leaves it its banner.
        let requests = Arc::make_mut(&mut next.requests);
        requests.insert(
            "atlas".to_owned(),
            prompt("atlas", v1::PromptSurface::Banner),
        );
        put_beacon_failures(next, 1..20);
    });
    app.vcx.deactivate_window();
    app.open_page();
    app.click(&format!("home-filter-{PROJECT_BEACON}"));
    let cover = app.bounds("action-prompt-banner");
    app.set_active();
    let hidden = hidden_rows(&mut app, 1..20, "home-recent", cover);
    assert!(hidden > 0, "the banner hides a row");
}
