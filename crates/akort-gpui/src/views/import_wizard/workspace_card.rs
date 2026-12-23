use akort_proto::onboarding::{
    DiscoveredWorkspace, RecencyBucket, WorkspaceSourceKind, format_relative_recency,
};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    ClickEvent, Context, Div, FontWeight, InteractiveElement, ParentElement, SharedString,
    Stateful, StatefulInteractiveElement, Styled, div, px,
};

use crate::components;
use crate::session::{DesktopSession, OnboardingBatchPhase, OnboardingBatchState};
use crate::theme::{self, Token};

use super::detect::shorten_home_path;
use super::state::ui_state;
use super::workspace_data::WorkspacePickerSummary;
use super::workspace_ops::trigger_workspace_import;
use super::{
    BG_ELEVATED, BG_SELECTED_TINT, BG_SIDEBAR, BG_TONAL, BORDER_CARD, BORDER_PRIMARY, BRAND_INDIGO,
    BRAND_PRIMARY, STATE_RUNNING, STATUS_BLUE, STATUS_POSITIVE, STATUS_WARN, TEXT_BODY, TEXT_INK,
    TEXT_MUTED, TEXT_TERTIARY,
};

fn repo_icon_spec(name: &str) -> (&'static str, Token, Token) {
    match name {
        "akort" => ("orbit", Token(0x231B3D), Token(0xA78BFA)),
        "akort-design" => ("layers", Token(0x182747), Token(0x60A5FA)),
        "sunrise" => ("zap", Token(0x362813), Token(0xFBBF24)),
        "vortex-web" => ("network", Token(0x12332B), Token(0x34D399)),
        "kabinet-erp" => ("box", Token(0x3B1D26), Token(0xFB7185)),
        "openwa" => ("message-square", Token(0x113231), Token(0x2DD4BF)),
        _ => {
            const SPECS: [(&str, u32, u32); 6] = [
                ("folder-git-2", 0x182747, 0x60A5FA),
                ("code-xml", 0x231B3D, 0xA78BFA),
                ("workflow", 0x12332B, 0x34D399),
                ("blocks", 0x362813, 0xFBBF24),
                ("cpu", 0x3B1D26, 0xFB7185),
                ("git-branch", 0x113231, 0x2DD4BF),
            ];
            let hash = name
                .bytes()
                .fold(0usize, |a, b| a.wrapping_mul(31).wrapping_add(b as usize));
            let (icon, bg, fg) = SPECS[hash % SPECS.len()];
            (icon, Token(bg), Token(fg))
        }
    }
}

fn source_tag_chip(source: WorkspaceSourceKind, bump: f32) -> Div {
    let (bg, border, fg) = match source {
        WorkspaceSourceKind::T3Code => (STATUS_BLUE, Token(0x27467A), Token(0x93C5FD)),
        WorkspaceSourceKind::ClaudeCode => (STATUS_WARN, Token(0x5A421B), Token(0xFCD34D)),
        WorkspaceSourceKind::Codex => (STATUS_POSITIVE, Token(0x1D5245), STATE_RUNNING),
        WorkspaceSourceKind::LocalRepo => (BG_TONAL, BORDER_CARD, TEXT_MUTED),
    };
    div()
        .flex()
        .items_center()
        .justify_center()
        .flex_none()
        .h(px(20.0))
        .px(px(6.0))
        .rounded(px(4.0))
        .bg(bg)
        .border_1()
        .border_color(border)
        .font_family(theme::FONT_MONO)
        .text_size(theme::type_px(10.5, bump))
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg)
        .child(source.badge_label())
}

pub(super) fn picker_checkbox(checked: bool) -> Div {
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

pub(super) fn bucket_pill(
    id: &'static str,
    label: String,
    active: bool,
    show_dot: bool,
    bump: f32,
    bucket: RecencyBucket,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let fill = if active {
        BG_SELECTED_TINT
    } else {
        BG_ELEVATED
    };
    div().child(
        div()
            .id(id)
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .h(px(30.0))
            .px(px(12.0))
            .rounded_full()
            .bg(fill)
            .border_1()
            .border_color(if active { BORDER_PRIMARY } else { BORDER_CARD })
            .hover(|s| s.bg(if active { BG_SELECTED_TINT } else { BG_TONAL }))
            .cursor_pointer()
            .when(show_dot, |el| {
                el.child(div().size(px(6.0)).rounded_full().bg(STATE_RUNNING))
            })
            .child(
                components::text(
                    theme::size::CHROME_SMALL + bump,
                    if active { TEXT_INK } else { TEXT_MUTED },
                    label,
                )
                .font_weight(if active {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                }),
            )
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                ui_state(cx).active_bucket = bucket;
                cx.notify();
            })),
    )
}

pub(super) fn bulk_btn(
    id: &'static str,
    label: &'static str,
    fg: Token,
    bump: f32,
) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .h(px(28.0))
        .px(px(10.0))
        .rounded(px(7.0))
        .bg(BG_ELEVATED)
        .border_1()
        .border_color(BORDER_CARD)
        .hover(|s| s.bg(BG_TONAL))
        .cursor_pointer()
        .child(components::text(
            theme::size::CHROME_SMALL + bump,
            fg,
            label,
        ))
}

pub(super) fn render_repo_card(
    ws: &DiscoveredWorkspace,
    idx: usize,
    selected: bool,
    now_ms: i64,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let (icon_name, icon_bg, icon_fg) = repo_icon_spec(&ws.display_name);
    let recency = format_relative_recency(ws.latest_activity_ms, now_ms);
    let meta = if ws.thread_count > 0 {
        let noun = if ws.thread_count == 1 {
            "thread"
        } else {
            "threads"
        };
        format!("{} {noun} · {recency}", ws.thread_count)
    } else {
        format!("Local git repo · {recency}")
    };
    let toggle_path = ws.canonical_path.clone();
    let short_path = shorten_home_path(&ws.canonical_path);

    let top = div()
        .flex()
        .flex_row()
        .items_start()
        .min_w_0()
        .gap(px(10.0))
        .child(div().pt(px(2.0)).child(picker_checkbox(selected)))
        .child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .mt(px(1.0))
                .size(px(20.0))
                .rounded(px(6.0))
                .bg(icon_bg)
                .child(components::icon(icon_name, 12.0, icon_fg)),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .gap(px(2.0))
                .child(
                    components::text(
                        theme::size::NODE_TITLE + bump,
                        TEXT_INK,
                        ws.display_name.clone(),
                    )
                    .font_weight(FontWeight::SEMIBOLD)
                    .min_w_0()
                    .overflow_hidden(),
                )
                .child(
                    components::mono(theme::size::MONO_COUNTER + bump, TEXT_TERTIARY, short_path)
                        .min_w_0()
                        .overflow_hidden(),
                ),
        );

    let bottom = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .min_w_0()
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.0))
                .children(ws.sources.iter().copied().map(|s| source_tag_chip(s, bump))),
        )
        .child(
            components::mono(theme::size::MONO_COUNTER + bump, TEXT_TERTIARY, meta).flex_shrink_0(),
        );

    div().flex_1().min_w_0().child(
        div()
            .id(SharedString::from(format!("workspace-card-{idx}")))
            .flex()
            .flex_col()
            .min_w_0()
            .gap(px(10.0))
            .p(px(12.0))
            .rounded(px(10.0))
            .bg(if selected {
                BG_SELECTED_TINT
            } else {
                BG_ELEVATED
            })
            .border_1()
            .border_color(if selected {
                BORDER_PRIMARY
            } else {
                BORDER_CARD
            })
            .hover(|s| s.bg(if selected { BG_SELECTED_TINT } else { BG_TONAL }))
            .cursor_pointer()
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                let st = ui_state(cx);
                if !st.selected_paths.remove(&toggle_path) {
                    st.selected_paths.insert(toggle_path.clone());
                }
                st.selection_initialized = true;
                st.user_edited_selection = true;
                cx.notify();
            }))
            .child(top)
            .child(bottom),
    )
}

pub(super) fn render_opt_in_row(
    keep_older: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    div().child(
        div()
            .id("workspace-picker-keep-older")
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .h(px(40.0))
            .px(px(14.0))
            .gap(px(10.0))
            .rounded(px(10.0))
            .bg(BG_ELEVATED)
            .border_1()
            .border_color(BORDER_CARD)
            .hover(|s| s.bg(BG_TONAL))
            .cursor_pointer()
            .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                let st = ui_state(cx);
                st.keep_older_history_background = !st.keep_older_history_background;
                cx.notify();
            }))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .flex_1()
                    .min_w_0()
                    .child(picker_checkbox(keep_older))
                    .child(
                        components::text(
                            theme::size::CHROME + bump,
                            TEXT_BODY,
                            "Keep older history available to import in background",
                        )
                        .overflow_hidden(),
                    ),
            )
            .child(
                components::text(
                    theme::size::CHROME_SMALL + bump,
                    STATE_RUNNING,
                    "Non-destructive",
                )
                .font_weight(FontWeight::MEDIUM)
                .flex_shrink_0(),
            ),
    )
}

pub(super) fn render_primary_footer(
    summary: &WorkspacePickerSummary,
    batch: &OnboardingBatchState,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let count = summary.selected_count;
    let running = batch.phase == OnboardingBatchPhase::Running;
    let enabled = count > 0 && !running && !summary.scanning;
    let cta_label = if running {
        format!(
            "Importing workspaces ({}/{})…",
            batch.completed, batch.total
        )
    } else if summary.scanning {
        "Scanning…".to_owned()
    } else if count > 0 {
        format!("Import {count} repo{} →", if count == 1 { "" } else { "s" })
    } else {
        "Select repos to import".to_owned()
    };
    let cta = div()
        .id("workspace-picker-import-cta")
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .h(px(34.0))
        .px(px(16.0))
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
                .on_click(cx.listener(|session, _: &ClickEvent, _, cx| {
                    trigger_workspace_import(session, cx);
                }))
        })
        .child(cta_label);

    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .pt(px(4.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(components::icon("shield-check", 13.0, STATE_RUNNING))
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    TEXT_TERTIARY,
                    "Originals stay untouched on disk · read-only discovery",
                )),
        )
        .child(cta)
}
