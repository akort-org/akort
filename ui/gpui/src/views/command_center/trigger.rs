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
mod tests {
    use super::*;

    fn job(label: &str) -> Option<Headline> {
        Some(Headline {
            label: label.to_owned().into(),
            animating: true,
        })
    }

    fn pulse(needs: usize, unread_failures: usize, running: usize, job: Option<Headline>) -> Pulse {
        Pulse {
            needs,
            unread_failures,
            running,
            job,
        }
    }

    #[test]
    fn format_count_caps_above_99() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(1), "1");
        assert_eq!(format_count(99), "99");
        assert_eq!(format_count(100), "99+");
        assert_eq!(format_count(usize::MAX), "99+");
    }

    #[test]
    fn trigger_width_idle_is_square_at_every_bump() {
        let idle = Pulse::default();
        assert_eq!(trigger_width(&idle, 800.0, 0.0), TRIGGER_H);
        assert_eq!(trigger_width(&idle, 1400.0, 0.0), TRIGGER_H);
        assert_eq!(trigger_width(&idle, 1400.0, 1.0), TRIGGER_H);
    }

    #[test]
    fn trigger_width_working_only_and_count_scaling() {
        let (one, two, capped) = (
            pulse(0, 0, 3, None),
            pulse(0, 0, 42, None),
            pulse(0, 0, 120, None),
        );
        assert_eq!(trigger_width(&one, 1280.0, 0.0), 38.0);
        assert!(trigger_width(&two, 1280.0, 0.0) > trigger_width(&one, 1280.0, 0.0));
        assert!(trigger_width(&capped, 1280.0, 0.0) > trigger_width(&two, 1280.0, 0.0));
        assert!(trigger_width(&one, 1280.0, 1.0) > trigger_width(&one, 1280.0, 0.0));
        assert!(trigger_width(&capped, 1280.0, 1.0) > trigger_width(&capped, 1280.0, 0.0));
    }

    #[test]
    fn trigger_width_grows_with_needs_failures_and_working() {
        let needs_only = pulse(2, 0, 0, None);
        let fail_only = pulse(0, 1, 0, None);
        let needs_working = pulse(2, 0, 3, None);
        let all_three = pulse(2, 1, 3, None);
        assert_eq!(
            trigger_width(&needs_only, 1000.0, 0.0),
            trigger_width(&fail_only, 1000.0, 0.0)
        );
        assert!(
            trigger_width(&needs_working, 1000.0, 0.0) > trigger_width(&needs_only, 1000.0, 0.0)
        );
        assert!(
            trigger_width(&all_three, 1000.0, 0.0) > trigger_width(&needs_working, 1000.0, 0.0)
        );
        for p in [&needs_only, &fail_only, &needs_working, &all_three] {
            assert!(trigger_width(p, 1280.0, 1.0) > trigger_width(p, 1280.0, 0.0));
        }
    }

    #[test]
    fn trigger_width_headline_threshold_and_cap() {
        let with_job = pulse(2, 0, 1, job("Importing Codex"));
        assert!(
            trigger_width(&with_job, HEADLINE_MIN_HEADER_W, 0.0)
                > trigger_width(&with_job, HEADLINE_MIN_HEADER_W - 1.0, 0.0)
        );
        let long_a = pulse(0, 0, 1, job(&"A".repeat(40)));
        let long_b = pulse(0, 0, 1, job(&"A".repeat(200)));
        assert_eq!(
            trigger_width(&long_a, HEADLINE_MIN_HEADER_W, 0.0),
            trigger_width(&long_b, HEADLINE_MIN_HEADER_W, 0.0)
        );
        // Below 1200px a job still draws the 13px loader instead of the 7px dot.
        let job_only_narrow = trigger_width(&long_a, HEADLINE_MIN_HEADER_W - 1.0, 0.0);
        let thread_only = trigger_width(&pulse(0, 0, 1, None), HEADLINE_MIN_HEADER_W - 1.0, 0.0);
        assert_eq!(job_only_narrow - thread_only, ICON_SIZE - DOT_SIZE);
    }

    #[test]
    fn trigger_tooltip_lists_only_nonzero_parts() {
        assert_eq!(trigger_tooltip(&Pulse::default()), "Command Center");
        assert_eq!(
            trigger_tooltip(&pulse(2, 1, 3, None)),
            "Command Center · 2 need you · 1 failed · 3 running"
        );
        assert_eq!(
            trigger_tooltip(&pulse(0, 0, 0, job("Importing Codex"))),
            "Command Center · Importing Codex"
        );
    }

    fn inter_regular_em(ch: char) -> Option<f32> {
        static FONT: &[u8] = include_bytes!("../../../../../assets/fonts/Inter-Regular.ttf");
        let u16_at = |o: usize| u16::from_be_bytes([FONT[o], FONT[o + 1]]);
        let i16_at = |o: usize| i16::from_be_bytes([FONT[o], FONT[o + 1]]);
        let u32_at =
            |o: usize| u32::from_be_bytes([FONT[o], FONT[o + 1], FONT[o + 2], FONT[o + 3]]);
        let table = |tag: &[u8; 4]| -> usize {
            let n = usize::from(u16_at(4));
            (0..n)
                .map(|i| 12 + i * 16)
                .find(|&o| &FONT[o..o + 4] == tag)
                .map(|o| u32_at(o + 8) as usize)
                .expect("table in Inter-Regular.ttf")
        };
        let upem = f32::from(u16_at(table(b"head") + 18));
        let num_hmetrics = usize::from(u16_at(table(b"hhea") + 34));
        let cmap = table(b"cmap");
        let f4 = (0..usize::from(u16_at(cmap + 2)))
            .map(|i| cmap + 4 + i * 8)
            .find_map(|o| {
                let sub = cmap + u32_at(o + 4) as usize;
                (u16_at(sub) == 4 && matches!((u16_at(o), u16_at(o + 2)), (3, 1) | (0, 3)))
                    .then_some(sub)
            })
            .expect("format 4 cmap in Inter-Regular.ttf");
        let segs = usize::from(u16_at(f4 + 6)) / 2;
        let ends = f4 + 14;
        let starts = ends + 2 * segs + 2;
        let deltas = starts + 2 * segs;
        let ranges = deltas + 2 * segs;
        let cp = u16::try_from(ch as u32).ok()?;
        let mut glyph = 0u16;
        for i in 0..segs {
            let start = u16_at(starts + 2 * i);
            let end = u16_at(ends + 2 * i);
            if (start..=end).contains(&cp) {
                let range = usize::from(u16_at(ranges + 2 * i));
                let delta = i16_at(deltas + 2 * i);
                if range == 0 {
                    glyph = cp.wrapping_add_signed(delta);
                } else {
                    let addr = ranges + 2 * i + range + 2 * usize::from(cp - start);
                    let raw = u16_at(addr);
                    if raw != 0 {
                        glyph = raw.wrapping_add_signed(delta);
                    }
                }
                break;
            }
        }
        if glyph == 0 {
            return None;
        }
        let idx = usize::from(glyph).min(num_hmetrics - 1);
        let adv = f32::from(u16_at(table(b"hmtx") + 4 * idx));
        Some(adv / upem)
    }

    #[test]
    fn headline_width_matches_shaped_text_without_truncating() {
        let samples = [
            "Importing Codex",
            "Importing Claude",
            "Importing Umcode",
            "Importing OpenCode",
            "Downloading update",
            "Downloading update 0.12.3",
            "Preparing update",
            "Installing update",
            "Installing update 0.12.3",
            "Installing update …",
            "Importing WWWMMM",
            "Importing 日本語",
            "Importing Кириллица",
            "Importing Ελληνικά",
            "Importing Türkçe",
        ];
        for bump in [0.0, theme::WIDE_TYPE_BUMP] {
            let font_size = theme::size::CHROME_SMALL + bump;
            for label in samples {
                let shaped: f32 = label
                    .chars()
                    .map(|ch| inter_regular_em(ch).unwrap_or(1.0) * font_size)
                    .sum();
                let est = headline_width(label, bump);
                if shaped < HEADLINE_MAX_W {
                    assert!(
                        est >= shaped,
                        "headline_width({label:?}, {bump}) = {est} < shaped {shaped}"
                    );
                } else {
                    assert_eq!(est, HEADLINE_MAX_W);
                }
                if label.is_ascii() && shaped + 2.0 < HEADLINE_MAX_W {
                    assert!(
                        est - shaped <= 2.0,
                        "headline_width({label:?}, {bump}) = {est} has too much slack over shaped {shaped}"
                    );
                }
            }
        }
    }
}
