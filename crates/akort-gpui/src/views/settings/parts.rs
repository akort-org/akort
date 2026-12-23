//! Building blocks shared by the Settings pages: titles, rows, menus, the save bar and deep-link anchors.

use gpui::{
    AnyElement, App, Bounds, ClickEvent, Context, Corners, Div, ElementId, FontWeight,
    HitboxBehavior, InteractiveElement, IntoElement, MouseButton, ParentElement, Pixels,
    SharedString, Stateful, StatefulInteractiveElement, Styled, anchored as anchored_layer, canvas,
    deferred, div, fill, px,
};

use super::page;
use super::widgets::{col, is_open, notice, row, title_block, toggle_open};
use crate::components::{self, Tone};
use crate::session::{DesktopSession, SettingsAnchor};
use crate::theme::{self, radius};

const TITLE_SIZE: f32 = 22.0;
/// Space kept above a row that a deep link scrolls to.
const ANCHOR_INSET: f32 = 24.0;

pub(in crate::views) fn page_title(
    title: impl Into<SharedString>,
    subtitle: Option<SharedString>,
    action: Option<AnyElement>,
    bump: f32,
) -> Div {
    row()
        .justify_between()
        .gap(px(16.0))
        .child(
            col()
                .flex_1()
                .gap(px(6.0))
                .child(
                    components::text(TITLE_SIZE + bump, theme::INK, title)
                        .font_weight(FontWeight::SEMIBOLD)
                        .truncate(),
                )
                .children(subtitle.map(|text| {
                    components::metadata(theme::size::NODE_TITLE + bump, text).line_height(px(20.0))
                })),
        )
        .children(action.map(|action| row().flex_none().child(action)))
}

/// Rounds the corners a row shares with the card that clips it.
fn card_corners(row: Bounds<Pixels>, clip: Bounds<Pixels>) -> Corners<Pixels> {
    let touches = |a: Pixels, b: Pixels| (a - b).abs() < px(0.5);
    let radius = |meets: bool| px(if meets { radius::CARD - 1.0 } else { 0.0 });
    let (left, right) = (
        touches(row.left(), clip.left()),
        touches(row.right(), clip.right()),
    );
    let (top, bottom) = (
        touches(row.top(), clip.top()),
        touches(row.bottom(), clip.bottom()),
    );
    Corners {
        top_left: radius(top && left),
        top_right: radius(top && right),
        bottom_right: radius(bottom && right),
        bottom_left: radius(bottom && left),
    }
}

/// A clickable row's hover background; GPUI clips to rectangles only, so it follows the card's corners itself.
pub(in crate::views) fn hoverable(row: Stateful<Div>) -> Stateful<Div> {
    let background = canvas(
        |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
        |bounds, hitbox, window, _| {
            if hitbox.is_hovered(window) {
                let corners = card_corners(bounds, window.content_mask().bounds);
                window.paint_quad(fill(bounds, theme::RAISED).corner_radii(corners));
            }
        },
    );
    // The empty hover style is what repaints the row when the pointer enters or leaves.
    row.relative()
        .cursor_pointer()
        .hover(|s| s)
        .child(background.absolute().inset_0().size_full())
}

/// A row that opens another page; attach the click handler.
pub(in crate::views) fn link_row(
    id: impl Into<SharedString>,
    title: impl Into<SharedString>,
    detail: Option<SharedString>,
    trailing: Option<AnyElement>,
    bump: f32,
) -> Stateful<Div> {
    let id = id.into();
    hoverable(row().id(ElementId::from(id.clone())))
        .debug_selector(move || id.to_string())
        .justify_between()
        .gap(px(12.0))
        .min_h(px(48.0))
        .px(px(16.0))
        .py(px(10.0))
        .child(title_block(title, detail, bump))
        .children(trailing.map(|trailing| row().flex_none().child(trailing)))
        .child(components::icon("chevron-right", 14.0, theme::MUTED))
}

/// A closed section that still shows its value; `body` is built only while it is open.
#[allow(dead_code, reason = "the page lanes build on it")]
pub(in crate::views) fn disclosure_row(
    key: impl Into<SharedString>,
    title: impl Into<SharedString>,
    detail: Option<SharedString>,
    value: impl Into<SharedString>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
    body: impl FnOnce(&mut Context<DesktopSession>) -> Div,
) -> Div {
    let key = key.into();
    let open = is_open(&key, cx);
    let toggled = key.clone();
    let selector = key.clone();
    let head = hoverable(row().id(ElementId::from(key)))
        .debug_selector(move || selector.to_string())
        .justify_between()
        .gap(px(12.0))
        .min_h(px(48.0))
        .px(px(16.0))
        .py(px(10.0))
        .child(title_block(title, detail, bump))
        .child(
            components::metadata(theme::size::CHROME + bump, value)
                .flex_none()
                .max_w(px(280.0))
                .truncate(),
        )
        .child(components::icon(
            if open { "chevron-up" } else { "chevron-down" },
            14.0,
            theme::MUTED,
        ))
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            toggle_open(toggled.clone(), cx);
            cx.notify();
        }));
    let mut wrap = col().child(head);
    if open {
        wrap = wrap.child(components::hairline_h()).child(body(cx));
    }
    wrap
}

/// A menu of choices; `value` is the text shown while it is closed, also when no option has it.
#[allow(dead_code, reason = "the page lanes build on it")]
pub(in crate::views) fn select<T: Clone + 'static>(
    session: &DesktopSession,
    id: impl Into<SharedString>,
    value: impl Into<SharedString>,
    options: impl IntoIterator<Item = (SharedString, T)>,
    on_pick: impl Fn(&mut DesktopSession, T, &mut Context<DesktopSession>) + 'static,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let (id, value) = (id.into(), value.into());
    let open = session.settings_menu.as_ref() == Some(&id);
    let (menu_id, selector) = (id.clone(), id.clone());
    let trigger = row()
        .id(ElementId::from(id.clone()))
        .debug_selector(move || selector.to_string())
        .gap(px(8.0))
        .h(px(28.0))
        .px(px(10.0))
        .rounded(px(radius::BTN))
        .bg(theme::PANEL)
        .border_1()
        .border_color(if open { theme::FOCUS } else { theme::CARD_EDGE })
        .hover(|s| s.border_color(theme::HOVER_EDGE))
        .cursor_pointer()
        .child(components::text(
            theme::size::CHROME + bump,
            theme::BODY,
            value.clone(),
        ))
        .child(components::icon("chevron-down", 12.0, theme::MUTED))
        // The press outside the open menu closes it first, so the press decides, not the click.
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |s, _, _, cx| {
                s.settings_menu = (!open).then(|| menu_id.clone());
                cx.notify();
            }),
        );
    let wrap = col().flex_none().child(trigger);
    if !open {
        return wrap;
    }
    let on_pick = std::rc::Rc::new(on_pick);
    let rows = options
        .into_iter()
        .enumerate()
        .map(|(ix, (label, picked))| {
            let active = label == value;
            let on_pick = std::rc::Rc::clone(&on_pick);
            let option_id = SharedString::from(format!("{id}-option-{ix}"));
            row()
                .id(ElementId::from(option_id.clone()))
                .debug_selector(move || option_id.to_string())
                .justify_between()
                .gap(px(16.0))
                .h(px(30.0))
                .px(px(10.0))
                .rounded(px(radius::BTN))
                .cursor_pointer()
                .hover(|s| s.bg(theme::RAISED))
                .child(components::text(
                    theme::size::CHROME + bump,
                    if active { theme::INK } else { theme::BODY },
                    label,
                ))
                .children(active.then(|| components::icon("check", 13.0, theme::INK)))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    s.settings_menu = None;
                    on_pick(s, picked.clone(), cx);
                    cx.notify();
                }))
        })
        .collect::<Vec<_>>();
    let menu = components::l5_surface()
        .id(ElementId::from(SharedString::from(format!("{id}-menu"))))
        .debug_selector(move || format!("{id}-menu"))
        .occlude()
        .mt(px(4.0))
        .p(px(4.0))
        .min_w(px(140.0))
        .max_h(px(320.0))
        .overflow_y_scroll()
        .on_mouse_down_out(cx.listener(|s, _, _, cx| {
            s.settings_menu = None;
            cx.notify();
        }))
        .children(rows);
    wrap.child(deferred(anchored_layer().snap_to_window().child(menu)).with_priority(1))
}

/// What the save bar shows.
#[derive(Debug, Clone, Default)]
pub(in crate::views) struct SaveState {
    pub(in crate::views) dirty: bool,
    pub(in crate::views) saving: bool,
    pub(in crate::views) error: Option<SharedString>,
    /// Why these changes cannot be saved yet; Save is off and says so.
    pub(in crate::views) blocked: Option<SharedString>,
}

/// "Unsaved changes" with Discard and Save, or nothing while there is nothing to say.
pub(in crate::views) fn save_bar(
    id: &'static str,
    state: SaveState,
    on_discard: impl Fn(&mut DesktopSession, &mut Context<DesktopSession>) + 'static,
    on_save: impl Fn(&mut DesktopSession, &mut Context<DesktopSession>) + 'static,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<Div> {
    let SaveState {
        dirty,
        saving,
        error,
        blocked,
    } = state;
    if !dirty && !saving && error.is_none() {
        return None;
    }
    let (discard_id, save_id) = (format!("{id}-discard"), format!("{id}-save"));
    let (discard, save) = if saving {
        const REASON: &str = "Waiting for the host to save";
        (
            components::disabled_cta(SharedString::from(discard_id.clone()), "Discard", REASON),
            components::disabled_cta(SharedString::from(save_id.clone()), "Saving…", REASON),
        )
    } else {
        let (save_id, label) = (SharedString::from(save_id.clone()), "Save changes");
        (
            components::ghost_button(SharedString::from(discard_id.clone()), "Discard")
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| on_discard(s, cx))),
            match blocked {
                Some(reason) => components::disabled_cta(save_id, label, reason),
                None => components::primary_button(save_id, label)
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| on_save(s, cx))),
            },
        )
    };
    let bar = row()
        .debug_selector(move || id.to_owned())
        .justify_between()
        .gap(px(16.0))
        .child(components::metadata(
            theme::size::NODE_TITLE + bump,
            if dirty || saving {
                "Unsaved changes"
            } else {
                ""
            },
        ))
        .child(
            row()
                .flex_none()
                .gap(px(8.0))
                .child(discard.debug_selector(move || discard_id))
                .child(save.debug_selector(move || save_id)),
        );
    Some(
        col()
            .gap(px(12.0))
            .children(error.map(|error| notice(Tone::Danger, error, bump)))
            .child(bar),
    )
}

/// Marks `content` as what `anchor` names: a deep link outlines it and scrolls it into view once.
pub(in crate::views) fn anchor_target(
    session: &DesktopSession,
    anchor: &SettingsAnchor,
    content: impl IntoElement,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let wrap = col().relative().child(content);
    if session.settings_anchor.as_ref() != Some(anchor) {
        return wrap;
    }
    let (session_id, seq) = (session.entity_id, session.settings_visit_seq());
    let handle = page::scroll_handle(session, cx);
    let scroll = canvas(
        move |bounds, _, cx: &mut App| {
            if !page::first_time(session_id, seq, "scroll", cx) {
                return;
            }
            let below_top = bounds.top() - handle.bounds().top() - px(ANCHOR_INSET);
            let mut offset = handle.offset();
            offset.y = (offset.y - below_top).clamp(-handle.max_offset().y, px(0.0));
            if offset != handle.offset() {
                handle.set_offset(offset);
                cx.defer(move |cx| cx.notify(session_id));
            }
        },
        |_, _, _, _| {},
    );
    wrap.debug_selector(|| "settings-anchor".to_owned())
        .child(scroll.absolute().size_full())
        .child(
            div()
                .absolute()
                .inset_0()
                .rounded(px(radius::CARD))
                .border_1()
                .border_color(theme::FOCUS),
        )
}

/// Opens the disclosure `key` once when a deep link names `anchor`; the owner can close it again.
#[allow(dead_code, reason = "the page lanes build on it")]
pub(in crate::views) fn open_at_anchor(
    session: &DesktopSession,
    anchor: &SettingsAnchor,
    key: impl Into<SharedString>,
    cx: &mut Context<DesktopSession>,
) {
    let key = key.into();
    if session.settings_anchor.as_ref() == Some(anchor)
        && page::first_time(
            session.entity_id,
            session.settings_visit_seq(),
            key.clone(),
            cx,
        )
        && !is_open(&key, cx)
    {
        toggle_open(key, cx);
    }
}

#[cfg(test)]
#[path = "parts_tests.rs"]
mod tests;
