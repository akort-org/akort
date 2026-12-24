//! Step 01 when no login was found: sign in to Claude or Codex, or use the terminal.

use gpui::{
    ClickEvent, Context, Div, FontWeight, InteractiveElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};

use akort_ui_kit::components;
use akort_ui_kit::theme;
use akort_ui_session::session::DesktopSession;

use super::super::chrome::{BG_SIDEBAR, BORDER_CARD, TEXT_INK, TEXT_MUTED};
use super::actions::sign_in;
use super::parts::{ButtonLook, provider_mark, small_button};
use super::provider::Provider;
use super::state::check_again;

pub(super) const FEATURED: [Provider; 2] = [Provider::Claude, Provider::Codex];

fn card() -> Div {
    div()
        .flex()
        .rounded(px(14.0))
        .bg(BG_SIDEBAR)
        .border_1()
        .border_color(BORDER_CARD)
}

fn two_lines(title: Div, detail: &'static str, bump: f32) -> Div {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .gap(px(2.0))
        .child(title)
        .child(
            components::text(theme::size::CHROME_SMALL + bump, TEXT_MUTED, detail)
                .line_height(px(18.0 + bump)),
        )
}

pub(super) fn render_choices(bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let choices = FEATURED.into_iter().enumerate().map(|(at, provider)| {
        let look = match at {
            0 => ButtonLook::Primary,
            _ => ButtonLook::Raised,
        };
        let title = components::text(14.0 + bump, TEXT_INK, provider.label())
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
                    .child(two_lines(title, provider.subscription(), bump)),
            )
            .child(
                div().flex().child(
                    small_button(
                        format!("accounts-sign-in-{}", provider.key()),
                        format!("Sign in to {}", provider.label()),
                        look,
                        bump,
                    )
                    // The second click of a double click must not start it again.
                    .on_click(cx.listener(
                        move |s, event: &ClickEvent, _, cx| {
                            if event.click_count() < 2 {
                                sign_in(s, provider, cx);
                            }
                        },
                    )),
                ),
            )
    });
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap(px(12.0))
        .children(choices)
}

pub(super) fn render_terminal_card(bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let title = components::text(
        theme::size::NODE_TITLE + bump,
        TEXT_INK,
        "Prefer the terminal?",
    )
    .line_height(px(18.0 + bump))
    .font_weight(FontWeight::MEDIUM);
    card()
        .flex_row()
        .items_center()
        .gap(px(12.0))
        .px(px(16.0))
        .py(px(14.0))
        .child(components::icon("code-xml", 16.0, TEXT_MUTED))
        .child(two_lines(
            title,
            "Sign in with the claude or codex command, then check again.",
            bump,
        ))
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
