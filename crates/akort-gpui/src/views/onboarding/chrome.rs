use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, ClickEvent, Context, Div, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, Stateful, StatefulInteractiveElement, Styled, div, px,
};

use crate::components;
use crate::session::{DesktopSession, ManagementView, OnboardingStep};
use crate::theme::{self, Token};

pub(super) const BG_CANVAS: Token = Token(0x09090B);
pub(super) const BG_SIDEBAR: Token = Token(0x0D0E12);
pub(super) const BG_CARD: Token = Token(0x13151B);
pub(super) const BG_ELEVATED: Token = Token(0x181B23);
pub(super) const BG_TONAL: Token = Token(0x1E222D);
pub(super) const BG_SELECTED_TINT: Token = Token(0x17233D);
pub(super) const BORDER_HAIRLINE: Token = Token(0x1B1E28);
pub(super) const BORDER_SUBTLE: Token = Token(0x232836);
pub(super) const BORDER_CARD: Token = Token(0x282E3D);
pub(super) const BORDER_PRIMARY: Token = Token(0x4B7BF5);
pub(super) const TEXT_INK: Token = Token(0xF4F5F8);
pub(super) const TEXT_BODY: Token = Token(0xD5D9E4);
pub(super) const TEXT_MUTED: Token = Token(0x9FA7B8);
pub(super) const TEXT_TERTIARY: Token = Token(0x8D96AA);
pub(super) const BRAND_PRIMARY: Token = Token(0x3064E8);
pub(super) const BRAND_INDIGO: Token = Token(0x6366F1);
pub(super) const BRAND_SQUIRCLE_BG: Token = Token(0x271F3F);
pub(super) const BRAND_SQUIRCLE_BORDER: Token = Token(0x3D2F60);
pub(super) const BRAND_GLYPH_FG: Token = Token(0xC4B5FD);
pub(super) const STATE_RUNNING: Token = Token(0x6EE7B7);
pub(super) const STATUS_POSITIVE: Token = Token(0x11342C);
pub(super) const STATUS_POSITIVE_BORDER: Token = Token(0x1D5245);
pub(super) const STATUS_ERROR_BG: Token = Token(0x2E1519);
pub(super) const STATUS_ERROR_FG: Token = Token(0xFB7185);

pub(super) struct OnboardingStepSpec {
    pub step: OnboardingStep,
    pub id: &'static str,
    pub number: &'static str,
    pub label: &'static str,
    pub subtitle: &'static str,
}

pub(super) const ONBOARDING_STEPS: [OnboardingStepSpec; 4] = [
    OnboardingStepSpec {
        step: OnboardingStep::Connect,
        id: "onboard-step-connect",
        number: "01",
        label: "Providers",
        subtitle: "Connect AI harnesses",
    },
    OnboardingStepSpec {
        step: OnboardingStep::Project,
        id: "onboard-step-project",
        number: "02",
        label: "Workspaces",
        subtitle: "Choose repos to open",
    },
    OnboardingStepSpec {
        step: OnboardingStep::Stages,
        id: "onboard-step-stages",
        number: "03",
        label: "Workflow",
        subtitle: "Layout & defaults",
    },
    OnboardingStepSpec {
        step: OnboardingStep::Launch,
        id: "onboard-step-launch",
        number: "04",
        label: "Start",
        subtitle: "Launch first thread",
    },
];

pub(super) fn step_index_of(step: OnboardingStep) -> usize {
    match step {
        OnboardingStep::Connect => 0,
        OnboardingStep::Project => 1,
        OnboardingStep::Stages => 2,
        OnboardingStep::Launch => 3,
    }
}

pub(super) fn checkbox_box(checked: bool) -> Div {
    div()
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .size(px(18.0))
        .rounded(px(4.0))
        .bg(if checked { BRAND_INDIGO } else { BG_SIDEBAR })
        .border_1()
        .border_color(if checked { BRAND_INDIGO } else { BORDER_CARD })
        .when(checked, |el| {
            el.child(components::icon("check", 12.0, theme::ON_PRIMARY))
        })
}

pub(super) fn primary_cta_btn(
    id: &'static str,
    label: impl Into<SharedString>,
    enabled: bool,
    bump: f32,
) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .flex_none()
        .h(px(36.0))
        .px(px(18.0))
        .rounded(px(8.0))
        .bg(if enabled { BRAND_PRIMARY } else { BG_TONAL })
        .text_color(if enabled {
            theme::ON_PRIMARY
        } else {
            TEXT_MUTED
        })
        .text_size(theme::type_px(theme::size::CHROME, bump))
        .font_weight(FontWeight::MEDIUM)
        .when(enabled, |el| {
            el.cursor_pointer()
                .hover(|s| s.bg(BRAND_PRIMARY.alpha(0.9)))
        })
        .child(label.into())
}

pub(super) fn secondary_btn(
    id: &'static str,
    label: impl Into<SharedString>,
    bump: f32,
) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .flex_none()
        .h(px(34.0))
        .px(px(14.0))
        .rounded(px(8.0))
        .bg(BG_ELEVATED)
        .border_1()
        .border_color(BORDER_CARD)
        .hover(|s| s.bg(BG_TONAL))
        .cursor_pointer()
        .child(
            components::text(theme::size::CHROME + bump, TEXT_BODY, label.into())
                .font_weight(FontWeight::MEDIUM),
        )
}

pub(super) fn ghost_link_btn(
    id: &'static str,
    label: impl Into<SharedString>,
    bump: f32,
) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .h(px(34.0))
        .px(px(10.0))
        .rounded(px(6.0))
        .hover(|s| s.bg(BG_ELEVATED))
        .cursor_pointer()
        .child(components::text(
            theme::size::CHROME + bump,
            TEXT_MUTED,
            label.into(),
        ))
}

pub(super) fn footer_bar(left: AnyElement, right: AnyElement) -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_wrap()
        .gap(px(12.0))
        .pt(px(14.0))
        .border_t_1()
        .border_color(BORDER_HAIRLINE)
        .child(left)
        .child(right)
}

fn trust_badge_copy(step: OnboardingStep) -> (&'static str, &'static str) {
    match step {
        OnboardingStep::Connect => (
            "Isolated in ~/.akort/",
            "Each sub lives at ~/.akort/accounts/<provider>/<name>.",
        ),
        OnboardingStep::Project => (
            "Non-destructive discovery",
            "Originals stay untouched on disk.",
        ),
        OnboardingStep::Stages | OnboardingStep::Launch => (
            "Local-first execution",
            "Code and keys stay on your machine.",
        ),
    }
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
            .child(components::mono(11.0 + bump, theme::ON_PRIMARY, number))
    } else if done {
        base.bg(STATUS_POSITIVE)
            .border_1()
            .border_color(STATUS_POSITIVE_BORDER)
            .child(components::icon("check", 12.0, STATE_RUNNING))
    } else {
        base.bg(BG_CARD)
            .border_1()
            .border_color(BORDER_CARD)
            .child(components::mono(11.0 + bump, TEXT_TERTIARY, number))
    }
}

fn render_top_bar(
    step: OnboardingStep,
    narrow: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let idx = step_index_of(step);
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_none()
        .w_full()
        .h(px(56.0))
        .px(px(if narrow { 16.0 } else { 32.0 }))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(24.0))
                        .rounded(px(7.0))
                        .bg(BRAND_SQUIRCLE_BG)
                        .border_1()
                        .border_color(BRAND_SQUIRCLE_BORDER)
                        .child(components::icon("orbit", 13.0, BRAND_GLYPH_FG)),
                )
                .child(
                    components::text(14.0 + bump, TEXT_INK, "Akort")
                        .font_weight(FontWeight::SEMIBOLD),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .h(px(26.0))
                .px(px(12.0))
                .rounded_full()
                .bg(BG_CARD)
                .border_1()
                .border_color(BORDER_CARD)
                .child(components::mono(
                    11.5 + bump,
                    TEXT_MUTED,
                    format!("Step {:02} / 04", idx + 1),
                )),
        )
        .child(
            div()
                .id("onboard-skip-setup")
                .flex()
                .items_center()
                .h(px(30.0))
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

fn render_setup_rail(
    step: OnboardingStep,
    providers_named: usize,
    narrow: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let active_idx = step_index_of(step);
    let (trust_title, trust_body) = trust_badge_copy(step);

    let steps_col = div().flex().flex_col().gap(px(6.0)).w_full().children(
        ONBOARDING_STEPS.iter().enumerate().map(|(idx, spec)| {
            let active = idx == active_idx;
            let done = idx < active_idx;
            let target = spec.step;
            let subtitle = if spec.step == OnboardingStep::Connect && done {
                format!(
                    "{providers_named} named account{} in ~/.akort",
                    if providers_named == 1 { "" } else { "s" }
                )
            } else {
                spec.subtitle.to_owned()
            };
            div()
                .id(spec.id)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .px(px(12.0))
                .py(px(10.0))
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
                        .gap(px(2.0))
                        .child(
                            components::text(
                                13.0 + bump,
                                if active { TEXT_INK } else { TEXT_BODY },
                                spec.label,
                            )
                            .font_weight(if active {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::MEDIUM
                            }),
                        )
                        .child(components::text(
                            11.5 + bump,
                            if active { TEXT_MUTED } else { TEXT_TERTIARY },
                            subtitle,
                        )),
                )
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.open_management(Some(ManagementView::Onboarding(target)), cx);
                }))
        }),
    );

    let trust_card = div()
        .flex()
        .flex_col()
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
                .gap(px(7.0))
                .child(components::icon("shield-check", 14.0, STATE_RUNNING))
                .child(
                    components::text(12.0 + bump, TEXT_INK, trust_title)
                        .font_weight(FontWeight::MEDIUM),
                ),
        )
        .child(components::text(11.5 + bump, TEXT_TERTIARY, trust_body));

    let mut rail = div()
        .flex()
        .flex_col()
        .flex_none()
        .bg(BG_SIDEBAR)
        .p(px(if narrow { 16.0 } else { 24.0 }))
        .gap(px(16.0))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    components::text(11.0 + bump, TEXT_TERTIARY, "SETUP")
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .child(
                    components::text(16.0 + bump, TEXT_INK, "Set up Akort")
                        .font_weight(FontWeight::SEMIBOLD),
                ),
        )
        .child(steps_col);

    if narrow {
        rail = rail.w_full().border_b_1().border_color(BORDER_HAIRLINE);
    } else {
        rail = rail
            .w(px(276.0))
            .border_r_1()
            .border_color(BORDER_HAIRLINE)
            .child(div().flex_1());
    }
    rail.child(trust_card)
}

pub(super) fn render_onboarding_shell(
    step: OnboardingStep,
    providers_named: usize,
    narrow: bool,
    bump: f32,
    content: Div,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let shell_card = div()
        .flex()
        .when(narrow, |el| el.flex_col())
        .when(!narrow, |el| el.flex_row().min_h(px(660.0)))
        .w_full()
        .max_w(px(1120.0))
        .bg(BG_CARD)
        .border_1()
        .border_color(BORDER_CARD)
        .rounded(px(14.0))
        .overflow_hidden()
        .child(render_setup_rail(step, providers_named, narrow, bump, cx))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .px(px(if narrow { 20.0 } else { 36.0 }))
                .py(px(if narrow { 18.0 } else { 24.0 }))
                .child(content),
        );

    div()
        .flex()
        .flex_col()
        .size_full()
        .bg(BG_CANVAS)
        .font_family(theme::FONT_SANS)
        .child(render_top_bar(step, narrow, bump, cx))
        .child(
            div()
                .id("onboarding-scroll")
                .flex()
                .flex_col()
                .items_center()
                .when(!narrow, |el| el.justify_center())
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_y_scroll()
                .px(px(if narrow { 12.0 } else { 32.0 }))
                .py(px(if narrow { 12.0 } else { 20.0 }))
                .child(shell_card),
        )
        .into_any_element()
}
