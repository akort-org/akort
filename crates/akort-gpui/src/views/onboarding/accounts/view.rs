//! Lays Step 01 out: title, the list or what stands in for it, and the one main button.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, ClickEvent, Context, Div, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};

use crate::components;
use crate::session::DesktopSession;
use crate::theme;

use super::super::chrome::{TEXT_MUTED, TEXT_TERTIARY, footer_bar, primary_cta_btn, quiet_cta_btn};
use super::super::shell::{StepContent, step_head};
use super::actions::{copy_ticked, open_next_step};
use super::add_page::render_add_page;
use super::copy::{ButtonAction, ButtonKind, Stage, StepView};
use super::empty::{render_choices, render_terminal_card};
use super::list::{render_accounts, render_placeholders};
use super::state::{StepPage, step};

fn note_line(note: &str, bump: f32) -> Div {
    let selector = format!("accounts-note:{note}");
    div()
        .debug_selector(move || selector)
        .flex()
        .flex_row()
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
        ButtonKind::Primary => primary_cta_btn("accounts-continue", label, true, bump),
        ButtonKind::Off => primary_cta_btn("accounts-continue", label, false, bump),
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

pub(in crate::views::onboarding) fn render_step_accounts(
    view: &StepView,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> StepContent {
    if step(cx).page == StepPage::AddAccount {
        return render_add_page(bump, cx);
    }
    let body = div().flex().flex_col().gap(px(20.0));
    let body = match view.stage {
        Stage::Checking => body.child(render_placeholders()),
        Stage::Empty => body
            .child(render_choices(bump, cx))
            .child(render_terminal_card(bump, cx)),
        Stage::SigningIn => body
            .child(render_accounts(view, bump, cx))
            .child(render_terminal_card(bump, cx)),
        Stage::Copying | Stage::Failed | Stage::Found | Stage::Returning => {
            body.child(render_accounts(view, bump, cx))
        }
    };
    StepContent {
        head: step_head(&view.title, &view.subtitle, bump),
        body: body.children(view.note.as_deref().map(|note| note_line(note, bump))),
        foot: render_foot(view, bump, cx),
        scroll_id: "accounts-scroll",
    }
}
