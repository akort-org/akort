//! What the roomy and the compact list share: buttons, marks, row texts and row actions.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    ClickEvent, Context, Div, FontWeight, InteractiveElement, IntoElement, ParentElement,
    SharedString, Stateful, StatefulInteractiveElement, Styled, div, px,
};

use akort_ui_kit::components;
use akort_ui_kit::theme::{self, Token};
use akort_ui_session::paste_code_form::{PasteCodeStep, render_paste_code_form};
use akort_ui_session::session::DesktopSession;

use super::super::chrome::{
    BG_ELEVATED, BG_TONAL, BORDER_CARD, BRAND_PRIMARY, STATE_ROSE, STATE_RUNNING, STATE_WAITING,
    STATUS_POSITIVE, TEXT_INK, TEXT_MUTED, TEXT_TERTIARY,
};
use super::actions::{change_refused_name, copy_rows, sign_in_instead};
use super::copy::failure_sentence;
use super::model::{AccountRow, RowSource, RowState};
use super::provider::ProviderView;
use super::state::check_again;

/// Past the padding and the mark of a row; its text starts too far right for a form in the smallest window.
const FORM_X: f32 = 46.0;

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

pub(super) fn provider_mark(provider: &ProviderView, size: f32, bump: f32) -> Div {
    let mark = &provider.mark;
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
            components::mono(12.0 + bump, mark.text, mark.letters.clone())
                .font_weight(FontWeight::MEDIUM),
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
    let provider = &row.provider.account_label;
    let title = match row.source {
        RowSource::SignIn if row.state != RowState::Added => format!("{provider}, {}", row.name),
        _ => provider.clone(),
    };
    let detail = match &row.state {
        RowState::Ready { .. } => "Signed in on this computer".to_owned(),
        RowState::Copying | RowState::Added => row.name.clone(),
        RowState::Failed(failure) => {
            let failure = failure_sentence(*failure);
            let blocker = row.provider.login_blocker.iter();
            blocker.fold(failure.to_owned(), |text, blocker| {
                format!("{text} {blocker}")
            })
        }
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
        RowState::SigningIn { opening: false } => match row.code_step {
            Some(step) => step.text().to_owned(),
            None => "Finish signing in in your browser.".to_owned(),
        },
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
    let (provider, name) = (row.provider.key.clone(), row.name.clone());
    let dismissed = provider.clone();
    let signing_in = matches!(row.state, RowState::SigningIn { .. });
    let id = row.sign_in_account().to_owned();
    let dismiss = small_button(
        format!("accounts-dismiss-{}", row.id),
        "Dismiss".to_owned(),
        ButtonLook::Ghost,
        bump,
    )
    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
        s.dismiss_named_sign_in(&dismissed, &id, cx);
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
    // The host refuses a second sign-in while one waits for its code.
    if row.code_step.is_some() {
        return actions().child(dismiss);
    }
    let again = sign_in_button(
        &row.provider,
        format!("accounts-sign-in-{}", row.id),
        "Start again".to_owned(),
        ButtonLook::Raised,
        bump,
        cx,
        move |s, cx| s.start_named_sign_in(&provider, &name, cx),
    );
    actions().when(!signing_in, |el| el.child(dismiss)).when(
        !matches!(row.state, RowState::SigningIn { opening: true }),
        |el| el.child(again),
    )
}

/// Where the code of the row's sign-in is pasted, while it waits for one.
pub(super) fn code_form(
    session: &DesktopSession,
    row: &AccountRow,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<Div> {
    let (provider, account) = (&row.provider.key, row.sign_in_account());
    (row.code_step == Some(PasteCodeStep::AwaitingCode))
        .then(|| render_paste_code_form(session, provider, account, bump, cx))
        .map(|form| form.pl(px(FORM_X)).pr(px(16.0)).pb(px(16.0)))
}

/// Starts a sign-in, unless the host cannot open one for `provider` now.
pub(super) fn sign_in_button(
    provider: &ProviderView,
    id: String,
    label: String,
    look: ButtonLook,
    bump: f32,
    cx: &mut Context<DesktopSession>,
    start: impl Fn(&mut DesktopSession, &mut Context<DesktopSession>) + 'static,
) -> Stateful<Div> {
    if !provider.can_sign_in() {
        return small_button(id, label, ButtonLook::Off, bump);
    }
    // The second click of a double click must not start it again.
    small_button(id, label, look, bump).on_click(cx.listener(
        move |s, event: &ClickEvent, _, cx| {
            if event.click_count() < 2 {
                start(s, cx);
            }
        },
    ))
}

/// Asks for a new search; off while one runs.
pub(super) fn check_again_button(
    searching: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Stateful<Div> {
    let look = match searching {
        true => ButtonLook::Off,
        false => ButtonLook::Raised,
    };
    let (id, label) = ("accounts-check-again", "Check again");
    small_button(id.to_owned(), label.to_owned(), look, bump).when(!searching, |el| {
        el.on_click(cx.listener(|s, _: &ClickEvent, _, cx| check_again(s, cx)))
    })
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
        .child(sign_in_button(
            &row.provider,
            format!("accounts-sign-in-{}", row.id),
            "Sign in".to_owned(),
            ButtonLook::Ghost,
            bump,
            cx,
            move |s, cx| sign_in_instead(s, &sign_in_id, cx),
        ))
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
