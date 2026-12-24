//! The frame around every setup step: top bar, setup rail or progress bar, and a card of one size.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, ClickEvent, Context, Div, FontWeight, InteractiveElement, IntoElement,
    ParentElement, StatefulInteractiveElement, Styled, div, px,
};

use akort_ui_kit::components;
use akort_ui_kit::layout::LayoutRects;
use akort_ui_kit::theme;
use akort_ui_session::session::{DesktopSession, ManagementView, OnboardingStep};

use super::accounts::StepView;
use super::chrome::{
    BG_CANVAS, BG_CARD, BG_ELEVATED, BG_SELECTED_TINT, BG_SIDEBAR, BG_TONAL, BORDER_CARD,
    BORDER_PRIMARY, BORDER_SUBTLE, BRAND_GLYPH_FG, BRAND_PRIMARY, BRAND_SQUIRCLE_BG,
    BRAND_SQUIRCLE_BORDER, ONBOARDING_STEPS, STATE_RUNNING, STATUS_POSITIVE,
    STATUS_POSITIVE_BORDER, TEXT_BODY, TEXT_INK, TEXT_MUTED, TEXT_TERTIARY, step_index_of,
};

const TOP_BAR_H: f32 = 56.0;
const CARD_W: f32 = 1120.0;
const CARD_H: f32 = 680.0;
const RAIL_W: f32 = 276.0;
const STAGE_PAD_Y: f32 = 20.0;
/// At this width or below, a progress bar takes the place of the rail.
const NARROW_W: f32 = 760.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OnboardingStageGeometry {
    pub narrow: bool,
    /// Height of the setup card, the same on every step.
    pub card_h: f32,
    /// Too little room for the roomy workspace grid.
    pub compact: bool,
}

pub fn onboarding_stage_geometry(layout: &LayoutRects) -> OnboardingStageGeometry {
    let avail_w = layout.window.w - layout.rail.map_or(0.0, |r| r.w);
    let avail_h = layout.window.h - layout.chrome.h - layout.status.h;
    let narrow = avail_w <= NARROW_W;
    let below_bar = (avail_h - TOP_BAR_H).max(0.0);
    OnboardingStageGeometry {
        narrow,
        card_h: match narrow {
            true => below_bar,
            false => (below_bar - 2.0 * STAGE_PAD_Y).clamp(0.0, CARD_H),
        },
        compact: avail_w < 680.0 || avail_h < 780.0,
    }
}

impl OnboardingStageGeometry {
    /// What the rest of the workspace step leaves for its grid, so only the grid scrolls.
    pub(super) fn workspace_grid_h(self) -> f32 {
        const AROUND_GRID: f32 = 422.0;
        const PROGRESS_AND_WRAPPED_LINE: f32 = 70.0;
        let extra = if self.narrow {
            PROGRESS_AND_WRAPPED_LINE
        } else {
            0.0
        };
        (self.card_h - AROUND_GRID - extra).max(160.0)
    }
}

/// One step's content: at most `body` scrolls, so the title and the buttons never leave the window.
pub(super) struct StepContent {
    pub(super) head: Div,
    pub(super) body: Div,
    pub(super) foot: Div,
    /// `None` when the body fits itself into the room it gets and scrolls inside.
    pub(super) scroll_id: Option<&'static str>,
}

/// Title and subtitle, at the same place on every step.
pub(super) fn step_head(title: &str, subtitle: &str, bump: f32) -> Div {
    let selector = format!("onboarding-title:{title}");
    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(
            components::text(22.0 + bump, TEXT_INK, title.to_owned())
                .debug_selector(move || selector)
                .line_height(px(28.0 + bump))
                .font_weight(FontWeight::SEMIBOLD),
        )
        .child(
            components::text(
                theme::size::NODE_TITLE + bump,
                TEXT_MUTED,
                subtitle.to_owned(),
            )
            .line_height(px(20.0 + bump)),
        )
}

fn trust_copy(step: OnboardingStep, accounts: &StepView) -> (&'static str, String) {
    if step == OnboardingStep::Connect
        && let Some(provider) = accounts.adding_beside()
    {
        let kept = format!("This sign-in does not replace the {provider} login you already have.");
        return ("Kept apart", kept);
    }
    let (title, body) = match step {
        OnboardingStep::Connect if accounts.is_sign_in_only() || accounts.is_adding() => (
            "Your own sign-in",
            "Akort opens the provider's page. It never sees your password.",
        ),
        OnboardingStep::Connect => (
            "Originals stay as they are",
            "Akort keeps its own private copy on this computer.",
        ),
        OnboardingStep::Project => (
            "Non-destructive discovery",
            "Originals stay untouched on disk.",
        ),
        OnboardingStep::Stages | OnboardingStep::Launch => (
            "Local-first execution",
            "Code and keys stay on your machine.",
        ),
    };
    (title, body.to_owned())
}

fn step_badge(number: &'static str, active: bool, done: bool, bump: f32) -> Div {
    let base = div()
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .size(px(24.0))
        .rounded_full();
    if active {
        base.bg(BRAND_PRIMARY)
            .child(components::mono(12.0 + bump, theme::ON_PRIMARY, number))
    } else if done {
        base.bg(STATUS_POSITIVE)
            .border_1()
            .border_color(STATUS_POSITIVE_BORDER)
            .child(components::icon("check", 12.0, STATE_RUNNING))
    } else {
        base.bg(BG_CARD)
            .border_1()
            .border_color(BORDER_CARD)
            .child(components::mono(12.0 + bump, TEXT_TERTIARY, number))
    }
}

fn step_count(step: OnboardingStep) -> String {
    format!(
        "Step {} of {}",
        step_index_of(step) + 1,
        ONBOARDING_STEPS.len()
    )
}

fn render_brand(narrow: bool, bump: f32) -> Div {
    let mark = match narrow {
        true => div().child(components::icon("orbit", 16.0, BRAND_GLYPH_FG)),
        false => div()
            .flex()
            .items_center()
            .justify_center()
            .size(px(24.0))
            .rounded(px(7.0))
            .bg(BRAND_SQUIRCLE_BG)
            .border_1()
            .border_color(BRAND_SQUIRCLE_BORDER)
            .child(components::icon("orbit", 14.0, BRAND_GLYPH_FG)),
    };
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .child(mark)
        .child(components::text(14.0 + bump, TEXT_INK, "Akort").font_weight(FontWeight::SEMIBOLD))
}

fn render_top_bar(
    step: OnboardingStep,
    narrow: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let count = step_count(step);
    let selector = format!("onboarding-step-pill:{count}");
    let pill = (!narrow).then(|| {
        div()
            .debug_selector(move || selector)
            .flex()
            .items_center()
            .h(px(26.0))
            .px(px(12.0))
            .rounded_full()
            .bg(BG_CARD)
            .border_1()
            .border_color(BORDER_SUBTLE)
            .child(components::mono(12.0 + bump, TEXT_MUTED, count))
    });
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_none()
        .w_full()
        .h(px(TOP_BAR_H))
        .px(px(if narrow { 24.0 } else { 32.0 }))
        .child(render_brand(narrow, bump))
        .children(pill)
        .child(
            div()
                .id("onboard-skip-setup")
                .flex()
                .items_center()
                .h(px(if narrow { 28.0 } else { 30.0 }))
                .px(px(12.0))
                .rounded(px(8.0))
                .bg(BG_ELEVATED)
                .border_1()
                .border_color(BORDER_CARD)
                .hover(|s| s.bg(BG_TONAL))
                .cursor_pointer()
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    TEXT_BODY,
                    "Skip setup",
                ))
                .debug_selector(|| "onboard-skip-setup".to_owned())
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.skip_setup(cx))),
        )
}

fn accounts_done(accounts: &StepView) -> String {
    match accounts.usable() {
        0 => "No accounts yet".to_owned(),
        1 => "1 account ready".to_owned(),
        n => format!("{n} accounts ready"),
    }
}

fn render_rail(
    step: OnboardingStep,
    accounts: &StepView,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let active_idx = step_index_of(step);
    let (trust_title, trust_body) = trust_copy(step, accounts);
    let steps = ONBOARDING_STEPS.iter().enumerate().map(|(idx, spec)| {
        let active = idx == active_idx;
        let done = idx < active_idx;
        let target = spec.step;
        let subtitle = match spec.step {
            OnboardingStep::Connect if done => accounts_done(accounts),
            _ => spec.subtitle.to_owned(),
        };
        let label_color = match (active, done) {
            (true, _) => TEXT_INK,
            (_, true) => TEXT_BODY,
            _ => TEXT_MUTED,
        };
        div()
            .id(spec.id)
            .debug_selector(move || spec.id.to_owned())
            .flex()
            .flex_row()
            .items_center()
            .flex_none()
            .gap(px(12.0))
            .h(px(58.0))
            .px(px(12.0))
            .rounded(px(10.0))
            .border_1()
            .bg(if active { BG_SELECTED_TINT } else { BG_SIDEBAR })
            .border_color(if active { BORDER_PRIMARY } else { BG_SIDEBAR })
            .when(!active, |el| el.hover(|s| s.bg(BG_CARD)))
            .cursor_pointer()
            .child(step_badge(spec.number, active, done, bump))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .flex_1()
                    .gap(px(4.0))
                    .child(
                        components::text(12.0 + bump, label_color, spec.label)
                            .line_height(px(16.0 + bump))
                            .font_weight(FontWeight::MEDIUM),
                    )
                    .child(
                        components::text(
                            12.0 + bump,
                            if active { TEXT_MUTED } else { TEXT_TERTIARY },
                            subtitle,
                        )
                        .line_height(px(17.0 + bump))
                        .truncate(),
                    ),
            )
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                s.open_management(Some(ManagementView::Onboarding(target)), cx);
            }))
    });
    let trust_card = div()
        .flex()
        .flex_col()
        .flex_none()
        .gap(px(6.0))
        .p(px(14.0))
        .rounded(px(10.0))
        .bg(BG_CARD)
        .border_1()
        .border_color(BORDER_SUBTLE)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(components::icon("shield-check", 14.0, STATE_RUNNING))
                .child(
                    components::text(12.0 + bump, TEXT_INK, trust_title)
                        .font_weight(FontWeight::MEDIUM),
                ),
        )
        .child(components::text(12.0 + bump, TEXT_MUTED, trust_body).line_height(px(18.0 + bump)));

    div()
        .debug_selector(|| "onboarding-rail".to_owned())
        .flex()
        .flex_col()
        .flex_none()
        .justify_between()
        .w(px(RAIL_W))
        .h_full()
        .overflow_hidden()
        .p(px(24.0))
        .gap(px(16.0))
        .bg(BG_SIDEBAR)
        .child(
            div()
                .flex()
                .flex_col()
                .flex_none()
                .gap(px(20.0))
                .child(
                    components::text(16.0 + bump, TEXT_INK, "Set up Akort")
                        .line_height(px(22.0 + bump))
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .child(div().flex().flex_col().gap(px(8.0)).children(steps)),
        )
        .child(trust_card)
}

fn render_progress(step: OnboardingStep, bump: f32) -> Div {
    let active_idx = step_index_of(step);
    let segments = (0..ONBOARDING_STEPS.len()).map(|idx| {
        div()
            .flex_1()
            .h(px(4.0))
            .rounded(px(4.0))
            .bg(if idx <= active_idx {
                BRAND_PRIMARY
            } else {
                BG_TONAL
            })
    });
    let next = ONBOARDING_STEPS
        .get(active_idx + 1)
        .map(|spec| format!("Next: {}", spec.label));
    let here = format!(
        "{}: {}",
        step_count(step),
        ONBOARDING_STEPS[active_idx].label
    );
    let selector = format!("onboarding-progress:{here}");
    let line = |color, text: String| {
        components::text(12.0 + bump, color, text).line_height(px(18.0 + bump))
    };
    div()
        .debug_selector(move || selector)
        .flex()
        .flex_col()
        .flex_none()
        .gap(px(8.0))
        .child(div().flex().flex_row().gap(px(6.0)).children(segments))
        .child(
            div()
                .flex()
                .flex_row()
                .justify_between()
                .gap(px(12.0))
                .child(line(TEXT_MUTED, here))
                .children(next.map(|next| line(TEXT_TERTIARY, next))),
        )
}

fn render_content(content: StepContent) -> [AnyElement; 3] {
    let StepContent {
        head,
        body,
        foot,
        scroll_id,
    } = content;
    let room = div().flex().flex_col().flex_1().min_h_0().w_full();
    let room = match scroll_id {
        Some(id) => room
            .id(id)
            .debug_selector(move || id.to_owned())
            .overflow_y_scroll()
            .child(body.flex_none())
            .into_any_element(),
        None => room.child(body.flex_1().min_h_0()).into_any_element(),
    };
    [
        head.flex_none().into_any_element(),
        room,
        foot.flex_none().into_any_element(),
    ]
}

pub(super) fn render_onboarding_shell(
    step: OnboardingStep,
    accounts: &StepView,
    geometry: OnboardingStageGeometry,
    bump: f32,
    content: StepContent,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let narrow = geometry.narrow;
    let column = div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .h_full()
        .gap(px(20.0))
        .px(px(if narrow { 24.0 } else { 36.0 }))
        .py(px(24.0))
        .children(narrow.then(|| render_progress(step, bump)))
        .children(render_content(content));
    let card = div()
        .debug_selector(|| "onboarding-card".to_owned())
        .flex()
        .flex_row()
        .flex_none()
        .w_full()
        .h(px(geometry.card_h))
        .bg(BG_CARD)
        .overflow_hidden();
    let card = match narrow {
        true => card.child(column),
        false => card
            .max_w(px(CARD_W))
            .border_1()
            .border_color(BORDER_CARD)
            .rounded(px(14.0))
            .child(render_rail(step, accounts, bump, cx))
            .child(column),
    };
    div()
        .flex()
        .flex_col()
        .size_full()
        .bg(BG_CANVAS)
        .font_family(theme::FONT_SANS)
        .child(render_top_bar(step, narrow, bump, cx))
        .child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .flex_1()
                .min_h_0()
                .w_full()
                .when(!narrow, |el| el.px(px(32.0)))
                .child(card),
        )
        .into_any_element()
}
