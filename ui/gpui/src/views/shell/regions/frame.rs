//! Places the parts of the main window; the root and the uncached `compose` share it.

use gpui::{
    AnyElement, CursorStyle, Entity, InteractiveElement, IntoElement, MouseButton, MouseDownEvent,
    ParentElement, StatefulInteractiveElement, Styled, WeakEntity, div, px,
};

use crate::views::home;
use crate::views::overlays::Covers;
use crate::views::shell::{PORTRAIT_DRAWER_W, RootView};
use akort_ui_kit::layout::{LayoutMode, LayoutRects, Rect};
use akort_ui_kit::surface::{local, placed};
use akort_ui_kit::theme;
use akort_ui_session::session::{DesktopSession, ManagementView};

use super::keys::{Page, RootModel};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Part {
    Rail,
    /// The rail over the page, in portrait.
    Drawer,
    Header,
    Chat,
    Panel,
    Status,
    /// The Command Center drawer, over every page.
    Center,
    Overlays,
}

/// The portrait splitter's owner and look.
#[derive(Default)]
pub(crate) struct Splitter {
    pub(crate) root: Option<WeakEntity<RootView>>,
    pub(crate) dragging: bool,
    pub(crate) hovered: bool,
}

/// What reports which rows are on screen; it paints outside the cached parts, so in every frame.
#[derive(Default)]
pub(crate) struct Reporters {
    /// A layer lies over the page; the open Command Center drawer counts.
    pub(crate) page_covered: bool,
    /// Banners and toasts over parts of the window.
    pub(crate) covers: Covers,
    /// The drawer's own reporter, while it is open.
    pub(crate) center: Option<AnyElement>,
    /// Takes an armed button of the drawer back on any press.
    pub(crate) press_watch: Option<AnyElement>,
}

/// Arranges the parts that `model` shows. It runs in every drawn frame, so it reads no row of anything.
pub(crate) fn arrange(
    model: &RootModel,
    layout: &LayoutRects,
    splitter: &Splitter,
    session: &Entity<DesktopSession>,
    reporters: Reporters,
    mut part: impl FnMut(Part) -> AnyElement,
) -> AnyElement {
    let mut root = div()
        .relative()
        .size_full()
        .bg(theme::BG)
        .font_family(theme::FONT_SANS);
    if model.page == Page::Onboarding {
        return root
            .child(placed(layout.window).child(part(Part::Panel)))
            .child(placed(layout.window).child(part(Part::Overlays)))
            .into_any_element();
    }
    root = root.child(placed(header_rect(layout)).child(part(Part::Header)));
    if let Some(rail) = layout.rail {
        let full_rail = Rect::new(rail.x, 0.0, rail.w, layout.window.h);
        root = root.child(placed(full_rail).child(part(Part::Rail)));
    }
    if model.full_page_open() {
        root = root.child(placed(management_area(layout)).child(part(Part::Panel)));
    } else {
        root = root.child(placed(layout.coordinator).child(part(Part::Chat)));
        if layout.panel_visible() {
            root = root.child(placed(layout.panel).child(part(Part::Panel)));
            if layout.mode != LayoutMode::Portrait {
                let edge = Rect::new(layout.panel.x, layout.panel.y, 1.0, layout.panel.h);
                root = root.child(placed(edge).bg(theme::HAIRLINE));
            }
        }
        if let (Some(rect), Some(grip)) = (layout.splitter, layout.splitter_grip) {
            root = root.child(render_portrait_splitter(rect, grip, splitter));
        }
    }
    root = root.child(placed(layout.status).child(part(Part::Status)));
    if layout.mode == LayoutMode::Portrait && model.drawer_open {
        root = root.child(render_portrait_drawer(layout, session, part(Part::Drawer)));
    }
    if model.center_open {
        root = root
            .child(placed(layout.window).child(part(Part::Center)))
            .children(reporters.press_watch);
    }
    // The reporters come last, because the overlays tell in this frame what they cover.
    let page_reporter = (model.page == Page::Management(ManagementView::Home)).then(|| {
        home::PageReporter::new(session, reporters.page_covered, &reporters.covers)
    });
    root.child(placed(layout.window).child(part(Part::Overlays)))
        .children(page_reporter)
        .children(reporters.center)
        .into_any_element()
}

/// The header band, right of the rail.
pub(super) fn header_rect(layout: &LayoutRects) -> Rect {
    match layout.rail {
        Some(rail) => Rect::new(
            rail.right(),
            layout.chrome.y,
            (layout.chrome.w - rail.right()).max(0.0),
            layout.chrome.h,
        ),
        None => layout.chrome,
    }
}

fn management_area(layout: &LayoutRects) -> Rect {
    match (layout.management_list, layout.management_detail) {
        (Some(list), Some(detail)) => Rect::new(list.x, list.y, list.w + detail.w, list.h),
        (None, Some(detail)) => detail,
        _ => layout.panel,
    }
}

fn render_portrait_splitter(rect: Rect, grip: Rect, splitter: &Splitter) -> AnyElement {
    let Splitter {
        root,
        dragging,
        hovered,
    } = splitter;
    let grip_color = if *dragging {
        theme::ACCENT
    } else if *hovered {
        theme::INK
    } else {
        theme::EDGE_IDLE
    };
    let bg_color = if *dragging || *hovered {
        theme::RAISED
    } else {
        theme::NAV
    };

    let mut strip = placed(rect)
        .id("portrait-splitter")
        .cursor(CursorStyle::ResizeUpDown)
        .bg(bg_color)
        .border_b_2()
        .border_color(theme::ACCENT)
        .child(placed(local(grip, rect)).rounded(px(1.0)).bg(grip_color));

    if let Some(root) = root {
        let down_root = root.clone();
        let hover_root = root.clone();
        let splitter_y = rect.y;
        strip = strip
            .on_mouse_down(
                MouseButton::Left,
                move |event: &MouseDownEvent, _window, cx| {
                    cx.stop_propagation();
                    if let Some(root) = down_root.upgrade() {
                        root.update(cx, |root, cx| {
                            root.start_splitter_drag(f32::from(event.position.y), splitter_y, cx);
                        });
                    }
                },
            )
            .on_hover(move |is_hovered: &bool, _window, cx| {
                if let Some(root) = hover_root.upgrade() {
                    root.update(cx, |root, cx| {
                        root.set_splitter_hovered(*is_hovered, cx);
                    });
                }
            });
    }

    strip.into_any_element()
}

fn render_portrait_drawer(
    layout: &LayoutRects,
    session: &Entity<DesktopSession>,
    rail: AnyElement,
) -> AnyElement {
    let drawer_w = PORTRAIT_DRAWER_W.min((layout.window.w - 32.0).max(200.0));
    let drawer_rect = Rect::new(0.0, 0.0, drawer_w, layout.window.h);
    let session = session.downgrade();

    div()
        .absolute()
        .left(px(0.0))
        .top(px(0.0))
        .size_full()
        .child(
            placed(layout.window)
                .id("portrait-drawer-backdrop")
                .occlude()
                .bg(theme::BG.alpha(0.55))
                .on_click(move |_, _, cx| {
                    // A click on the way out of a closing window has no session left to change.
                    session
                        .update(cx, |session, cx| session.set_drawer_open(false, cx))
                        .ok();
                }),
        )
        .child(
            placed(drawer_rect)
                .id("portrait-drawer")
                .occlude()
                .shadow_lg()
                .child(rail),
        )
        .into_any_element()
}
