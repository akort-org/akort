//! Request cards of the page under banners and toasts.

use std::sync::Arc;

use akort_client::shadow::atlas::PROJECT_BEACON;
use akort_client::v1;
use akort_gpui::layout::compute_layout;
use gpui::{Bounds, Pixels, TestAppContext, point, px};

use super::super::sync::put_two_projects;
use super::super::{Center, prompt};

const CARDS: [&str; 2] = ["b1", "b2"];

/// The part of `card` that lies in `list` and under none of `covers`, by a grid of points.
fn open_share(card: Bounds<Pixels>, list: Bounds<Pixels>, covers: &[Bounds<Pixels>]) -> f32 {
    let steps = 60;
    let mut open = 0;
    for column in 0..steps {
        for line in 0..steps {
            let along = |step: i32| (step as f32 + 0.5) / steps as f32;
            let place = card.origin
                + point(
                    card.size.width * along(column),
                    card.size.height * along(line),
                );
            let is_open = list.contains(&place) && !covers.iter().any(|c| c.contains(&place));
            open += i32::from(is_open);
        }
    }
    open as f32 / (steps * steps) as f32
}

/// Two Beacon questions as the cards of a narrow Overview, in a window nobody has looked at yet.
fn open_narrow(height: f32, cx: &mut TestAppContext) -> Center {
    let mut app = Center::open_active(cx);
    app.edit(put_two_projects);
    app.vcx.deactivate_window();
    app.resize(400.0, height);
    app.open_page();
    app.click(&format!("home-filter-{PROJECT_BEACON}"));
    app
}

fn seen(app: &Center) -> Vec<String> {
    app.read(|s| s.center.exposed.requests.iter().cloned().collect())
}

/// A card ends below its Review button; both cards are equally high.
fn card(app: &mut Center, id: &str) -> Bounds<Pixels> {
    let pitch = app.bounds("home-review-b2").top() - app.bounds("home-review-b1").top();
    let button = app.bounds(&format!("home-review-{id}"));
    let (gap, padding) = (px(12.0), px(16.0));
    let bottom = button.bottom() + padding;
    let left = button
        .left()
        .min(app.bounds(&format!("home-answer-{id}")).left())
        - padding;
    Bounds::from_corners(point(left, bottom - pitch + gap), point(px(384.0), bottom))
}

fn assert_only_the_open_one_is_seen(
    app: &mut Center,
    height: f32,
    covers: &[Bounds<Pixels>],
    expected: &str,
) {
    let layout = compute_layout(400.0, height, false, false);
    let list = Bounds::from_corners(
        point(px(0.0), px(layout.chrome.bottom())),
        point(px(400.0), px(layout.status.y)),
    );
    let shares = CARDS.map(|id| (id, open_share(card(app, id), list, covers)));
    let is_clear_cut = |share: f32| !(0.42..0.58).contains(&share);
    assert!(shares.iter().all(|(_, s)| is_clear_cut(*s)), "{shares:?}");
    let open: Vec<_> = shares.iter().filter(|(_, share)| *share > 0.5).collect();
    let open: Vec<_> = open.into_iter().map(|(id, _)| *id).collect();
    assert_eq!(open, [expected], "the other is hidden: {shares:?}");
    assert_eq!(seen(app), open, "{shares:?}");
}

#[gpui::test]
fn a_card_under_toasts_is_seen_once_they_leave(cx: &mut TestAppContext) {
    // The stack of toasts reaches just over the second card.
    let mut app = open_narrow(840.0, cx);
    let mut toasts = Vec::new();
    app.act(|s, cx| {
        toasts.extend((0..5).map(|n| s.push_info_toast(format!("Saved {n}"), None, cx)));
    });
    let covers: Vec<_> = toasts
        .iter()
        .map(|toast| app.bounds(&format!("toast-card-{toast}")))
        .collect();
    app.set_active();
    assert_only_the_open_one_is_seen(&mut app, 840.0, &covers, "b1");
    app.act(|s, cx| {
        for toast in toasts {
            s.dismiss_toast(toast, cx);
        }
    });
    assert_eq!(seen(&app), CARDS);
}

#[gpui::test]
fn a_card_under_a_banner_is_seen_once_it_leaves(cx: &mut TestAppContext) {
    let mut app = open_narrow(500.0, cx);
    // Its lower edge goes to y = 293, and the second card lies below the banner.
    let edge = app.bounds("home-review-b1").bottom() + px(16.0);
    app.scroll("home-pulse", f32::from(px(293.0) - edge));
    app.edit(|next| {
        // Of the open Atlas thread, so the filter on Beacon leaves it its banner.
        let mut banner = prompt("atlas", v1::PromptSurface::Banner);
        if let Some(v1::owner_request::Body::ActionPrompt(body)) = &mut banner.body {
            body.body = "Something needs an answer. ".repeat(12);
        }
        Arc::make_mut(&mut next.requests).insert("atlas".to_owned(), banner);
    });
    let banner = app.bounds("action-prompt-banner");
    app.set_active();
    assert_only_the_open_one_is_seen(&mut app, 500.0, &[banner], "b2");
    app.edit(|next| {
        Arc::make_mut(&mut next.requests).remove("atlas");
    });
    assert_eq!(seen(&app), CARDS);
}
