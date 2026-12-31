//! The Command Center trigger button in the 40px header.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, ClickEvent, Context, Entity, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};

use akort_ui_kit::components;
use akort_ui_kit::shortcuts::shift_chord;
use akort_ui_kit::theme::{self, Token, radius};
use akort_ui_session::command_center::{Headline, Pulse};
use akort_ui_session::session::{CommandCenterView, DesktopSession, ManagementView};

use crate::views::shell::ShellUiState;

pub(crate) const TRIGGER_H: f32 = 28.0;
pub(crate) const TRIGGER_GAP: f32 = 12.0;
pub(crate) const HEADLINE_MIN_HEADER_W: f32 = 1200.0;
pub(crate) const HEADLINE_MAX_W: f32 = 160.0;

const BORDER_W: f32 = 2.0;
const OUTER_PX_CHIP: f32 = 4.0;
const OUTER_PX_WORK_ONLY: f32 = 8.0;
const OUTER_GAP: f32 = 6.0;
const DIVIDER_W: f32 = 1.0;
const DIVIDER_H: f32 = 14.0;
const DIVIDER_STEP: f32 = OUTER_GAP + DIVIDER_W + OUTER_GAP;
const SEGMENT_H: f32 = 20.0;
const CHIP_PX: f32 = 6.0;
const CHIP_GAP: f32 = 4.0;
const WORK_PX: f32 = 4.0;
const WORK_GAP: f32 = 4.0;
const HEADLINE_GAP: f32 = 6.0;
const ICON_SIZE: f32 = 13.0;
const DOT_SIZE: f32 = 7.0;
const MONO_CHAR_EM: f32 = 0.62;
const HEADLINE_SLACK_PX: f32 = 0.5;

// Inter-Regular advance widths in thousandths of an em for printable ASCII (0x20..=0x7E).
#[rustfmt::skip]
const INTER_ASCII_EM_X1000: [u16; 95] = [
    282, 288, 466, 634, 642, 982, 645, 300, 365, 365, 501, 662, 289, 460, 289, 361,
    631, 407, 610, 618, 646, 594, 621, 566, 619, 621, 289, 302, 662, 662, 662, 512,
    966, 690, 655, 731, 722, 602, 591, 747, 744, 269, 571, 672, 566, 904, 754, 765,
    639, 765, 644, 642, 646, 745, 690, 986, 683, 679, 629, 365, 361, 365, 472, 457,
    323, 562, 613, 572, 613, 584, 371, 614, 592, 243, 243, 549, 243, 876, 591, 600,
    613, 613, 377, 528, 328, 592, 563, 819, 546, 563, 553, 427, 333, 427, 662,
];

fn sans_char_em(ch: char) -> f32 {
    if ch.is_ascii() {
        let code = ch as u32;
        if (0x20..=0x7E).contains(&code) {
            return f32::from(INTER_ASCII_EM_X1000[(code - 0x20) as usize]) * 0.001;
        }
    }
    match ch {
        '·' => 0.289,
        '–' => 0.500,
        '…' => 0.865,
        '—' => 1.000,
        _ => 1.050,
    }
}

/// Formats a trigger counter, capping values above 99 as `99+`.
pub fn format_count(n: usize) -> String {
    if n > 99 {
        "99+".to_owned()
    } else {
        n.to_string()
    }
}

fn shows_headline(pulse: &Pulse, header_w: f32) -> bool {
    header_w >= HEADLINE_MIN_HEADER_W && pulse.job.is_some()
}

fn is_idle(pulse: &Pulse) -> bool {
    pulse.needs == 0 && pulse.unread_failures == 0 && pulse.running == 0 && pulse.job.is_none()
}

fn is_working_only_count(pulse: &Pulse, header_w: f32) -> bool {
    pulse.needs == 0
        && pulse.unread_failures == 0
        && !shows_headline(pulse, header_w)
        && (pulse.running > 0 || pulse.job.is_some())
}

fn mono_count_width(n: usize, bump: f32) -> f32 {
    let chars = format_count(n).len() as f32;
    (chars * (theme::size::MONO_COUNTER + bump) * MONO_CHAR_EM).ceil()
}

fn headline_width(label: &str, bump: f32) -> f32 {
    let em: f32 = label.chars().map(sans_char_em).sum();
    (em * (theme::size::CHROME_SMALL + bump) + HEADLINE_SLACK_PX)
        .ceil()
        .min(HEADLINE_MAX_W)
}

/// Pure width of the trigger element for `pulse` at `header_w` and `bump`.
pub fn trigger_width(pulse: &Pulse, header_w: f32, bump: f32) -> f32 {
    if is_idle(pulse) {
        return TRIGGER_H;
    }
    if is_working_only_count(pulse, header_w) {
        let glyph_w = if pulse.job.is_some() {
            ICON_SIZE
        } else {
            DOT_SIZE
        };
        return BORDER_W
            + 2.0 * OUTER_PX_WORK_ONLY
            + glyph_w
            + OUTER_GAP
            + mono_count_width(pulse.running.max(1), bump);
    }

    let mut segments = 0usize;
    let mut total = 0.0f32;
    if pulse.needs > 0 {
        segments += 1;
        total += 2.0 * CHIP_PX + ICON_SIZE + CHIP_GAP + mono_count_width(pulse.needs, bump);
    }
    if pulse.unread_failures > 0 {
        segments += 1;
        total +=
            2.0 * CHIP_PX + ICON_SIZE + CHIP_GAP + mono_count_width(pulse.unread_failures, bump);
    }
    if pulse.running > 0 || pulse.job.is_some() {
        segments += 1;
        if let Some(job) = pulse
            .job
            .as_ref()
            .filter(|_| header_w >= HEADLINE_MIN_HEADER_W)
        {
            total += 2.0 * WORK_PX + ICON_SIZE + HEADLINE_GAP + headline_width(&job.label, bump);
        } else {
            let glyph_w = if pulse.job.is_some() {
                ICON_SIZE
            } else {
                DOT_SIZE
            };
            total +=
                2.0 * WORK_PX + glyph_w + WORK_GAP + mono_count_width(pulse.running.max(1), bump);
        }
    }
    BORDER_W + 2.0 * OUTER_PX_CHIP + total + (segments.saturating_sub(1) as f32) * DIVIDER_STEP
}

/// Tooltip summary for the trigger button, paired with the `Ctrl/⌘ ⇧ A` shortcut.
pub fn trigger_tooltip(pulse: &Pulse) -> String {
    let mut text = String::from("Command Center");
    if pulse.needs > 0 {
        text.push_str(&format!(" · {} need you", pulse.needs));
    }
    if pulse.unread_failures > 0 {
        text.push_str(&format!(" · {} failed", pulse.unread_failures));
    }
    if pulse.running > 0 {
        text.push_str(&format!(" · {} running", pulse.running));
    } else if let Some(job) = &pulse.job {
        text.push_str(&format!(" · {}", job.label));
    }
    text
}

pub(crate) fn render_trigger(
    pulse: &Pulse,
    header_w: f32,
    bump: f32,
    open: bool,
    reduce_motion: bool,
    shell_ui: Option<&Entity<ShellUiState>>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let width = trigger_width(pulse, header_w, bump);
    let pause_ui = shell_ui.cloned();
    let mut button = div()
        .id("cc-trigger")
        .debug_selector(|| "cc-trigger".to_owned())
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .justify_center()
        .w(px(width))
        .h(px(TRIGGER_H))
        .rounded(px(radius::BTN))
        .bg(if open {
            theme::SURFACE_ACTIVE
        } else {
            theme::PANEL
        })
        .border_1()
        .border_color(theme::CARD_EDGE)
        .when(!open, |d| d.hover(|s| s.bg(theme::RAISED)))
        .cursor_pointer()
        .tooltip(components::tooltip_with_shortcut(
            trigger_tooltip(pulse),
            shift_chord("A"),
        ))
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            if matches!(s.visible_management(), Some(ManagementView::Onboarding(_))) {
                return;
            }
            if let Some(ui) = &pause_ui {
                ui.update(cx, |u, cx| {
                    if u.close_menus() {
                        cx.notify();
                    }
                });
            }
            if s.visible_management() == Some(ManagementView::Home) {
                crate::views::home::scroll_to_top(cx);
                if s.center.view != CommandCenterView::Overview {
                    s.center.view = CommandCenterView::Overview;
                    cx.notify();
                }
            } else {
                s.toggle_command_center(cx);
            }
        }));

    if is_idle(pulse) {
        return button
            .child(
                div()
                    .debug_selector(|| "cc-trigger-idle".to_owned())
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(components::icon("radar", ICON_SIZE, theme::MUTED)),
            )
            .into_any_element();
    }

    if is_working_only_count(pulse, header_w) {
        return button
            .px(px(OUTER_PX_WORK_ONLY))
            .gap(px(OUTER_GAP))
            .child(
                div()
                    .debug_selector(|| "cc-trigger-working".to_owned())
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(OUTER_GAP))
                    .child(working_glyph(pulse.job.as_ref(), reduce_motion))
                    .child(
                        components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::RUNNING_DOT,
                            format_count(pulse.running.max(1)),
                        )
                        .whitespace_nowrap(),
                    ),
            )
            .into_any_element();
    }

    button = button.px(px(OUTER_PX_CHIP)).gap(px(OUTER_GAP));
    let mut has_prev = false;

    if pulse.needs > 0 {
        button = button.child(count_chip(
            "cc-trigger-needs",
            "diamond-plus",
            theme::NEEDS_YOU_DOT,
            theme::STATUS_WARN,
            pulse.needs,
            bump,
        ));
        has_prev = true;
    }

    if pulse.unread_failures > 0 {
        if has_prev {
            button = button.child(segment_divider());
        }
        button = button.child(count_chip(
            "cc-trigger-failures",
            "circle-x",
            theme::DANGER,
            theme::STATUS_RED,
            pulse.unread_failures,
            bump,
        ));
        has_prev = true;
    }

    if pulse.running > 0 || pulse.job.is_some() {
        if has_prev {
            button = button.child(segment_divider());
        }
        button = button.child(working_segment(pulse, header_w, bump, reduce_motion));
    }

    button.into_any_element()
}

fn working_segment(pulse: &Pulse, header_w: f32, bump: f32, reduce_motion: bool) -> AnyElement {
    let base = div()
        .debug_selector(|| "cc-trigger-working".to_owned())
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .h(px(SEGMENT_H))
        .px(px(WORK_PX));
    if let Some(job) = pulse
        .job
        .as_ref()
        .filter(|_| header_w >= HEADLINE_MIN_HEADER_W)
    {
        return base
            .gap(px(HEADLINE_GAP))
            .child(working_glyph(Some(job), reduce_motion))
            .child(
                components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::BODY,
                    job.label.clone(),
                )
                .debug_selector(|| "cc-trigger-headline".to_owned())
                .min_w_0()
                .max_w(px(headline_width(&job.label, bump)))
                .whitespace_nowrap()
                .truncate(),
            )
            .into_any_element();
    }
    base.gap(px(WORK_GAP))
        .child(working_glyph(pulse.job.as_ref(), reduce_motion))
        .child(
            components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::RUNNING_DOT,
                format_count(pulse.running.max(1)),
            )
            .whitespace_nowrap(),
        )
        .into_any_element()
}

fn count_chip(
    selector: &'static str,
    icon_name: &'static str,
    fg: Token,
    bg: Token,
    count: usize,
    bump: f32,
) -> AnyElement {
    div()
        .debug_selector(move || selector.to_owned())
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .h(px(SEGMENT_H))
        .px(px(CHIP_PX))
        .gap(px(CHIP_GAP))
        .rounded(px(radius::CHIP))
        .bg(bg)
        .child(components::icon(icon_name, ICON_SIZE, fg))
        .child(
            components::mono(theme::size::MONO_COUNTER + bump, fg, format_count(count))
                .whitespace_nowrap(),
        )
        .into_any_element()
}

fn segment_divider() -> AnyElement {
    div()
        .flex_none()
        .w(px(DIVIDER_W))
        .h(px(DIVIDER_H))
        .bg(theme::CARD_EDGE)
        .into_any_element()
}

fn working_glyph(job: Option<&Headline>, reduce_motion: bool) -> AnyElement {
    match job {
        Some(headline) if headline.animating && !reduce_motion => {
            components::running_icon("cc-trigger-loader", ICON_SIZE, theme::RUNNING_DOT)
                .into_any_element()
        }
        Some(_) => components::icon("loader", ICON_SIZE, theme::RUNNING_DOT).into_any_element(),
        None => div()
            .flex_none()
            .size(px(DOT_SIZE))
            .rounded_full()
            .bg(theme::RUNNING_DOT)
            .into_any_element(),
    }
}

#[cfg(test)]
mod tests;
