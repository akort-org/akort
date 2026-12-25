//! The roomy account list of Step 01: one 64 px row per account and the row that adds another.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, ClickEvent, Context, Div, Focusable as _, FontWeight, InteractiveElement,
    IntoElement, ParentElement, SharedString, Stateful, StatefulInteractiveElement, Styled, div,
    px,
};

use akort_ui_kit::components;
use akort_ui_kit::theme::{self, Token};
use akort_ui_session::session::DesktopSession;

use super::super::chrome::{
    BG_ELEVATED, BG_SIDEBAR, BG_TONAL, BORDER_CARD, BORDER_PRIMARY, BORDER_SUBTLE, STATE_ROSE,
    TEXT_BODY, TEXT_INK, TEXT_MUTED, TEXT_TERTIARY,
};
use super::actions::{open_add_form, toggle};
use super::copy::{Stage, StepView, either};
use super::model::{AccountRow, RowSource, RowState};
use super::parts::{
    added_pill, check_again_button, code_form, failed_actions, provider_mark, row_lead, row_text,
    sign_in_actions,
};
use super::state::name_input;

const ROW_H: f32 = 64.0;
/// Where the text of a row starts: its padding, mark, glyph and the gaps between them.
const TEXT_X: f32 = 90.0;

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

fn account_row(
    session: &DesktopSession,
    row: &AccountRow,
    locked: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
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
        .child(provider_mark(&row.provider, 32.0, bump))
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
        .children(code_form(session, row, bump, cx))
}

fn add_another(view: &StepView, bump: f32, cx: &mut Context<DesktopSession>) -> Stateful<Div> {
    let labels: Vec<String> = view.sign_ins.iter().map(|p| p.label.clone()).collect();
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
            format!("A second {}, for example one for work.", either(&labels)),
            TEXT_MUTED,
            bump,
        ))
        .child(components::icon("chevron-right", 14.0, TEXT_TERTIARY))
        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| open_add_form(cx)))
}

/// The row that adds an account, with another search beside it.
fn last_row(add: Option<Stateful<Div>>, check: Option<Stateful<Div>>) -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_end()
        .min_h(px(ROW_H))
        .children(add.map(|add| add.flex_1().min_w_0()))
        .children(check.map(|check| div().flex_none().px(px(16.0)).child(check)))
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

pub(super) fn render_accounts(
    session: &DesktopSession,
    view: &StepView,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let locked = view.stage == Stage::Copying;
    let mut rows: Vec<AnyElement> = view
        .rows
        .iter()
        .map(|row| account_row(session, row, locked, bump, cx).into_any_element())
        .collect();
    let add = (!locked && view.can_add()).then(|| add_another(view, bump, cx));
    let check = view
        .list_checks_again()
        .then(|| check_again_button(view.searching, bump, cx));
    if add.is_some() || check.is_some() {
        rows.push(last_row(add, check).into_any_element());
    }
    list_card(rows).debug_selector(|| "accounts-list-roomy".to_owned())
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
