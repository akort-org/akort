//! The compact list for many accounts: 40 px rows under one fixed header, grouped by provider.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, Bounds, ClickEvent, Context, Corners, Div, FontWeight, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Pixels, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, canvas, div, fill, linear_color_stop, linear_gradient,
    point, px, size,
};

use akort_ui_kit::components;
use akort_ui_kit::theme::{self, Token};
use akort_ui_session::session::DesktopSession;

use super::super::chrome::{
    BG_ELEVATED, BG_SIDEBAR, BORDER_CARD, BORDER_SUBTLE, STATE_ROSE, TEXT_BODY, TEXT_INK,
    TEXT_MUTED, TEXT_TERTIARY, mixed_box,
};
use super::actions::{open_add_form, toggle, toggle_all};
use super::copy::{Stage, StepView};
use super::model::{AccountRow, RowSource, RowState};
use super::parts::{
    ButtonLook, added_pill, check_again_button, code_form, failed_actions, icon_button,
    provider_mark, row_lead, row_text, sign_in_actions,
};
use super::rename::{self, draft_input};
use super::state::{row_focus, step};

const ROW_H: f32 = 40.0;
const HEADER_H: f32 = 44.0;
/// Room for "10 of 10 selected" and its tick; with less beside them, the buttons take their own line.
const HEADER_COUNT_W: f32 = 156.0;
const PAD_X: f32 = 16.0;
const GAP: f32 = 12.0;
const TICK_W: f32 = 18.0;
const PROVIDER_W: f32 = 176.0;
const NAME_W: f32 = 200.0;
const NAME_X: f32 = PAD_X + TICK_W + GAP + PROVIDER_W + GAP;
/// The card's own radius less its border.
const INNER_RADIUS: f32 = 13.0;
const FADE_H: f32 = 32.0;
const THUMB: Token = Token(0x3D465B);

/// Where the thumb is, and whether more rows are below.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ScrollCue {
    top: f32,
    height: f32,
    more_below: bool,
}

/// `None` while every row fits.
fn scroll_cue(room: f32, max: f32, scrolled: f32) -> Option<ScrollCue> {
    const INSET: f32 = 4.0;
    if max < 1.0 {
        return None;
    }
    let track = (room - 2.0 * INSET).max(0.0);
    let height = (track * room / (room + max)).max(24.0).min(track);
    Some(ScrollCue {
        top: INSET + (track - height) * (scrolled / max).clamp(0.0, 1.0),
        height,
        more_below: max - scrolled >= 1.0,
    })
}

/// Drawn after the rows, so it uses where they are on this frame.
fn scroll_marks(scroll: ScrollHandle) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds: Bounds<Pixels>, _, window, _| {
            let room = f32::from(bounds.size.height);
            let max = f32::from(scroll.max_offset().y);
            let Some(cue) = scroll_cue(room, max, -f32::from(scroll.offset().y)) else {
                return;
            };
            if cue.more_below {
                let origin = point(bounds.left(), bounds.bottom() - px(FADE_H));
                let fade = Bounds::new(origin, size(bounds.size.width, px(FADE_H)));
                let color = linear_gradient(
                    180.0,
                    linear_color_stop(BG_SIDEBAR.alpha(0.0), 0.0),
                    linear_color_stop(BG_SIDEBAR.alpha(1.0), 1.0),
                );
                window.paint_quad(fill(fade, color).corner_radii(Corners {
                    bottom_left: px(INNER_RADIUS),
                    bottom_right: px(INNER_RADIUS),
                    ..Corners::default()
                }));
            }
            let origin = point(bounds.right() - px(8.0), bounds.top() + px(cue.top));
            let thumb = Bounds::new(origin, size(px(4.0), px(cue.height)));
            window.paint_quad(fill(thumb, THUMB.alpha(1.0)).corner_radii(px(2.0)));
        },
    )
    .absolute()
    .inset_0()
}

fn header(view: &StepView, locked: bool, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let (ticked, tickable) = view.selected();
    let choose = tickable > 0 && !locked;
    let text = match choose {
        true => format!("{ticked} of {tickable} selected"),
        false => format!("{} accounts", view.rows.len()),
    };
    let look = match ticked {
        0 => "none",
        n if n == tickable => "all",
        _ => "mixed",
    };
    let selector = format!("accounts-selected:{text}");
    let tick = div()
        .id("accounts-select-all")
        .debug_selector(|| "accounts-select-all".to_owned())
        .cursor_pointer()
        .child(
            match look {
                "none" => components::checkbox(false),
                "all" => components::checkbox(true),
                _ => mixed_box(),
            }
            .debug_selector(move || format!("accounts-select-all:{look}")),
        )
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| toggle_all(s, cx)));
    let count = div()
        .flex()
        .flex_row()
        .flex_1()
        .min_w(px(HEADER_COUNT_W))
        .items_center()
        .gap(px(GAP))
        .children(choose.then_some(tick))
        .child(
            components::text(theme::size::NODE_TITLE + bump, TEXT_BODY, text)
                .debug_selector(move || selector)
                .flex_1()
                .min_w_0()
                .truncate(),
        );
    let check = view
        .list_checks_again()
        .then(|| check_again_button(view.searching, bump, cx));
    let add = (!locked && view.can_add()).then(|| {
        icon_button(
            "accounts-add",
            "plus",
            "Add account",
            ButtonLook::Raised,
            bump,
        )
        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| open_add_form(cx)))
    });
    let buttons = (check.is_some() || add.is_some()).then(|| {
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .flex_none()
            .max_w_full()
            .items_center()
            .gap(px(8.0))
            .children(check)
            .children(add)
    });
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .flex_none()
        .items_center()
        .gap_x(px(GAP))
        .gap_y(px(8.0))
        .min_h(px(HEADER_H + 1.0))
        .px(px(PAD_X))
        .py(px(8.0))
        .bg(BG_ELEVATED)
        .rounded_t(px(INNER_RADIUS))
        .border_b_1()
        .border_color(BORDER_SUBTLE)
        .child(count)
        .children(buttons)
}

/// Its column stays empty in the other rows of the group.
fn provider_cell(row: &AccountRow, first: bool, bump: f32) -> Div {
    let cell = div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(10.0))
        .w(px(PROVIDER_W))
        .h(px(24.0));
    if !first {
        return cell;
    }
    let selector = format!("accounts-group-{}", row.id);
    cell.debug_selector(move || selector)
        .child(provider_mark(&row.provider, 24.0, bump))
        .child(
            components::text(
                theme::size::NODE_TITLE + bump,
                TEXT_INK,
                row.provider.account_label.clone(),
            )
            .font_weight(FontWeight::MEDIUM)
            .truncate(),
        )
}

fn name_field(row: &AccountRow, bump: f32, cx: &mut Context<DesktopSession>) -> AnyElement {
    let wrong = matches!(
        row.state,
        RowState::Ready {
            problem: Some(_),
            ..
        }
    );
    let input = draft_input(bump, cx);
    let selector = format!("accounts-name-{}", row.id);
    div()
        .id(SharedString::from(selector.clone()))
        .debug_selector(move || selector)
        .flex()
        .flex_none()
        .items_center()
        .w(px(NAME_W))
        .h(px(28.0))
        .px(px(8.0))
        .rounded(px(theme::radius::CHIP))
        .bg(BG_SIDEBAR)
        .border_1()
        .border_color(if wrong { STATE_ROSE } else { theme::FOCUS })
        .cursor_text()
        .child(div().flex_1().min_w_0().child(input))
        .into_any_element()
}

fn name_text(
    row: &AccountRow,
    can_rename: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let name = match &row.state {
        RowState::AlreadyConnected { label: Some(label) }
            if row.source == RowSource::ThisComputer =>
        {
            label.clone()
        }
        _ => row.name.clone(),
    };
    let shown = format!("accounts-name-text-{}:{name}", row.id);
    let text = components::text(theme::size::NODE_TITLE + bump, TEXT_INK, name)
        .debug_selector(move || shown)
        .truncate();
    let cell = div().flex_none().w(px(NAME_W)).child(text);
    if !can_rename {
        return cell.into_any_element();
    }
    let id = format!("accounts-name-{}", row.id);
    let (selector, row_id) = (id.clone(), row.id.clone());
    cell.id(SharedString::from(id))
        .debug_selector(move || selector)
        .flex()
        .items_center()
        .h_full()
        .cursor_text()
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| rename::start(s, &row_id, cx)))
        .into_any_element()
}

/// What a row has to say below its columns.
fn message(row: &AccountRow) -> Option<(Token, String)> {
    let said = || row_text(row).1;
    match &row.state {
        RowState::Ready { problem, .. } => Some((STATE_ROSE, problem.clone()?)),
        RowState::Failed(_) | RowState::SignInFailed { .. } => Some((STATE_ROSE, said())),
        RowState::SigningIn { .. } => Some((TEXT_MUTED, said())),
        RowState::AlreadyConnected { .. } if row.source == RowSource::SignIn => {
            Some((TEXT_MUTED, said()))
        }
        RowState::Copying | RowState::Added | RowState::AlreadyConnected { .. } => None,
    }
}

fn trailing(
    row: &AccountRow,
    locked: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let small = |size: f32, color: Token, text: &'static str| {
        components::text(size + bump, color, text)
            .flex_none()
            .into_any_element()
    };
    Some(match &row.state {
        RowState::Ready { .. } if row.renaming && !locked => {
            small(theme::size::TRAY_LABEL, TEXT_TERTIARY, "Enter to save")
        }
        RowState::Ready { .. } => return None,
        RowState::Copying => small(theme::size::CHROME_SMALL, TEXT_MUTED, "Copying login…"),
        RowState::Added => added_pill(bump).into_any_element(),
        RowState::AlreadyConnected { .. } if row.source == RowSource::ThisComputer => {
            small(theme::size::CHROME_SMALL, TEXT_MUTED, "Already connected")
        }
        RowState::Failed(_) if locked => return None,
        RowState::Failed(_) => failed_actions(row, bump, cx).into_any_element(),
        RowState::AlreadyConnected { .. }
        | RowState::SigningIn { .. }
        | RowState::SignInFailed { .. } => sign_in_actions(row, bump, cx).into_any_element(),
    })
}

/// Its place among the rows: the first of its group, and the last of all.
#[derive(Clone, Copy)]
struct Place {
    top: bool,
    first: bool,
    last: bool,
}

fn compact_row(
    session: &DesktopSession,
    row: &AccountRow,
    place: Place,
    locked: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let choose = matches!(row.state, RowState::Ready { .. }) && !locked;
    let renaming = row.renaming && choose;
    let tick_id = format!("accounts-tick-{}", row.id);
    let (tick_selector, tick_row) = (tick_id.clone(), row.id.clone());
    let left = div()
        .id(SharedString::from(tick_id))
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(GAP))
        .h(px(ROW_H))
        .child(row_lead(&row.state, row.source))
        .child(provider_cell(row, place.first, bump))
        .when(choose, |el| {
            el.debug_selector(move || tick_selector)
                .cursor_pointer()
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| toggle(&tick_row, cx)))
        });
    let name = match renaming {
        true => name_field(row, bump, cx),
        false => name_text(row, choose, bump, cx),
    };
    // A failed row needs the room for its two buttons.
    let folder = row
        .folder
        .clone()
        .filter(|_| !matches!(row.state, RowState::Failed(_)))
        .unwrap_or_default();
    let columns = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(GAP))
        .h(px(ROW_H))
        .px(px(PAD_X))
        .child(left)
        .child(name)
        .child(
            components::text(theme::size::CHROME_SMALL + bump, TEXT_MUTED, folder)
                .flex_1()
                .min_w_0()
                .truncate(),
        )
        .children(trailing(row, locked, bump, cx));
    let below = message(row).map(|(color, text)| {
        let kind = match row.state {
            RowState::Ready { .. } => "problem",
            _ => "detail",
        };
        let selector = format!("accounts-{kind}-{}:{text}", row.id);
        components::text(theme::size::CHROME_SMALL + bump, color, text)
            .debug_selector(move || selector)
            .line_height(px(18.0 + bump))
            .pl(px(NAME_X))
            .pr(px(PAD_X))
            .pb(px(10.0))
    });
    let selector = format!("accounts-row-{}", row.id);
    let f2_row = row.id.clone();
    let focus = row_focus(&row.id, cx);
    div()
        .debug_selector(move || selector)
        .flex()
        .flex_col()
        .flex_none()
        .when(place.first && !place.top, |el| {
            el.border_t_1().border_color(BORDER_SUBTLE)
        })
        .when(place.last, |el| el.rounded_b(px(INNER_RADIUS)))
        .when(renaming, |el| el.bg(BG_ELEVATED))
        .when(choose, |el| {
            el.track_focus(&focus)
                .focus(|s| s.bg(BG_ELEVATED))
                .on_key_down(cx.listener(move |s, event: &KeyDownEvent, _, cx| {
                    if event.keystroke.key == "f2" && !event.keystroke.modifiers.modified() {
                        rename::start(s, &f2_row, cx);
                        cx.stop_propagation();
                    }
                }))
        })
        .child(columns)
        .children(below)
        .children(code_form(session, row, bump, cx))
}

pub(super) fn render_compact(
    session: &DesktopSession,
    view: &StepView,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let locked = view.stage == Stage::Copying;
    let rows = &view.rows;
    let rows: Vec<Div> = (0..rows.len())
        .map(|at| {
            let place = Place {
                top: at == 0,
                first: at == 0 || rows[at - 1].group() != rows[at].group(),
                last: at + 1 == rows.len(),
            };
            compact_row(session, &rows[at], place, locked, bump, cx)
        })
        .collect();
    let scroll = step(cx).scroll.clone();
    let list = div()
        .id("accounts-scroll")
        .debug_selector(|| "accounts-scroll".to_owned())
        .track_scroll(&scroll)
        .flex()
        .flex_col()
        .min_h_0()
        .overflow_y_scroll()
        .children(rows);
    div()
        .debug_selector(|| "accounts-list-compact".to_owned())
        .flex()
        .flex_col()
        .min_h_0()
        .rounded(px(14.0))
        .bg(BG_SIDEBAR)
        .border_1()
        .border_color(BORDER_CARD)
        .overflow_hidden()
        .child(header(view, locked, bump, cx))
        .child(
            div()
                .relative()
                .flex()
                .flex_col()
                .min_h_0()
                .child(list)
                .child(scroll_marks(scroll)),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fade_and_the_thumb_are_there_only_while_there_is_more() {
        assert_eq!(scroll_cue(400.0, 0.0, 0.0), None);
        let at = |scrolled| scroll_cue(368.0, 38.0, scrolled).expect("it scrolls");
        assert!(at(0.0).more_below && at(20.0).more_below);
        assert_eq!(at(0.0).top, 4.0);
        let end = at(38.0);
        assert!(!end.more_below, "the fade is gone at the end");
        assert_eq!(end.top + end.height, 364.0);
    }
}
