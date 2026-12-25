//! Step 01 when no login was found: sign in to a provider, or use the terminal.

use std::sync::Arc;

use gpui::{
    ClickEvent, Context, Div, FontWeight, InteractiveElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};

use akort_ui_kit::components;
use akort_ui_kit::theme;
use akort_ui_session::session::DesktopSession;

use super::super::chrome::{BG_SIDEBAR, BORDER_CARD, TEXT_INK, TEXT_MUTED};
use super::actions::sign_in;
use super::add_form::blocker_line;
use super::copy::command_text;
use super::parts::{ButtonLook, provider_mark, sign_in_button, small_button};
use super::provider::ProviderView;
use super::state::check_again;

fn card() -> Div {
    div()
        .flex()
        .rounded(px(14.0))
        .bg(BG_SIDEBAR)
        .border_1()
        .border_color(BORDER_CARD)
}

fn two_lines(title: Div, detail: Option<String>, bump: f32) -> Div {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .gap(px(2.0))
        .child(title)
        .children(detail.map(|detail| {
            components::text(theme::size::CHROME_SMALL + bump, TEXT_MUTED, detail)
                .line_height(px(18.0 + bump))
        }))
}

pub(super) fn render_choices(
    providers: &[Arc<ProviderView>],
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let first_open = providers.iter().position(|provider| provider.can_sign_in());
    let choices = providers.iter().enumerate().map(|(at, provider)| {
        let look = match first_open == Some(at) {
            true => ButtonLook::Primary,
            false => ButtonLook::Raised,
        };
        let key = provider.key.clone();
        let paid = Some(provider.subscription.clone()).filter(|text| !text.is_empty());
        let title = components::text(14.0 + bump, TEXT_INK, provider.label.clone())
            .line_height(px(20.0 + bump))
            .font_weight(FontWeight::SEMIBOLD);
        card()
            .flex_col()
            .flex_1()
            .min_w(px(240.0))
            .gap(px(16.0))
            .p(px(16.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(12.0))
                    .child(provider_mark(provider, 32.0, bump))
                    .child(two_lines(title, paid, bump)),
            )
            .children(blocker_line(provider, bump))
            .child(div().flex().child(sign_in_button(
                provider,
                format!("accounts-sign-in-{}", provider.key),
                format!("Sign in to {}", provider.label),
                look,
                bump,
                cx,
                move |s, cx| sign_in(s, &key, cx),
            )))
    });
    let choices: Vec<Div> = choices.collect();
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap(px(12.0))
        .children(choices)
}

pub(super) fn render_terminal_card(
    commands: &[String],
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let title = components::text(
        theme::size::NODE_TITLE + bump,
        TEXT_INK,
        "Prefer the terminal?",
    )
    .line_height(px(18.0 + bump))
    .font_weight(FontWeight::MEDIUM);
    let how = format!("Sign in with {}, then check again.", command_text(commands));
    line_card(
        "code-xml",
        two_lines(title, Some(how.clone()), bump),
        bump,
        cx,
    )
    .debug_selector(move || format!("accounts-terminal:{how}"))
}

/// Why nothing can be added or was searched, with another try beside it.
pub(super) fn render_notice(notice: &str, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let selector = format!("accounts-notice:{notice}");
    let text = components::text(theme::size::NODE_TITLE + bump, TEXT_INK, notice.to_owned())
        .line_height(px(18.0 + bump))
        .flex_1()
        .min_w_0();
    line_card("info", text, bump, cx).debug_selector(move || selector)
}

fn line_card(icon: &'static str, text: Div, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    card()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(12.0))
        .px(px(16.0))
        .py(px(14.0))
        .child(components::icon(icon, 16.0, TEXT_MUTED))
        .child(text)
        .child(
            small_button(
                "accounts-check-again".to_owned(),
                "Check again".to_owned(),
                ButtonLook::Raised,
                bump,
            )
            .debug_selector(|| "accounts-check-again".to_owned())
            .on_click(cx.listener(|_, _: &ClickEvent, _, cx| check_again(cx))),
        )
}
