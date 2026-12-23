//! The roomy account list of Step 01: one 64 px row per account and the row that adds another.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, ClickEvent, Context, Div, Focusable as _, FontWeight, InteractiveElement,
    IntoElement, ParentElement, SharedString, Stateful, StatefulInteractiveElement, Styled, div,
    px,
};

use crate::components;
use crate::session::DesktopSession;
use crate::theme::{self, Token};

use super::super::chrome::{
    BG_ELEVATED, BG_SIDEBAR, BG_TONAL, BORDER_CARD, BORDER_PRIMARY, BORDER_SUBTLE, BRAND_PRIMARY,
    STATE_ROSE, STATE_RUNNING, STATE_WAITING, STATUS_POSITIVE, TEXT_BODY, TEXT_INK, TEXT_MUTED,
    TEXT_TERTIARY, checkbox_box,
};
use super::actions::{copy_rows, show_page, sign_in_instead, toggle};
use super::copy::{Stage, StepView, failure_sentence};
use super::model::{AccountRow, RowSource, RowState, SIGN_IN_ROW};
use super::provider::Provider;
use super::state::{StepPage, name_input};

const ROW_H: f32 = 64.0;
/// Where the text of a row starts: its padding, mark, glyph and the gaps between them.
const TEXT_X: f32 = 90.0;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ButtonLook {
    Primary,
    Raised,
    Ghost,
}

/// A 28 px button that tests find by its id.
pub(super) fn small_button(
    id: String,
    label: String,
    look: ButtonLook,
    bump: f32,
) -> Stateful<Div> {
    let selector = id.clone();
    let (color, pad) = match look {
        ButtonLook::Primary => (theme::ON_PRIMARY, 12.0),
        ButtonLook::Raised => (TEXT_INK, 12.0),
        ButtonLook::Ghost => (TEXT_MUTED, 8.0),
    };
    let base = div()
        .id(SharedString::from(id))
        .debug_selector(move || selector)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .h(px(28.0))
        .px(px(pad))
        .rounded(px(8.0))
        .cursor_pointer()
        .child(components::text(theme::size::CHROME + bump, color, label));
    match look {
        ButtonLook::Primary => base
            .bg(BRAND_PRIMARY)
            .hover(|s| s.bg(BRAND_PRIMARY.alpha(0.9))),
        ButtonLook::Raised => base
            .bg(BG_ELEVATED)
            .border_1()
            .border_color(BORDER_CARD)
            .hover(|s| s.bg(BG_TONAL)),
        ButtonLook::Ghost => base.hover(|s| s.bg(BG_ELEVATED)),
    }
}

pub(super) fn provider_mark(provider: Provider, bump: f32) -> Div {
    let mark = provider.mark();
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(32.0))
        .rounded(px(8.0))
        .bg(mark.fill)
        .border_1()
        .border_color(mark.edge)
        .child(
            components::mono(12.0 + bump, mark.text, mark.letters).font_weight(FontWeight::MEDIUM),
        )
}

fn lead(child: impl IntoElement) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(18.0))
        .child(child)
}

fn row_lead(state: &RowState, source: RowSource) -> Div {
    match state {
        RowState::Ready { ticked, .. } => checkbox_box(*ticked),
        RowState::Added => lead(components::icon("circle-check", 16.0, STATE_RUNNING)),
        RowState::AlreadyConnected { .. } if source == RowSource::ThisComputer => {
            lead(components::icon("circle-check", 16.0, STATE_RUNNING))
        }
        RowState::AlreadyConnected { .. } => lead(components::icon("info", 16.0, TEXT_TERTIARY)),
        RowState::Copying | RowState::SigningIn { .. } => {
            lead(div().size(px(8.0)).rounded_full().bg(STATE_WAITING))
        }
        RowState::Failed(_) | RowState::SignInFailed { .. } => {
            lead(components::icon("circle-x", 16.0, STATE_ROSE))
        }
    }
}

/// The two lines of a row.
pub(super) fn row_text(row: &AccountRow) -> (String, String) {
    let provider = row.provider.label();
    let title = match row.source {
        RowSource::SignIn if row.state != RowState::Added => format!("{provider}, {}", row.name),
        _ => provider.to_owned(),
    };
    let detail = match &row.state {
        RowState::Ready { .. } => "Signed in on this computer".to_owned(),
        RowState::Copying | RowState::Added => row.name.clone(),
        RowState::Failed(failure) => failure_sentence(*failure).to_owned(),
        RowState::AlreadyConnected { label } => {
            let connected = match label {
                Some(label) => format!("Already connected as {label}"),
                None => "Already connected".to_owned(),
            };
            match row.source {
                RowSource::SignIn => format!("{connected}. Sign in with a different account."),
                _ => connected,
            }
        }
        RowState::SigningIn { opening: true } => "Opening the sign-in…".to_owned(),
        RowState::SigningIn { opening: false } => "Finish signing in in your browser.".to_owned(),
        RowState::SignInFailed { reason } => reason.clone(),
    };
    (title, detail)
}

fn row_copy(row: &AccountRow, bump: f32) -> Div {
    let (title, detail) = row_text(row);
    let color = match row.state {
        RowState::Failed(_) | RowState::SignInFailed { .. } => STATE_ROSE,
        _ => TEXT_MUTED,
    };
    let selector = format!("accounts-detail-{}:{detail}", row.id);
    text_pair(title, detail, color, bump).debug_selector(move || selector)
}

fn text_pair(title: String, detail: String, color: Token, bump: f32) -> Div {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .gap(px(2.0))
        .child(
            components::text(theme::size::NODE_TITLE + bump, TEXT_INK, title)
                .line_height(px(18.0 + bump))
                .font_weight(FontWeight::MEDIUM)
                .truncate(),
        )
        .child(
            components::text(theme::size::CHROME_SMALL + bump, color, detail)
                .line_height(px(18.0 + bump)),
        )
}

fn added_pill(bump: f32) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .h(px(24.0))
        .px(px(10.0))
        .rounded_full()
        .bg(STATUS_POSITIVE)
        .child(components::text(
            theme::size::TRAY_LABEL + bump,
            STATE_RUNNING,
            "Added",
        ))
}

fn name_field(
    row: &AccountRow,
    problem: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let input = name_input(&row.id, bump, cx);
    let focus = input.focus_handle(cx);
    let selector = format!("accounts-name-{}", row.id);
    div()
        .id(SharedString::from(selector.clone()))
        .debug_selector(move || selector)
        .track_focus(&focus)
        .flex()
        .flex_none()
        .items_center()
        .gap(px(8.0))
        .w(px(176.0))
        .h(px(32.0))
        .px(px(10.0))
        .rounded(px(8.0))
        .bg(BG_SIDEBAR)
        .border_1()
        .border_color(if problem { STATE_ROSE } else { BORDER_CARD })
        .when(!problem, |el| el.focus(|s| s.border_color(BORDER_PRIMARY)))
        .cursor_text()
        .child(div().flex_1().min_w_0().child(input))
        .child(components::icon("pencil", 12.0, TEXT_TERTIARY))
        .on_click(move |_, window, cx| window.focus(&focus, cx))
        .into_any_element()
}

fn sign_in_actions(row: &AccountRow, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let (provider, name) = (row.provider, row.name.clone());
    let ended = !matches!(row.state, RowState::SigningIn { .. });
    let id = row
        .id
        .strip_prefix(SIGN_IN_ROW)
        .unwrap_or(&row.id)
        .to_owned();
    let dismiss = small_button(
        format!("accounts-dismiss-{}", row.id),
        "Dismiss".to_owned(),
        ButtonLook::Ghost,
        bump,
    )
    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
        s.dismiss_named_sign_in(provider.key(), &id, cx);
    }));
    let again = small_button(
        format!("accounts-sign-in-{}", row.id),
        "Start again".to_owned(),
        ButtonLook::Raised,
        bump,
    )
    .on_click(cx.listener(move |s, event: &ClickEvent, _, cx| {
        if event.click_count() < 2 {
            s.start_named_sign_in(provider.key(), &name, cx);
        }
    }));
    actions().when(ended, |el| el.child(dismiss)).when(
        !matches!(row.state, RowState::SigningIn { opening: true }),
        |el| el.child(again),
    )
}

fn actions() -> Div {
    div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(8.0))
}

fn failed_actions(row: &AccountRow, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let (retry_id, sign_in_id) = (row.id.clone(), row.id.clone());
    actions()
        .child(
            small_button(
                format!("accounts-sign-in-{}", row.id),
                "Sign in".to_owned(),
                ButtonLook::Ghost,
                bump,
            )
            .on_click(cx.listener(move |s, event: &ClickEvent, _, cx| {
                if event.click_count() < 2 {
                    sign_in_instead(s, &sign_in_id, cx);
                }
            })),
        )
        .child(
            small_button(
                format!("accounts-retry-{}", row.id),
                "Try again".to_owned(),
                ButtonLook::Raised,
                bump,
            )
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                copy_rows(s, std::slice::from_ref(&retry_id), cx);
            })),
        )
}

/// `locked` while accounts are being copied: nothing in the list can change then.
fn trailing(
    row: &AccountRow,
    locked: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let muted = |text: String| {
        components::text(theme::size::CHROME_SMALL + bump, TEXT_MUTED, text).flex_none()
    };
    Some(match &row.state {
        RowState::Ready { .. } if locked => muted(row.name.clone()).into_any_element(),
        RowState::Ready { problem, .. } => name_field(row, problem.is_some(), bump, cx),
        RowState::Copying => muted("Copying login…".to_owned()).into_any_element(),
        RowState::Added => added_pill(bump).into_any_element(),
        RowState::AlreadyConnected { .. } if row.source == RowSource::ThisComputer => {
            added_pill(bump).into_any_element()
        }
        RowState::Failed(_) if locked => return None,
        RowState::Failed(_) => failed_actions(row, bump, cx).into_any_element(),
        RowState::AlreadyConnected { .. }
        | RowState::SigningIn { .. }
        | RowState::SignInFailed { .. } => sign_in_actions(row, bump, cx).into_any_element(),
    })
}

fn account_row(row: &AccountRow, locked: bool, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let tick_id = format!("accounts-tick-{}", row.id);
    let selector = tick_id.clone();
    let row_id = row.id.clone();
    let tickable = matches!(row.state, RowState::Ready { .. }) && !locked;
    let left = div()
        .id(SharedString::from(tick_id))
        .flex()
        .flex_row()
        .items_center()
        .flex_1()
        .min_w_0()
        .h_full()
        .gap(px(12.0))
        .child(row_lead(&row.state, row.source))
        .child(provider_mark(row.provider, bump))
        .child(row_copy(row, bump))
        .when(tickable, |el| {
            el.debug_selector(move || selector)
                .cursor_pointer()
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| toggle(&row_id, cx)))
        });
    let problem = match &row.state {
        RowState::Ready {
            problem: Some(problem),
            ..
        } => Some(problem.clone()),
        _ => None,
    };
    let selector = format!("accounts-row-{}", row.id);
    div()
        .debug_selector(move || selector)
        .flex()
        .flex_col()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .min_h(px(ROW_H))
                .gap(px(12.0))
                .px(px(16.0))
                .child(left)
                .children(trailing(row, locked, bump, cx)),
        )
        .children(problem.map(|problem| {
            let selector = format!("accounts-problem-{}:{problem}", row.id);
            components::text(theme::size::CHROME_SMALL + bump, STATE_ROSE, problem)
                .debug_selector(move || selector)
                .line_height(px(18.0 + bump))
                .pl(px(TEXT_X))
                .pr(px(16.0))
                .pb(px(12.0))
        }))
}

fn add_another(bump: f32, cx: &mut Context<DesktopSession>) -> Stateful<Div> {
    div()
        .id("accounts-add")
        .debug_selector(|| "accounts-add".to_owned())
        .flex()
        .flex_row()
        .items_center()
        .gap(px(12.0))
        .p(px(16.0))
        .cursor_pointer()
        .hover(|s| s.bg(BG_ELEVATED))
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(px(32.0))
                .rounded(px(8.0))
                .bg(BG_ELEVATED)
                .border_1()
                .border_color(BORDER_CARD)
                .child(components::icon("plus", 14.0, TEXT_BODY)),
        )
        .child(text_pair(
            "Add another account".to_owned(),
            "A second Claude or Codex, for example one for work.".to_owned(),
            TEXT_MUTED,
            bump,
        ))
        .child(components::icon("chevron-right", 14.0, TEXT_TERTIARY))
        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| show_page(StepPage::AddAccount, cx)))
}

fn list_card(rows: Vec<AnyElement>) -> Div {
    let divided = rows.into_iter().enumerate().map(|(at, row)| {
        div()
            .when(at > 0, |el| el.border_t_1().border_color(BORDER_SUBTLE))
            .child(row)
    });
    div()
        .flex()
        .flex_col()
        .rounded(px(14.0))
        .bg(BG_SIDEBAR)
        .border_1()
        .border_color(BORDER_CARD)
        .overflow_hidden()
        .children(divided)
}

pub(super) fn render_accounts(view: &StepView, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let locked = view.stage == Stage::Copying;
    let mut rows: Vec<AnyElement> = view
        .rows
        .iter()
        .map(|row| account_row(row, locked, bump, cx).into_any_element())
        .collect();
    if !locked {
        rows.push(add_another(bump, cx).into_any_element());
    }
    // The compact list for many rows is not built yet, so it is only named here.
    let selector = match view.compact {
        true => "accounts-list-compact",
        false => "accounts-list-roomy",
    };
    list_card(rows).debug_selector(move || selector.to_owned())
}

/// Two empty rows while the search for logins runs.
pub(super) fn render_placeholders() -> Div {
    let bar = |w: f32| div().w(px(w)).h(px(10.0)).rounded(px(4.0)).bg(BG_TONAL);
    let row = || {
        div()
            .flex()
            .flex_row()
            .items_center()
            .h(px(ROW_H))
            .gap(px(12.0))
            .px(px(16.0))
            .child(div().size(px(18.0)).rounded(px(4.0)).bg(BG_TONAL))
            .child(div().size(px(32.0)).rounded(px(8.0)).bg(BG_TONAL))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(bar(72.0))
                    .child(bar(148.0)),
            )
            .into_any_element()
    };
    list_card(vec![row(), row()]).debug_selector(|| "accounts-checking".to_owned())
}
