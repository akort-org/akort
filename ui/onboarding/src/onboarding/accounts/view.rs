//! Lays Step 01 out: title, the list or what stands in for it, and the one main button.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, ClickEvent, Context, Div, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, canvas, div, px,
};

use akort_ui_kit::components;
use akort_ui_kit::theme;
use akort_ui_session::paste_code_form::{PasteCodeStep, keep_code_fields};
use akort_ui_session::session::DesktopSession;

use super::super::chrome::{TEXT_MUTED, TEXT_TERTIARY, footer_bar, quiet_cta_btn};
use super::super::shell::{StepContent, step_head};
use super::actions::{copy_ticked, open_next_step};
use super::add_form::render_add_form;
use super::compact::render_compact;
use super::copy::{ButtonAction, ButtonKind, Stage, StepView};
use super::empty::{render_choices, render_notice, render_terminal_card};
use super::list::{render_accounts, render_placeholders};
use super::state::step;

/// Room for the notes under the compact list, which has the rest of the page.
const NOTES_MAX_H: f32 = 96.0;

fn render_notes(notes: &[String], own_scroll: bool, bump: f32) -> Option<AnyElement> {
    if notes.is_empty() {
        return None;
    }
    let lines = div()
        .id("accounts-notes")
        .debug_selector(|| "accounts-notes".to_owned())
        .flex()
        .flex_col()
        .flex_none()
        .gap(px(8.0))
        .children(notes.iter().map(|note| note_line(note, bump)));
    let lines = lines.when(own_scroll, |el| {
        el.max_h(px(NOTES_MAX_H)).overflow_y_scroll()
    });
    Some(lines.into_any_element())
}

fn note_line(note: &str, bump: f32) -> Div {
    let selector = format!("accounts-note:{note}");
    div()
        .debug_selector(move || selector)
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(8.0))
        .px(px(4.0))
        .child(components::icon("info", 14.0, TEXT_TERTIARY))
        .child(
            components::text(
                theme::size::CHROME_SMALL + bump,
                TEXT_MUTED,
                note.to_owned(),
            )
            .line_height(px(18.0 + bump))
            .flex_1()
            .min_w_0(),
        )
}

fn main_button(view: &StepView, bump: f32, cx: &mut Context<DesktopSession>) -> AnyElement {
    let button = &view.button;
    let label = button.label.clone();
    let selector = format!("accounts-continue:{label}");
    // The outer box only names the label for tests; the button inside it takes the click.
    let el = match button.kind {
        ButtonKind::Primary => {
            components::large_primary_button("accounts-continue", label, true, bump)
        }
        ButtonKind::Off => {
            components::large_primary_button("accounts-continue", label, false, bump)
        }
        ButtonKind::Quiet => quiet_cta_btn("accounts-continue", label, bump),
    };
    let action = button.action;
    let el = el.debug_selector(|| "accounts-continue".to_owned()).when(
        button.kind != ButtonKind::Off,
        |el| {
            el.on_click(cx.listener(move |s, _: &ClickEvent, _, cx| match action {
                ButtonAction::CopyTicked => copy_ticked(s, cx),
                ButtonAction::NextStep => open_next_step(s, cx),
            }))
        },
    );
    div()
        .debug_selector(move || selector)
        .child(el)
        .into_any_element()
}

fn render_foot(view: &StepView, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let selector = format!("accounts-footer:{}", view.footer);
    let left = components::text(
        theme::size::CHROME_SMALL + bump,
        TEXT_MUTED,
        view.footer.clone(),
    )
    .debug_selector(move || selector)
    .into_any_element();
    footer_bar(left, main_button(view, bump, cx))
}

/// Gives the keyboard to what asked for it, which needs the window.
fn focus_requests() -> impl IntoElement {
    canvas(
        |_, _, _| (),
        |_, _, window, cx| {
            if let Some(focus) = step(cx).focus_next.take() {
                window.defer(cx, move |window, cx| window.focus(&focus, cx));
            }
        },
    )
    .absolute()
    .size_0()
}

fn column() -> Div {
    div().flex().flex_col().gap(px(20.0))
}

/// The open sign-ins and what else can be done meanwhile.
fn render_signing_in(
    view: &StepView,
    accounts: Div,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let below = match &view.notice {
        Some(text) => render_notice(text, view.searching, bump, cx),
        None => render_terminal_card(&view.commands, view.searching, bump, cx),
    };
    column().child(accounts).child(below)
}

pub(in crate::onboarding) fn render_step_accounts(
    session: &DesktopSession,
    view: &StepView,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> StepContent {
    let waiting = view
        .rows
        .iter()
        .filter(|row| view.adding.is_none() && row.code_step == Some(PasteCodeStep::AwaitingCode));
    keep_code_fields(
        |provider, account| {
            let mut waiting = waiting.clone();
            waiting.any(|row| *row.provider.key == *provider && row.sign_in_account() == account)
        },
        cx,
    );
    if let Some(provider) = &view.adding {
        let mut content = render_add_form(session, view, bump, provider, cx);
        content.head = content.head.child(focus_requests());
        return content;
    }
    let accounts = |cx: &mut Context<DesktopSession>| match view.compact {
        true => render_compact(session, view, bump, cx),
        false => render_accounts(session, view, bump, cx),
    };
    let body = column();
    let notice = view.notice.as_deref();
    let body = match view.stage {
        Stage::Checking => body.child(render_placeholders()),
        Stage::Empty => {
            body.child(render_choices(&view.sign_ins, bump, cx))
                .child(render_terminal_card(
                    &view.commands,
                    view.searching,
                    bump,
                    cx,
                ))
        }
        Stage::SigningIn => render_signing_in(view, accounts(cx), bump, cx),
        Stage::NotSearched => body
            .children(notice.map(|text| render_notice(text, view.searching, bump, cx)))
            .child(render_choices(&view.sign_ins, bump, cx)),
        Stage::Copying | Stage::Failed | Stage::Found | Stage::Returning | Stage::Blocked => body
            .when(!view.rows.is_empty(), |el| el.child(accounts(cx)))
            .children(notice.map(|text| render_notice(text, view.searching, bump, cx))),
    };
    let own_scroll = view.compact && view.stage != Stage::Checking;
    // The form for a code leaves the note under the list no room at the usual distance.
    let holds_form = !view.compact && waiting.clone().next().is_some();
    let body = body.when(holds_form, |el| el.gap(px(12.0)));
    StepContent {
        head: step_head(&view.title, &view.subtitle, bump).child(focus_requests()),
        body: body
            .children(render_notes(&view.notes, own_scroll, bump))
            // The long list ends as far above the footer as the design draws it.
            .when(own_scroll, |el| el.pb(px(20.0))),
        foot: render_foot(view, bump, cx),
        scroll_id: (!own_scroll).then_some("accounts-scroll"),
    }
}
