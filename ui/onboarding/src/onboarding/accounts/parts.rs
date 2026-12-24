//! What the roomy and the compact list share: buttons, marks, row texts and row actions.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    ClickEvent, Context, Div, FontWeight, InteractiveElement, IntoElement, ParentElement,
    SharedString, Stateful, StatefulInteractiveElement, Styled, div, px,
};

use akort_ui_kit::components;
use akort_ui_kit::theme::{self, Token};
use akort_ui_session::session::DesktopSession;

use super::super::chrome::{
    BG_ELEVATED, BG_TONAL, BORDER_CARD, BRAND_PRIMARY, STATE_ROSE, STATE_RUNNING, STATE_WAITING,
    STATUS_POSITIVE, TEXT_INK, TEXT_MUTED, TEXT_TERTIARY,
};
use super::actions::{change_refused_name, copy_rows, sign_in_instead};
use super::copy::failure_sentence;
use super::model::{AccountRow, RowSource, RowState, SIGN_IN_ROW};
use super::provider::Provider;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ButtonLook {
    Primary,
    Raised,
    Ghost,
    /// Cannot be pressed now.
    Off,
}

impl ButtonLook {
    const fn color(self) -> Token {
        match self {
            Self::Primary => theme::ON_PRIMARY,
            Self::Raised => TEXT_INK,
            Self::Ghost | Self::Off => TEXT_MUTED,
        }
    }
}

/// A 28 px button that tests find by its id.
pub(super) fn small_button(
    id: String,
    label: String,
    look: ButtonLook,
    bump: f32,
) -> Stateful<Div> {
    let text = components::text(theme::size::CHROME + bump, look.color(), label);
    button_frame(id, look).child(text)
}

/// The same button with an icon before its label.
pub(super) fn icon_button(
    id: &'static str,
    icon: &'static str,
    label: &'static str,
    look: ButtonLook,
    bump: f32,
) -> Stateful<Div> {
    button_frame(id.to_owned(), look)
        .gap(px(6.0))
        .child(components::icon(icon, 12.0, look.color()))
        .child(components::text(
            theme::size::CHROME + bump,
            look.color(),
            label,
        ))
}

fn button_frame(id: String, look: ButtonLook) -> Stateful<Div> {
    let selector = id.clone();
    let pad = if look == ButtonLook::Ghost { 8.0 } else { 12.0 };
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
        .when(look != ButtonLook::Off, |el| el.cursor_pointer());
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
        ButtonLook::Off => base.bg(BG_ELEVATED),
    }
}

pub(super) fn provider_mark(provider: Provider, size: f32, bump: f32) -> Div {
    let mark = provider.mark();
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(size))
        .rounded(px(if size < 32.0 { 6.0 } else { 8.0 }))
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

pub(super) fn row_lead(state: &RowState, source: RowSource) -> Div {
    match state {
        RowState::Ready { ticked, .. } => components::checkbox(*ticked),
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
        RowState::SignInFailed { reason, .. } => reason.clone(),
    };
    (title, detail)
}

pub(super) fn added_pill(bump: f32) -> Div {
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

pub(super) fn sign_in_actions(
    row: &AccountRow,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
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
    if matches!(row.state, RowState::SignInFailed { at_name: true, .. }) {
        let row_id = row.id.clone();
        let change = small_button(
            format!("accounts-change-name-{}", row.id),
            "Change name".to_owned(),
            ButtonLook::Raised,
            bump,
        )
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            change_refused_name(s, &row_id, cx);
        }));
        return actions().child(dismiss).child(change);
    }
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

pub(super) fn failed_actions(row: &AccountRow, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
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
