use std::sync::Arc;

use super::*;
use akort_ui_kit::theme;
use gpui::{
    AppContext as _, Context, IntoElement, ParentElement as _, Styled as _, TestAppContext, div,
    px, size,
};

fn item(id: &str, width: u32, height: u32) -> MediaPreviewItem {
    MediaPreviewItem {
        id: id.to_owned(),
        title: format!("{id}.png"),
        media_type: "image/png".to_owned(),
        width,
        height,
        byte_size: 1234,
        image: None,
    }
}

#[test]
fn lightbox_zoom_pan_and_drag_are_bounded_and_nan_safe() {
    let mut lightbox = LightboxState::new(item("a", 400, 300));
    assert_eq!(lightbox.zoom_percent(), 100);
    assert_eq!(LightboxState::clamp_zoom(f32::NAN), LIGHTBOX_DEFAULT_ZOOM);
    assert_eq!(LightboxState::clamp_zoom(-5.0), LIGHTBOX_MIN_ZOOM);
    assert_eq!(LightboxState::clamp_zoom(100.0), LIGHTBOX_MAX_ZOOM);

    lightbox.zoom_in();
    assert!(lightbox.zoom > 1.0);
    lightbox.zoom_out();
    lightbox.zoom_out();
    assert!(lightbox.zoom < 1.0);
    lightbox.set_zoom(100.0);
    assert_eq!(lightbox.zoom, LIGHTBOX_MAX_ZOOM);
    assert_eq!(lightbox.zoom_percent(), 800);
    lightbox.set_zoom(f32::NAN);
    assert_eq!(lightbox.zoom, LIGHTBOX_DEFAULT_ZOOM);

    lightbox.zoom_by_wheel(120.0);
    let zoomed = lightbox.zoom;
    assert!(zoomed > 1.0);
    lightbox.zoom_by_wheel(f32::NAN);
    assert_eq!(lightbox.zoom, zoomed);
    lightbox.zoom_by_wheel(0.0);
    assert_eq!(lightbox.zoom, zoomed);

    lightbox.pan_by(10_000.0, -10_000.0);
    assert!(lightbox.pan_x.is_finite() && lightbox.pan_y.is_finite());
    let (max_x, max_y) = lightbox.pan_bounds();
    assert!(lightbox.pan_x.abs() <= max_x && lightbox.pan_y.abs() <= max_y);

    lightbox.reset();
    assert_eq!(
        (lightbox.zoom, lightbox.pan_x, lightbox.pan_y),
        (1.0, 0.0, 0.0)
    );
    assert_eq!(lightbox.pan_bounds(), (0.0, 0.0));

    lightbox.set_zoom(2.0);
    lightbox.begin_drag(100.0, 100.0);
    lightbox.drag_to(110.0, 90.0);
    assert_eq!((lightbox.pan_x, lightbox.pan_y), (10.0, -10.0));
    lightbox.drag_to(f32::NAN, 0.0);
    assert_eq!(lightbox.pan_x, 10.0);
    lightbox.end_drag();
    assert!(!lightbox.dragging);
    lightbox.drag_to(500.0, 500.0);
    assert_eq!(lightbox.pan_x, 10.0);
}

#[test]
fn swipe_diff_split_clamps_nudges_swaps_and_pointer_maps() {
    let mut swipe = SwipeDiffState::new(item("before", 10, 10), item("after", 10, 10));
    assert_eq!(swipe.split, 0.5);
    assert_eq!(SwipeDiffState::clamp_split(f32::NAN), 0.5);
    swipe.set_split(2.0);
    assert_eq!(swipe.split, 1.0);
    swipe.set_split(-1.0);
    assert_eq!(swipe.split, 0.0);
    swipe.set_split(0.5);
    swipe.nudge(0.1);
    assert!((swipe.split - 0.6).abs() < 1e-5);
    swipe.nudge(f32::NAN);
    assert!((swipe.split - 0.6).abs() < 1e-5);
    swipe.split_from_pointer(250.0, 1000.0);
    assert!((swipe.split - 0.25).abs() < 1e-5);
    swipe.split_from_pointer(250.0, 0.0);
    assert!((swipe.split - 0.25).abs() < 1e-5);
    assert_eq!(swipe.split_percent(), 25);

    swipe.swap();
    assert_eq!(swipe.before.id, "after");
    assert_eq!(swipe.after.id, "before");
}

struct OverlayHost {
    session: gpui::Entity<akort_ui_session::session::DesktopSession>,
}

impl gpui::Render for OverlayHost {
    fn render(&mut self, _window: &mut gpui::Window, cx: &mut Context<Self>) -> impl IntoElement {
        let overlay = self.session.update(cx, |_, cx| {
            render_active_media_overlay_for_window(None, 0.0, cx)
        });
        div().relative().size_full().bg(theme::BG).children(overlay)
    }
}

fn open_host(cx: &mut TestAppContext) -> (gpui::Entity<OverlayHost>, gpui::VisualTestContext) {
    use akort_client::shadow::atlas::ENV_LOCAL;
    use akort_client::{AkortStore, BackendMode, DeviceScope, connect};

    use akort_ui_session::session::bootstrap_store;

    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime"),
    );
    let (store, shadow, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let scope = DeviceScope {
            environment_id: ENV_LOCAL.to_owned(),
            principal_id: "owner-test".to_owned(),
            device_id: "desktop-local".to_owned(),
        };
        let store = AkortStore::new(connected.client.clone(), scope);
        let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
        (store, connected.shadow, mission_id)
    });
    let session = cx.new(|cx| {
        akort_ui_session::session::DesktopSession::new(
            rt, store, shadow, "shadow", mission_id, false, cx,
        )
    });
    let (host, vcx) = cx.add_window_view(|_, _| OverlayHost { session });
    let vcx = vcx.clone();
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    vcx.run_until_parked();
    (host, vcx)
}

#[gpui::test]
fn overlay_helpers_render_and_close(cx: &mut TestAppContext) {
    let (_host, mut vcx) = open_host(cx);
    assert!(!vcx.update(|_, cx| is_media_overlay_open_for_window(None, cx)));

    vcx.update(|_, cx| open_lightbox_for_window(None, item("shot", 800, 600), cx));
    assert!(vcx.update(|_, cx| is_media_overlay_open_for_window(None, cx)));
    vcx.run_until_parked();
    let state = vcx.update(|_, cx| {
        let lightbox = cx
            .try_global::<ChatMediaOverlayState>()
            .and_then(|s| s.by_window.get(&None))
            .and_then(|w| w.lightbox.clone())
            .expect("lightbox open");
        (lightbox.zoom, lightbox.item.id.clone())
    });
    assert_eq!(state, (1.0, "shot".to_owned()));

    vcx.update(|_, cx| {
        open_swipe_diff_for_window(None, item("a", 100, 100), item("b", 100, 100), cx)
    });
    vcx.run_until_parked();

    vcx.update(|_, cx| close_media_overlays_for_window(None, cx));
    assert!(!vcx.update(|_, cx| is_media_overlay_open_for_window(None, cx)));
    vcx.run_until_parked();
}
