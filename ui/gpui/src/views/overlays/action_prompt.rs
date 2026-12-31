//! Action prompts drawn over the page: a floating banner and a dialog.

use gpui::{
    AnyElement, ClickEvent, Context, Div, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, SharedString, Stateful, StatefulInteractiveElement, Styled, div, px,
};

use akort_client::RecoveryBanner;
use akort_ui_kit::components::{self, Tone};
use akort_ui_kit::layout::LayoutRects;
use akort_ui_kit::theme::{self, radius};
use akort_ui_session::session::DesktopSession;
use akort_ui_work::needs_you::request_id;

use super::overlay_keycap;
use crate::v1;

const BANNER_W: f32 = 560.0;
const BANNER_TEXT_MAX_H: f32 = 240.0;
/// Window height always left for the banner, over the recovery drawer if need be.
const BANNER_RESERVED_H: f32 = 140.0;
const BANNER_MIN_H: f32 = 96.0;
const MODAL_W: f32 = 520.0;
/// Window height kept free for the dialog's header, buttons and margins.
const MODAL_CHROME_H: f32 = 240.0;

const RECOVERY_HEAD_H: f32 = 42.0;
const RECOVERY_DRAWER_BASE_H: f32 = 46.0;
const RECOVERY_ROW_H: f32 = 30.0;
const RECOVERY_MAX_ROWS: u64 = 6;

pub(crate) fn prompt_severity(prompt: &v1::ActionPromptBody) -> (&'static str, Tone) {
    let severity = prompt.severity.map(v1::PromptSeverity::try_from);
    match severity {
        Some(Ok(v1::PromptSeverity::Info)) => ("Info", Tone::Info),
        Some(Ok(v1::PromptSeverity::Warning)) => ("Warning", Tone::Warn),
        Some(Ok(v1::PromptSeverity::Error)) => ("Error", Tone::Danger),
        Some(Ok(v1::PromptSeverity::ActionRequired)) => ("Action required", Tone::Warn),
        None | Some(Err(_)) => {
            tracing::warn!(
                dedup_key = %prompt.dedup_key,
                severity = ?prompt.severity,
                "action prompt has no known severity; shown as a plain request"
            );
            ("Request", Tone::Warn)
        }
    }
}

/// Upper bound of the recovery banner's height, which its own rows decide.
fn recovery_height(banner: &RecoveryBanner, drawer_open: bool) -> f32 {
    if !drawer_open {
        return RECOVERY_HEAD_H;
    }
    let rows = banner.total_leads.clamp(1, RECOVERY_MAX_ROWS) as f32;
    RECOVERY_HEAD_H + RECOVERY_DRAWER_BASE_H + rows * RECOVERY_ROW_H
}

/// Top and height limit of the banner, placed `below` the chrome but kept inside the window.
fn banner_placement(window_h: f32, chrome_bottom: f32, below: f32) -> (f32, f32) {
    let highest = chrome_bottom + 8.0;
    let lowest = (window_h - BANNER_RESERVED_H).max(highest);
    let top = (highest + below).min(lowest).round();
    (top, (window_h - top - 8.0).max(BANNER_MIN_H))
}

fn dismiss_button(
    id: &'static str,
    req_id: &str,
    cx: &mut Context<DesktopSession>,
) -> Stateful<Div> {
    let req_id = req_id.to_owned();
    components::icon_button(id, "x", false)
        .debug_selector(move || id.to_owned())
        .tooltip(components::text_tooltip("Hide; it stays in Needs you"))
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            cx.stop_propagation();
            s.dismiss_action_prompt_overlay(&req_id, cx);
        }))
}

fn action_button(
    surface: &str,
    req_id: &str,
    action: &v1::PromptAction,
    cx: &mut Context<DesktopSession>,
) -> Stateful<Div> {
    let selector = format!("action-prompt-{surface}-btn-{req_id}-{}", action.action_id);
    let id = SharedString::from(selector.clone());
    let label = action.label.clone();
    let button = match action.style.map(v1::PromptActionStyle::try_from) {
        Some(Ok(v1::PromptActionStyle::Primary)) => components::primary_button(id, label),
        Some(Ok(v1::PromptActionStyle::Secondary)) => components::secondary_button(id, label),
        Some(Ok(v1::PromptActionStyle::Danger)) => components::danger_button(id, label),
        Some(Ok(v1::PromptActionStyle::Ghost)) => components::ghost_button(id, label),
        None | Some(Err(_)) => {
            tracing::warn!(
                req_id,
                action_id = %action.action_id,
                style = ?action.style,
                "action prompt button has no known style; shown as secondary"
            );
            components::secondary_button(id, label)
        }
    };
    let req_id = req_id.to_owned();
    let action = action.clone();
    button
        .debug_selector(move || selector)
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            cx.stop_propagation();
            s.execute_action_prompt_action(&req_id, &action, cx);
        }))
}

fn action_row(
    surface: &str,
    req_id: &str,
    prompt: &v1::ActionPromptBody,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let mut row = div()
        .flex()
        .flex_row()
        .flex_none()
        .flex_wrap()
        .items_center()
        .gap(px(8.0));
    for action in &prompt.actions {
        row = row.child(action_button(surface, req_id, action, cx));
    }
    row
}

fn detail_row(detail: &v1::PromptDetail, bump: f32) -> Div {
    let size = theme::size::CHROME_SMALL + bump;
    let value = detail.value.clone();
    let value = if detail.monospace {
        components::mono(theme::size::MONO_LOG + bump, theme::BODY, value)
    } else {
        components::text(size, theme::BODY, value)
    };
    div()
        .flex()
        .flex_row()
        .items_start()
        .gap(px(10.0))
        .child(
            components::text(size, theme::MUTED, detail.label.clone())
                .flex_none()
                .w(px(120.0)),
        )
        .child(value.flex_1().min_w_0())
}

/// Body and details; scrolls by itself once taller than `max_h`.
fn prompt_text(
    id: &'static str,
    prompt: &v1::ActionPromptBody,
    max_h: f32,
    bump: f32,
) -> Stateful<Div> {
    let mut content = div()
        .id(id)
        .flex()
        .flex_col()
        .gap(px(6.0))
        .max_h(px(max_h))
        .overflow_y_scroll()
        .child(
            components::text(
                theme::size::NODE_TITLE + bump,
                theme::BODY,
                prompt.body.clone(),
            )
            .flex_none(),
        );
    for detail in &prompt.details {
        content = content.child(detail_row(detail, bump).flex_none());
    }
    content
}

fn heading(prompt: &v1::ActionPromptBody, bump: f32) -> Div {
    let (label, tone) = prompt_severity(prompt);
    div()
        .flex()
        .flex_row()
        .flex_1()
        .min_w_0()
        .items_center()
        .gap(px(8.0))
        .child(components::state_pill_scaled(
            label,
            tone.fg(),
            tone.fill(),
            bump,
        ))
        .child(
            components::text(
                theme::size::NODE_TITLE + bump,
                theme::INK,
                prompt.title.clone(),
            )
            .flex_1()
            .min_w_0()
            .font_weight(FontWeight::SEMIBOLD),
        )
}

/// `recovery` is the recovery banner on screen, which this one is placed below.
pub(super) fn render_action_prompt_banner(
    session: &DesktopSession,
    layout: &LayoutRects,
    recovery: Option<&RecoveryBanner>,
    covers: &super::Covers,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let request = session.shown_prompt_banner()?;
    let Some(v1::owner_request::Body::ActionPrompt(prompt)) = request.body.as_ref() else {
        return None;
    };
    let req_id = request_id(request);
    let bump = layout.type_bump;
    let (_, tone) = prompt_severity(prompt);
    let w = BANNER_W.min((layout.window.w - 24.0).max(320.0));
    let x = (layout.window.w - w - 16.0).max(8.0).round();
    let below = recovery.map_or(0.0, |banner| {
        recovery_height(banner, session.open_recovery_drawer_id().is_some()) + 8.0
    });
    let (y, max_h) = banner_placement(layout.window.h, layout.chrome.bottom(), below);

    let card = div()
        .id("action-prompt-banner-card")
        .max_h(px(max_h))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .w_full()
        .gap(px(8.0))
        .px(px(12.0))
        .py(px(10.0))
        .rounded(px(radius::INPUT))
        .bg(theme::PANEL)
        .border_1()
        .border_color(tone.fg().alpha(0.5))
        .shadow_lg()
        .child(
            div()
                .flex()
                .flex_row()
                .flex_none()
                .items_center()
                .gap(px(8.0))
                .child(heading(prompt, bump))
                .child(dismiss_button("action-prompt-banner-dismiss", &req_id, cx)),
        )
        .child(prompt_text(
            "action-prompt-banner-text",
            prompt,
            BANNER_TEXT_MAX_H,
            bump,
        ))
        .child(action_row("banner", &req_id, prompt, cx));

    Some(
        div()
            .id("action-prompt-banner")
            .debug_selector(|| "action-prompt-banner".to_owned())
            .absolute()
            .left(px(x))
            .top(px(y))
            .w(px(w))
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .child(card)
            .child(covers.probe())
            .into_any_element(),
    )
}

pub(super) fn render_action_prompt_modal(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let (request, prompt) = session.active_action_prompt_modal()?;
    let req_id = request_id(&request);
    let bump = layout.type_bump;
    let w = MODAL_W.min((layout.window.w - 48.0).max(320.0));
    let text_max_h = (layout.window.h - MODAL_CHROME_H).max(80.0);

    let header = div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(8.0))
        .min_h(px(42.0))
        .px(px(16.0))
        .py(px(6.0))
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(heading(&prompt, bump))
        .child(overlay_keycap("Esc"))
        .child(dismiss_button("action-prompt-modal-dismiss", &req_id, cx));

    let dialog = components::l6_surface()
        .id("action-prompt-modal")
        .debug_selector(|| "action-prompt-modal".to_owned())
        .key_context("ActionPromptModal")
        .flex()
        .flex_col()
        .w(px(w))
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .child(header)
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(16.0))
                .p(px(16.0))
                .child(prompt_text(
                    "action-prompt-modal-text",
                    &prompt,
                    text_max_h,
                    bump,
                ))
                .child(action_row("modal", &req_id, &prompt, cx).justify_end()),
        );

    Some(
        components::scrim("action-prompt-modal-scrim", theme::SCRIM_ALPHA)
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                s.dismiss_action_prompt_overlay(&req_id, cx);
            }))
            .child(dialog)
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHROME_BOTTOM: f32 = 44.0;

    #[test]
    fn banner_stays_in_the_smallest_window_under_a_full_recovery_drawer() {
        let below = RECOVERY_HEAD_H
            + RECOVERY_DRAWER_BASE_H
            + RECOVERY_MAX_ROWS as f32 * RECOVERY_ROW_H
            + 8.0;
        let (top, max_h) = banner_placement(320.0, CHROME_BOTTOM, below);
        assert_eq!((top, max_h), (180.0, 132.0));
        assert!(top + max_h <= 320.0);
    }

    #[test]
    fn banner_sits_below_the_recovery_banner_when_there_is_room() {
        let (top, max_h) = banner_placement(900.0, CHROME_BOTTOM, 276.0);
        assert_eq!((top, max_h), (328.0, 564.0));
        assert_eq!(banner_placement(320.0, CHROME_BOTTOM, 0.0).0, 52.0);
    }

    #[test]
    fn banner_never_covers_the_chrome() {
        let (top, max_h) = banner_placement(120.0, CHROME_BOTTOM, 276.0);
        assert_eq!((top, max_h), (52.0, BANNER_MIN_H));
    }
}
