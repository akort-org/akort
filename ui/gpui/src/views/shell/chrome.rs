//! The 40px header: page title and exit, the Settings breadcrumb, or the thread header.

use std::collections::HashMap;

use gpui::{
    AnyElement, ClickEvent, Context, Entity, EntityId, FontWeight, Global, InteractiveElement,
    IntoElement, ParentElement, ScrollHandle, StatefulInteractiveElement, Styled, div, px,
};

use akort_ui_kit::brand;
use akort_ui_kit::components::{self, Tone};
use akort_ui_kit::layout::{LayoutMode, LayoutRects, Rect};
use akort_ui_kit::shortcuts::chord;
use akort_ui_kit::theme;
use akort_ui_session::session::{CommandCenterView, DesktopSession};

use super::ShellUiState;
use super::models::header::{HeaderContent, HeaderModel, PageSegments};
use super::page_header::PageExit;
use super::settings_header::{render_crumbs, render_scope};
use super::thread_header::{render_thread_controls, render_thread_title};
use crate::views::command_center::trigger::{TRIGGER_GAP, render_trigger, trigger_width};

const CHROME_PAD_NORMAL: f32 = 12.0;
const CHROME_PAD_COMPACT: f32 = 6.0;
const CHROME_GAP_NORMAL: f32 = 12.0;
const CHROME_GAP_COMPACT: f32 = 6.0;
const LEFT_GAP_NORMAL: f32 = 8.0;
const LEFT_GAP_COMPACT: f32 = 6.0;
const PORTRAIT_TOGGLE_W: f32 = 28.0;
const PORTRAIT_HOME_W: f32 = 18.0;
const EXIT_FULL_W: f32 = 120.0;
const EXIT_ICON_W: f32 = 28.0;
const PAGE_TITLE_W: f32 = 132.0;
const PAGE_TITLE_GAP: f32 = 12.0;
const SEGMENTS_FULL_W: f32 = 340.0;
const SEGMENTS_MIN_W: f32 = 120.0;

/// The view and header width the strip was last scrolled for.
type RevealedSegment = (CommandCenterView, f32);

/// View, element id, label and count of one segment.
type SegmentDef = (
    CommandCenterView,
    &'static str,
    &'static str,
    Option<(usize, Tone)>,
);

#[derive(Default)]
struct PageSegmentScrolls {
    sessions: HashMap<EntityId, (ScrollHandle, Option<RevealedSegment>)>,
}

impl Global for PageSegmentScrolls {}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct PageHeaderLayout {
    pub(super) show_title: bool,
    pub(super) show_portrait_home: bool,
    pub(super) exit_icon_only: bool,
    pub(super) compact_chrome: bool,
    pub(super) segments_min_w: f32,
}

/// Decides what the Command Center page header keeps so segments stay reachable at every width.
pub(super) fn page_header_layout(
    header_w: f32,
    trigger_w: f32,
    has_exit: bool,
    mode: LayoutMode,
    folded: bool,
) -> PageHeaderLayout {
    let fixed_outer = |pad: f32, gap: f32, exit_w: f32| -> f32 {
        let trigger_part = if trigger_w > 0.0 {
            trigger_w + gap
        } else {
            0.0
        };
        let exit_part = if has_exit { exit_w + gap } else { 0.0 };
        2.0 * pad + trigger_part + exit_part
    };
    let leading = |show_home: bool, left_gap: f32| -> f32 {
        if mode == LayoutMode::Portrait {
            let home = if show_home {
                PORTRAIT_HOME_W + left_gap
            } else {
                0.0
            };
            PORTRAIT_TOGGLE_W + left_gap + home
        } else if folded {
            PORTRAIT_TOGGLE_W + left_gap
        } else {
            0.0
        }
    };

    let full_avail = header_w
        - fixed_outer(CHROME_PAD_NORMAL, CHROME_GAP_NORMAL, EXIT_FULL_W)
        - leading(true, LEFT_GAP_NORMAL)
        - (PAGE_TITLE_W + PAGE_TITLE_GAP);
    if full_avail >= SEGMENTS_FULL_W {
        return PageHeaderLayout {
            show_title: true,
            show_portrait_home: true,
            exit_icon_only: false,
            compact_chrome: false,
            segments_min_w: SEGMENTS_MIN_W,
        };
    }

    let icon_exit_avail = header_w
        - fixed_outer(CHROME_PAD_NORMAL, CHROME_GAP_NORMAL, EXIT_ICON_W)
        - leading(true, LEFT_GAP_NORMAL)
        - (PAGE_TITLE_W + PAGE_TITLE_GAP);
    if icon_exit_avail >= SEGMENTS_MIN_W {
        return PageHeaderLayout {
            show_title: true,
            show_portrait_home: true,
            exit_icon_only: true,
            compact_chrome: false,
            segments_min_w: SEGMENTS_MIN_W,
        };
    }

    let no_title_avail = header_w
        - fixed_outer(CHROME_PAD_NORMAL, CHROME_GAP_NORMAL, EXIT_ICON_W)
        - leading(false, LEFT_GAP_NORMAL);
    if no_title_avail >= SEGMENTS_MIN_W {
        return PageHeaderLayout {
            show_title: false,
            show_portrait_home: false,
            exit_icon_only: true,
            compact_chrome: false,
            segments_min_w: SEGMENTS_MIN_W,
        };
    }

    let compact_avail = (header_w
        - fixed_outer(CHROME_PAD_COMPACT, CHROME_GAP_COMPACT, EXIT_ICON_W)
        - leading(false, LEFT_GAP_COMPACT))
    .max(0.0);
    PageHeaderLayout {
        show_title: false,
        show_portrait_home: false,
        exit_icon_only: true,
        compact_chrome: true,
        segments_min_w: compact_avail.min(SEGMENTS_MIN_W),
    }
}

/// The panel toggle acts only where a landscape thread shows a Control Panel.
pub(super) fn panel_toggle_available(session: &DesktopSession, layout: &LayoutRects) -> bool {
    panel_toggle_shown(session.full_page_open(), layout)
}

pub(super) fn panel_toggle_shown(full_page_open: bool, layout: &LayoutRects) -> bool {
    layout.mode != LayoutMode::Portrait && !full_page_open
}

pub(super) fn render_chrome(
    model: &HeaderModel,
    layout: &LayoutRects,
    chrome_rect: Rect,
    shell_ui: Option<&Entity<ShellUiState>>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    #[cfg(test)]
    akort_ui_kit::scale_counters::rendered(akort_ui_kit::scale_counters::Region::Header);
    let bump = layout.type_bump;
    let trigger_w = if model.show_trigger {
        trigger_width(&model.pulse, chrome_rect.w, bump)
    } else {
        0.0
    };
    let page_layout = match (&model.content, model.page_segments) {
        (HeaderContent::Page(page), Some(_)) => Some(page_header_layout(
            chrome_rect.w,
            trigger_w,
            page.exit.is_some(),
            layout.mode,
            layout.folded,
        )),
        _ => None,
    };
    let compact = page_layout.is_some_and(|p| p.compact_chrome);
    let show_portrait_home = page_layout.is_none_or(|p| p.show_portrait_home);
    let left_gap = if compact {
        LEFT_GAP_COMPACT
    } else {
        LEFT_GAP_NORMAL
    };
    let mut left = div()
        .debug_selector(|| "chrome-left".to_owned())
        .flex()
        .flex_row()
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .items_center()
        .gap(px(left_gap))
        .h_full();
    if layout.mode == LayoutMode::Portrait {
        left = left.child(
            components::icon_button("portrait-drawer-toggle", "panel-left", model.drawer_open)
                .tooltip(components::tooltip_with_shortcut(
                    "Toggle sidebar",
                    chord("B"),
                ))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.toggle_drawer(cx))),
        );
        if show_portrait_home {
            left = left.child(
                div()
                    .id("chrome-home")
                    .flex_none()
                    .cursor_pointer()
                    .child(brand::pin_block_mark(18.0))
                    .tooltip(components::text_tooltip("Home"))
                    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.open_home(cx))),
            );
        }
    } else if layout.folded {
        left = left.child(
            components::icon_button("chrome-sidebar-toggle", "panel-left", false)
                .tooltip(components::tooltip_with_shortcut(
                    "Expand sidebar",
                    chord("B"),
                ))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.toggle_sidebar(cx))),
        );
    }

    let trigger_space = if model.show_trigger {
        trigger_w + TRIGGER_GAP
    } else {
        0.0
    };
    let (left, right) = match &model.content {
        HeaderContent::Page(page) => {
            let show_title = page_layout.is_none_or(|p| p.show_title);
            let exit_icon_only = page_layout.is_some_and(|p| p.exit_icon_only);
            let mut left = left;
            if show_title {
                let title_text = if model.page_segments.is_some() {
                    "Command Center"
                } else {
                    page.title
                };
                let title = components::text(theme::size::HEADING + bump, theme::INK, title_text)
                    .font_weight(FontWeight::SEMIBOLD)
                    .truncate();
                left = left.child(title);
            }
            if let Some(segments) = model.page_segments {
                let min_w = page_layout.map_or(SEGMENTS_MIN_W, |p| p.segments_min_w);
                left = left.child(render_page_segments(
                    segments,
                    min_w,
                    show_title,
                    chrome_rect.w,
                    bump,
                    cx,
                ));
            }
            let exit = page.exit.as_ref();
            (
                left,
                exit.map(|exit| render_page_exit(exit, exit_icon_only, cx)),
            )
        }
        HeaderContent::Settings(header) => (
            left.child(render_crumbs(header, layout, cx)),
            Some(render_scope(header, chrome_rect.w, bump)),
        ),
        HeaderContent::Thread(thread) => (
            left.child(render_thread_title(thread, layout, chrome_rect.w, cx)),
            Some(render_thread_controls(
                thread,
                layout,
                chrome_rect.w,
                trigger_space,
                shell_ui,
                cx,
            )),
        ),
    };
    let trigger = model.show_trigger.then(|| {
        render_trigger(
            &model.pulse,
            chrome_rect.w,
            bump,
            model.center_drawer_open,
            model.reduce_motion,
            shell_ui,
            cx,
        )
    });
    let chrome_pad = if compact {
        CHROME_PAD_COMPACT
    } else {
        CHROME_PAD_NORMAL
    };
    let chrome_gap = if compact {
        CHROME_GAP_COMPACT
    } else {
        CHROME_GAP_NORMAL
    };
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(chrome_gap))
        .size_full()
        .px(px(chrome_pad))
        .bg(theme::NAV)
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(left)
        .children(right)
        .children(trigger)
        .into_any_element()
}

fn segment_index(view: CommandCenterView) -> usize {
    match view {
        CommandCenterView::Overview => 0,
        CommandCenterView::NeedsYou => 1,
        CommandCenterView::Ongoing => 2,
        CommandCenterView::Recent => 3,
    }
}

fn render_page_segments(
    segments: PageSegments,
    min_w: f32,
    after_title: bool,
    header_w: f32,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let scroll_handle = {
        let session_id = cx.entity_id();
        let store = cx.default_global::<PageSegmentScrolls>();
        let (handle, revealed) = store
            .sessions
            .entry(session_id)
            .or_insert_with(|| (ScrollHandle::new(), None));
        // Reveal when the selection or the window's width changes, never when only the trigger widens.
        let should_reveal = match *revealed {
            None => true,
            Some((prev_view, prev_w)) => prev_view != segments.view || header_w != prev_w,
        };
        *revealed = Some((segments.view, header_w));
        if should_reveal {
            handle.scroll_to_item(segment_index(segments.view));
        }
        handle.clone()
    };
    let defs: [SegmentDef; 4] = [
        (
            CommandCenterView::Overview,
            "cc-seg-overview",
            "Overview",
            None,
        ),
        (
            CommandCenterView::NeedsYou,
            "cc-seg-needs-you",
            "Needs you",
            (segments.needs > 0).then_some((segments.needs, Tone::Warn)),
        ),
        (
            CommandCenterView::Ongoing,
            "cc-seg-ongoing",
            "Ongoing",
            (segments.ongoing > 0).then_some((segments.ongoing, Tone::Neutral)),
        ),
        (
            CommandCenterView::Recent,
            "cc-seg-recent",
            "Recent",
            (segments.recent_unread > 0).then_some((segments.recent_unread, Tone::Danger)),
        ),
    ];
    let items: Vec<_> = defs
        .into_iter()
        .map(|(view, id, label, badge)| {
            let active = segments.view == view;
            let mut seg = components::segment(id, label, active)
                .debug_selector(move || id.to_owned())
                .text_size(theme::type_px(theme::size::CHROME, bump))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    if s.center.view != view {
                        s.center.view = view;
                        cx.notify();
                    }
                }));
            if let Some((count, tone)) = badge {
                seg = seg.child(components::count_pill(count, tone).h(px(16.0)));
            }
            seg
        })
        .collect();
    let mut track = components::segmented(items)
        .id("chrome-page-segments")
        .debug_selector(|| "chrome-page-segments".to_owned())
        .flex_shrink(1.0)
        .min_w(px(min_w))
        .max_w_full()
        .overflow_x_scroll()
        .track_scroll(&scroll_handle);
    if after_title {
        track = track.ml(px(4.0));
    }
    track.into_any_element()
}

fn render_page_exit(
    exit: &PageExit,
    icon_only: bool,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let PageExit {
        id, skips_setup, ..
    } = *exit;
    let on_click = cx.listener(move |s, _: &ClickEvent, _, cx| {
        if skips_setup {
            s.skip_setup(cx);
        } else {
            s.open_management(None, cx);
        }
    });
    if icon_only {
        return components::icon_button(id, exit.icon, false)
            .tooltip(components::text_tooltip(exit.label))
            .on_click(on_click)
            .into_any_element();
    }
    components::ghost_button(id, exit.label)
        .flex_row_reverse()
        .child(components::icon(exit.icon, 13.0, theme::MUTED))
        .on_click(on_click)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use akort_ui_session::command_center::Pulse;

    fn full_pulse() -> Pulse {
        Pulse {
            needs: 100,
            unread_failures: 100,
            running: 100,
            job: None,
        }
    }

    #[test]
    fn page_header_layout_keeps_segments_reachable_across_widths() {
        let idle = Pulse::default();
        let full = full_pulse();

        // 320 px (Portrait): title is hidden, exit is icon-only, segments always keep positive width.
        let idle_320 = page_header_layout(
            320.0,
            trigger_width(&idle, 320.0, 0.0),
            true,
            LayoutMode::Portrait,
            false,
        );
        assert!(!idle_320.show_title && idle_320.exit_icon_only);
        assert_eq!(idle_320.segments_min_w, SEGMENTS_MIN_W);

        let full_320 = page_header_layout(
            320.0,
            trigger_width(&full, 320.0, 0.0),
            true,
            LayoutMode::Portrait,
            false,
        );
        assert!(!full_320.show_title && full_320.exit_icon_only && full_320.compact_chrome);
        assert!(full_320.segments_min_w >= 56.0);

        // 480 px (Portrait): idle keeps title with icon-only exit; full trigger drops title first.
        let idle_480 = page_header_layout(
            480.0,
            trigger_width(&idle, 480.0, 0.0),
            true,
            LayoutMode::Portrait,
            false,
        );
        assert!(idle_480.show_title && idle_480.exit_icon_only);
        assert_eq!(idle_480.segments_min_w, SEGMENTS_MIN_W);

        let full_480 = page_header_layout(
            480.0,
            trigger_width(&full, 480.0, 0.0),
            true,
            LayoutMode::Portrait,
            false,
        );
        assert!(!full_480.show_title && full_480.exit_icon_only);
        assert_eq!(full_480.segments_min_w, SEGMENTS_MIN_W);

        // 900 px (folded landscape): both keep title and segments.
        let idle_900 = page_header_layout(
            900.0,
            trigger_width(&idle, 900.0, 0.0),
            true,
            LayoutMode::Laptop,
            true,
        );
        assert!(idle_900.show_title && !idle_900.exit_icon_only);

        let full_900 = page_header_layout(
            900.0,
            trigger_width(&full, 900.0, 0.0),
            true,
            LayoutMode::Laptop,
            true,
        );
        assert!(full_900.show_title && !full_900.exit_icon_only);

        // 1512 px (expanded landscape): full layout for both idle and full triggers.
        for pulse in [&idle, &full] {
            let layout = page_header_layout(
                1512.0,
                trigger_width(pulse, 1512.0, 0.0),
                true,
                LayoutMode::Laptop,
                false,
            );
            assert!(layout.show_title && !layout.exit_icon_only && !layout.compact_chrome);
            assert_eq!(layout.segments_min_w, SEGMENTS_MIN_W);
        }
    }
}
