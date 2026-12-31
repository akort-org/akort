//! A region that misses a change keeps its old picture, so each drawn frame is compared with a full redraw.

mod drawer_entrance;
mod drawer_layers;
mod drawer_repaints;
mod during_draw;
mod header_status;
mod inbox_reveal;
mod inbox_sight;
mod lightbox_focus;
mod rail;
mod routes;
mod signals;

use std::sync::Arc;

use akort_client::StoreSnapshot;
use gpui::{Quad, TestAppContext, px, size};

use super::frame::header_rect;
use super::{Part, layout_for};
use crate::v1;
use crate::views::command_center::drawer::drawer_rect;
use crate::window_tests::scale::ScaleApp;
use akort_ui_chat::agent_chat::overlays::MediaPreviewItem;
use akort_ui_kit::layout::{LayoutRects, Rect};
use akort_ui_session::test_support::scale::Scale;

pub(super) fn open(cx: &mut TestAppContext) -> ScaleApp {
    let scale = Scale {
        visible_rows: 20,
        other_rows: 20,
        agents: 10,
        threads: 4,
        projects: 3,
    };
    let mut app = ScaleApp::open(scale, cx);
    app.take_counts();
    app
}

/// Opens the thread menu over whatever the window shows.
pub(super) fn open_pause_menu(app: &mut ScaleApp) {
    let shell_ui = app
        .root
        .read_with(&app.vcx, |root, _| root.shell_ui.clone());
    shell_ui.update(&mut app.vcx, |ui, cx| {
        ui.pause_menu_open = true;
        cx.notify();
    });
    app.vcx.run_until_parked();
}

/// Everything the last frame painted that has an edge or a fill; the test text system paints no glyphs.
pub(super) fn picture(app: &mut ScaleApp) -> Vec<Quad> {
    app.vcx.run_until_parked();
    app.vcx.update(|window, _| window.painted_quads())
}

fn text_of(quads: &[Quad]) -> Vec<String> {
    let mut lines: Vec<String> = quads
        .iter()
        .map(|quad| {
            format!(
                "{:?} {:?} {:?} {:?}",
                quad.bounds, quad.background, quad.border_color, quad.border_widths
            )
        })
        .collect();
    lines.sort();
    lines
}

pub(super) fn layout(app: &mut ScaleApp) -> LayoutRects {
    let viewport = app.vcx.update(|window, _| window.viewport_size());
    app.session.read_with(&app.vcx, |session, _| {
        layout_for(
            session,
            f32::from(viewport.width),
            f32::from(viewport.height),
        )
    })
}

fn rect_of(part: Part, layout: &LayoutRects) -> Rect {
    match part {
        Part::Rail => layout.rail.expect("the rail is open"),
        Part::Header => header_rect(layout),
        Part::Chat => layout.coordinator,
        Part::Panel => layout.panel,
        Part::Status => layout.status,
        Part::Center => drawer_rect(layout),
        Part::Drawer | Part::Overlays => layout.window,
    }
}

/// The part of `quads` that `part` painted, judged by where each quad starts.
pub(super) fn painted_in(app: &mut ScaleApp, part: Part, quads: &[Quad]) -> Vec<String> {
    let rect = rect_of(part, &layout(app));
    let scale = app.vcx.update(|window, _| window.scale_factor());
    let inside: Vec<Quad> = quads
        .iter()
        .filter(|quad| {
            let x = quad.bounds.origin.x.as_f32() / scale;
            let y = quad.bounds.origin.y.as_f32() / scale;
            (rect.x..rect.right()).contains(&x) && (rect.y..rect.bottom()).contains(&y)
        })
        .copied()
        .collect();
    text_of(&inside)
}

/// Asserts that a full redraw paints exactly what the window shows now.
pub(super) fn assert_fresh(app: &mut ScaleApp, change: &str) {
    let shown = text_of(&picture(app));
    app.vcx.update(|window, _| window.refresh());
    let redrawn = text_of(&picture(app));
    let only_in = |one: &[String], two: &[String]| -> Vec<String> {
        one.iter().filter(|q| !two.contains(q)).cloned().collect()
    };
    assert!(
        shown == redrawn,
        "stale after: {change}\nshown: {:#?}\nredrawn: {:#?}",
        only_in(&shown, &redrawn),
        only_in(&redrawn, &shown),
    );
}

/// Asserts that `apply` changed what `part` shows, and that no other region was left behind.
pub(super) fn assert_shows(
    app: &mut ScaleApp,
    part: Part,
    change: &str,
    apply: impl FnOnce(&mut ScaleApp),
) {
    let quads = picture(app);
    let before = painted_in(app, part, &quads);
    apply(app);
    let quads = picture(app);
    let after = painted_in(app, part, &quads);
    assert_ne!(before, after, "{part:?} ignored: {change}");
    assert_fresh(app, change);
}

pub(super) fn shot() -> MediaPreviewItem {
    MediaPreviewItem {
        id: "shot".to_owned(),
        title: "shot.png".to_owned(),
        media_type: "image/png".to_owned(),
        width: 800,
        height: 600,
        byte_size: 1024,
        image: None,
    }
}

pub(super) fn add_request(snapshot: &mut StoreSnapshot, id: &str) {
    let request = v1::OwnerRequest {
        r#ref: Some(v1::Ref {
            id: id.to_owned(),
            kind: "requests".to_owned(),
            ..Default::default()
        }),
        body: Some(v1::owner_request::Body::Approval(v1::ApprovalBody {
            summary: "Run the snapshot".to_owned(),
            ..Default::default()
        })),
        ..Default::default()
    };
    Arc::make_mut(&mut snapshot.requests).insert(id.to_owned(), request);
}

pub(super) fn add_queue_item(snapshot: &mut StoreSnapshot, id: &str, thread_id: String) {
    let item = v1::QueueItem {
        r#ref: Some(v1::Ref {
            id: id.to_owned(),
            ..Default::default()
        }),
        thread_id,
        text_preview: "Then run the tests".to_owned(),
        ..Default::default()
    };
    Arc::make_mut(&mut snapshot.queue).insert(id.to_owned(), item);
}

pub(super) fn offer_update(snapshot: &mut StoreSnapshot) {
    snapshot.update_status = Some(Arc::new(v1::UpdateStatus {
        phase: Some(v1::UpdatePhase::Available as i32),
        ..Default::default()
    }));
}

pub(super) fn add_recovery(snapshot: &mut StoreSnapshot, id: &str) {
    let batch = v1::RecoveryBatch {
        recovery_id: id.to_owned(),
        unresolved_count: 2,
        total_leads: 2,
        ..Default::default()
    };
    Arc::make_mut(&mut snapshot.recovery_batches).insert(id.to_owned(), batch);
}

pub(super) fn set_agent_state(snapshot: &mut StoreSnapshot, id: &str, state: v1::AgentState) {
    let agent = Arc::make_mut(&mut snapshot.agents)
        .get_mut(id)
        .expect("the agent exists");
    agent.state = Some(state as i32);
}

pub(super) fn resize(app: &mut ScaleApp, width: f32, height: f32) {
    app.vcx.simulate_resize(size(px(width), px(height)));
    app.vcx.run_until_parked();
}
