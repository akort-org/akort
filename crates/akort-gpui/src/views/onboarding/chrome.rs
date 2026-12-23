use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, Div, FontWeight, InteractiveElement, ParentElement, SharedString, Stateful, Styled,
    div, px,
};

use crate::components;
use crate::session::OnboardingStep;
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
pub(super) const STATE_ROSE: Token = Token(0xFDA4AF);
pub(super) const STATE_WAITING: Token = Token(0x93C5FD);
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
        number: "1",
        label: "Accounts",
        subtitle: "What your agents run on",
    },
    OnboardingStepSpec {
        step: OnboardingStep::Project,
        id: "onboard-step-project",
        number: "2",
        label: "Workspaces",
        subtitle: "Choose repos to open",
    },
    OnboardingStepSpec {
        step: OnboardingStep::Stages,
        id: "onboard-step-stages",
        number: "3",
        label: "Workflow",
        subtitle: "How new threads start",
    },
    OnboardingStepSpec {
        step: OnboardingStep::Launch,
        id: "onboard-step-launch",
        number: "4",
        label: "Start",
        subtitle: "Launch your first thread",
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

/// Some of the boxes it stands for are ticked, not all.
pub(super) fn mixed_box() -> Div {
    checkbox_box(false)
        .bg(BRAND_INDIGO)
        .border_color(BRAND_INDIGO)
        .child(div().w(px(8.0)).h(px(2.0)).bg(theme::ON_PRIMARY))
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
        .bg(if enabled { BRAND_PRIMARY } else { BG_ELEVATED })
        .text_color(if enabled {
            theme::ON_PRIMARY
        } else {
            TEXT_MUTED
        })
        .text_size(theme::type_px(theme::size::NODE_TITLE, bump))
        .font_weight(FontWeight::MEDIUM)
        .when(enabled, |el| {
            el.cursor_pointer()
                .hover(|s| s.bg(BRAND_PRIMARY.alpha(0.9)))
        })
        .child(label.into())
}

/// The main button of a step when going on is possible but not the point.
pub(super) fn quiet_cta_btn(
    id: &'static str,
    label: impl Into<SharedString>,
    bump: f32,
) -> Stateful<Div> {
    primary_cta_btn(id, label, false, bump)
        .border_1()
        .border_color(BORDER_CARD)
        .text_color(TEXT_INK)
        .cursor_pointer()
        .hover(|s| s.bg(BG_TONAL))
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
        .pt(px(16.0))
        .border_t_1()
        .border_color(BORDER_HAIRLINE)
        .child(left)
        .child(right)
}
