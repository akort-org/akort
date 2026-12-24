//! Lays Step 01 out: title, the list or what stands in for it, and the one main button.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, ClickEvent, Context, Div, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, canvas, div, px,
};

use akort_ui_kit::components;
use akort_ui_kit::theme;
use akort_ui_session::session::DesktopSession;

use super::super::chrome::{TEXT_MUTED, TEXT_TERTIARY, footer_bar, quiet_cta_btn};
use super::super::shell::{StepContent, step_head};
use super::actions::{copy_ticked, open_next_step};
use super::add_form::render_add_form;
use super::compact::render_compact;
use super::copy::{ButtonAction, ButtonKind, Stage, StepView};
use super::empty::{render_choices, render_terminal_card};
use super::list::{render_accounts, render_placeholders};
use super::state::step;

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

pub(in crate::onboarding) fn render_step_accounts(
    session: &DesktopSession,
    view: &StepView,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> StepContent {
    if view.is_adding() {
        let mut content = render_add_form(session, view, bump, cx);
        content.head = content.head.child(focus_requests());
        return content;
    }
    let accounts = |cx: &mut Context<DesktopSession>| match view.compact {
        true => render_compact(view, bump, cx),
        false => render_accounts(view, bump, cx),
    };
    let body = div().flex().flex_col().gap(px(20.0));
    let body = match view.stage {
        Stage::Checking => body.child(render_placeholders()),
        Stage::Empty => body
            .child(render_choices(bump, cx))
            .child(render_terminal_card(bump, cx)),
        Stage::SigningIn => body
            .child(accounts(cx))
            .child(render_terminal_card(bump, cx).flex_none()),
        Stage::Copying | Stage::Failed | Stage::Found | Stage::Returning => {
            body.child(accounts(cx))
        }
    };
    let own_scroll = view.compact && view.stage != Stage::Checking;
    StepContent {
        head: step_head(&view.title, &view.subtitle, bump).child(focus_requests()),
        body: body
            .children(view.note.as_deref().map(|note| note_line(note, bump)))
            // The long list ends as far above the footer as the design draws it.
            .when(own_scroll, |el| el.pb(px(20.0))),
        foot: render_foot(view, bump, cx),
        scroll_id: (!own_scroll).then_some("accounts-scroll"),
    }
}
