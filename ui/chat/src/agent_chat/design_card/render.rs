//! Rendering and header controls for inline `.akdesign` chat cards.

use std::sync::Arc;

use gpui::{
    AnyElement, ClickEvent, Context, Div, Entity, FontWeight, ImageSource, InteractiveElement,
    IntoElement, ObjectFit, ParentElement, SharedString, Stateful, StatefulInteractiveElement,
    Styled, StyledImage as _, div, img, px,
};

use crate::chat_view::late;
use crate::v1::{self, Attachment, TranscriptItem};
use akort_ui_design::design_inspector::akdesign::{AkDesignScopeKey, AkDesignSource};
use akort_ui_design::design_inspector::open::open_design_inspector_akdesign_with_target;
use akort_ui_kit::components;
use akort_ui_kit::components::Tone;
use akort_ui_kit::theme::{self, radius};
use akort_ui_session::session::{AgentTarget, DesktopSession};

use super::super::row_height::RowRef;
use super::{
    AkDesignCardCache, AkDesignCardStatus, AkDesignCardViewMode, attachment_card_cache_key,
    attachment_design_ext, attachment_display_title, card_view_mode, refresh_design_card,
    scoped_target_for_source, start_attachment_card_load, start_card_load, toggle_card_view_mode,
};

const MAX_INLINE_SOURCE_PREVIEW_CHARS: usize = 4_000;
const CARD_MAX_WIDTH: f32 = 760.0;
const PREVIEW_MAX_HEIGHT: f32 = 260.0;

fn hrow(gap: f32) -> Div {
    div().flex().flex_row().items_center().gap(px(gap))
}

fn vbox() -> Div {
    div().w_full().flex().flex_col()
}

fn card_button(
    id: String,
    glyph: Option<&'static str>,
    label: &'static str,
    bump: f32,
) -> Stateful<Div> {
    let debug_id = id.clone();
    hrow(5.0)
        .id(SharedString::from(id))
        .debug_selector(move || debug_id.clone())
        .flex_none()
        .h(px(24.0))
        .px(px(6.0))
        .rounded(px(radius::BTN))
        .hover(|s| s.bg(theme::RAISED).text_color(theme::INK))
        .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme::MUTED)
        .cursor_pointer()
        .children(glyph.map(|g| components::icon(g, 12.0, theme::TERTIARY)))
        .child(label)
}

fn counted(count: u32, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

fn status_label(status: &AkDesignCardStatus) -> (String, Tone) {
    match status {
        AkDesignCardStatus::Loading { .. } => ("Rendering".into(), Tone::Info),
        AkDesignCardStatus::Unavailable { .. } => ("Unavailable".into(), Tone::Warn),
        AkDesignCardStatus::Error { .. } => ("Failed".into(), Tone::Danger),
        AkDesignCardStatus::Ready { response: r, .. } => {
            let overlaps = r
                .diagnostics
                .iter()
                .filter(|d| d.rule.contains("overlap"))
                .count();
            if r.error_count > 0 {
                (counted(r.error_count, "error", "errors"), Tone::Danger)
            } else if r.warning_count > 0 {
                let label = if overlaps > 0 {
                    counted(overlaps as u32, "overlap", "overlaps")
                } else {
                    counted(r.warning_count, "warning", "warnings")
                };
                (label, Tone::Warn)
            } else if !r.check_passed {
                ("Check failed".into(), Tone::Danger)
            } else {
                ("0 errors".into(), Tone::Positive)
            }
        }
    }
}

fn status_pill(status: &AkDesignCardStatus) -> Div {
    let (label, tone) = status_label(status);
    components::state_pill(label, tone.fg(), tone.fill())
}

enum RetryAction {
    Source(AkDesignScopeKey, Box<v1::Target>, AkDesignSource),
    Attachment(AgentTarget, Box<TranscriptItem>, Box<Attachment>),
}

struct CardShell<'a> {
    card_key: String,
    cache_key: String,
    scope: AkDesignScopeKey,
    scoped_target: v1::Target,
    title_fallback: String,
    pill_label: &'static str,
    status: AkDesignCardStatus,
    raw_source: Option<&'a str>,
    open_target: Option<AkDesignSource>,
    retry: RetryAction,
    row: Option<RowRef>,
    bump: f32,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_inline_design_card(
    session: &DesktopSession,
    session_entity: &Entity<DesktopSession>,
    target: Option<&AgentTarget>,
    card_key: String,
    row: Option<RowRef>,
    source: &AkDesignSource,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let (scoped_target, scope) = scoped_target_for_source(session, target, source);
    let cache_key = source.cache_key(&scope.environment_id, &scope.mission_id, &scope.project_id);
    let raw_source = match source {
        AkDesignSource::Inline { source, .. } => Some(source.as_str()),
        AkDesignSource::WorkspaceFile { .. } | AkDesignSource::Attachment { .. } => None,
    };
    render_card_shell(
        session_entity,
        CardShell {
            card_key,
            cache_key,
            scope: scope.clone(),
            scoped_target: scoped_target.clone(),
            title_fallback: source.display_title(),
            pill_label: source.pill_label(),
            status: start_card_load(session, target, source.clone(), cx),
            raw_source,
            open_target: Some(source.clone()),
            retry: RetryAction::Source(scope, Box::new(scoped_target), source.clone()),
            row,
            bump,
        },
        cx,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_attachment_design_card(
    session: &DesktopSession,
    session_entity: &Entity<DesktopSession>,
    target: &AgentTarget,
    item: &TranscriptItem,
    attachment: &Attachment,
    card_key: String,
    row: Option<RowRef>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let (scoped_target, resolved_pid) = session.build_preview_target_for_agent(Some(target));
    let scope = AkDesignScopeKey::from_target(&scoped_target, &resolved_pid);
    let cache_key = attachment_card_cache_key(session, target, attachment);
    let (status, resolved) = start_attachment_card_load(session, target, item, attachment, cx);
    let title_fallback = attachment_display_title(attachment);
    let pill_label = attachment_design_ext(attachment).unwrap_or(".akdesign");
    let open_target = resolved.as_ref().map(|src| AkDesignSource::Inline {
        title: title_fallback.clone(),
        source: src.clone(),
        pill: pill_label,
    });
    render_card_shell(
        session_entity,
        CardShell {
            card_key,
            cache_key,
            scope,
            scoped_target,
            title_fallback,
            pill_label,
            status,
            raw_source: resolved.as_deref(),
            open_target,
            retry: RetryAction::Attachment(
                target.clone(),
                Box::new(item.clone()),
                Box::new(attachment.clone()),
            ),
            row,
            bump,
        },
        cx,
    )
}

fn render_card_shell(
    session_entity: &Entity<DesktopSession>,
    mut shell: CardShell<'_>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    match shell.status {
        AkDesignCardStatus::Loading { generation: 0 } => late::waits_for_slot(cx),
        AkDesignCardStatus::Loading { .. } => late::waits_for(&shell.cache_key, cx),
        _ => {}
    }
    let bump = shell.bump;
    let view_mode = shell.raw_source.map_or(AkDesignCardViewMode::Preview, |_| {
        card_view_mode(&shell.card_key, cx)
    });
    let title = match &shell.status {
        AkDesignCardStatus::Ready { response, .. } if !response.title.trim().is_empty() => {
            response.title.clone()
        }
        _ => shell.title_fallback.clone(),
    };

    let mut controls = hrow(2.0).flex_none();
    if shell.raw_source.is_some() {
        let (k, ent) = (shell.card_key.clone(), session_entity.clone());
        let row = shell.row.clone();
        let lbl = if view_mode == AkDesignCardViewMode::Source {
            "Preview"
        } else {
            "Source"
        };
        controls = controls.child(
            card_button(format!("akd-toggle-{k}"), Some("file-text"), lbl, bump).on_click(
                move |_: &ClickEvent, _, cx| {
                    toggle_card_view_mode(&k, cx);
                    if let Some(row) = &row {
                        row.height_changed(cx);
                    }
                    ent.update(cx, |_, cx| cx.notify());
                },
            ),
        );
    }
    if let Some(refresh_src @ AkDesignSource::WorkspaceFile { .. }) = shell.open_target.as_ref()
        && !matches!(shell.status, AkDesignCardStatus::Loading { .. })
    {
        let (ent, src, scope, tgt) = (
            session_entity.clone(),
            refresh_src.clone(),
            shell.scope.clone(),
            shell.scoped_target.clone(),
        );
        controls = controls.child(
            card_button(
                format!("akd-refresh-{}", shell.card_key),
                Some("rotate-cw"),
                "Refresh",
                bump,
            )
            .on_click(move |_: &ClickEvent, _, cx| {
                let (src, scope, tgt) = (src.clone(), scope.clone(), tgt.clone());
                ent.update(cx, |s, cx| {
                    refresh_design_card(s, src, &scope, tgt, cx);
                });
            }),
        );
    }
    if let Some(open_source) = shell.open_target.take() {
        let (ent, id, open_target_scope) = (
            session_entity.clone(),
            format!("akd-open-{}", shell.card_key),
            shell.scoped_target.clone(),
        );
        controls = controls.child(card_button(id, None, "Open canvas", bump).on_click(
            move |_: &ClickEvent, _, cx| {
                let src = open_source.clone();
                let tgt = open_target_scope.clone();
                ent.update(cx, |s, cx| {
                    open_design_inspector_akdesign_with_target(s, src, Some(tgt), cx)
                });
            },
        ));
    }

    let header = hrow(8.0)
        .w_full()
        .justify_between()
        .child(
            card_heading(&shell.card_key, title, shell.pill_label, bump)
                .child(status_pill(&shell.status)),
        )
        .child(controls);
    let card_key = shell.card_key.clone();
    let body = match (view_mode, shell.raw_source) {
        (AkDesignCardViewMode::Source, Some(src)) => {
            render_source_body(src, bump).into_any_element()
        }
        _ => render_preview_body(session_entity, shell),
    };
    card_frame(&card_key, header, body)
}

fn card_heading(card_key: &str, title: String, pill_label: &'static str, bump: f32) -> Div {
    let pill_id = format!("akd-pill-{card_key}-{pill_label}");
    hrow(8.0)
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .child(components::icon("layers", 14.0, theme::MUTED))
        .child(
            components::title(theme::size::NODE_TITLE + bump, title)
                .min_w_0()
                .truncate(),
        )
        .child(
            components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::TERTIARY,
                pill_label,
            )
            .flex_none()
            .debug_selector(move || pill_id.clone()),
        )
}

fn card_frame(card_key: &str, header: Div, body: AnyElement) -> AnyElement {
    components::card()
        .id(SharedString::from(format!("akd-card-{card_key}")))
        .w_full()
        .max_w(px(CARD_MAX_WIDTH))
        .gap(px(10.0))
        .p(px(14.0))
        .child(header)
        .child(components::sub_card().w_full().child(body))
        .into_any_element()
}

fn render_source_body(source: &str, bump: f32) -> Div {
    let clipped = if source.chars().count() > MAX_INLINE_SOURCE_PREVIEW_CHARS {
        let head: String = source
            .chars()
            .take(MAX_INLINE_SOURCE_PREVIEW_CHARS)
            .collect();
        format!("{head}\n… (truncated)")
    } else {
        source.to_owned()
    };
    div()
        .w_full()
        .px(px(12.0))
        .py(px(10.0))
        .font_family(theme::FONT_MONO)
        .text_size(px(12.0 + bump))
        .line_height(px(18.0 + bump))
        .text_color(theme::INK)
        .child(SharedString::from(clipped))
}

/// The design's source without a preview: no daemon render, no artifact and no way into a thread's canvas.
pub fn render_inert_design_card(
    card_key: String,
    source: &AkDesignSource,
    bump: f32,
) -> AnyElement {
    let text = match source {
        AkDesignSource::Inline { source, .. } => source.as_str(),
        AkDesignSource::WorkspaceFile { rel_path, .. } => rel_path.as_str(),
        AkDesignSource::Attachment { file_name, .. } => file_name.as_str(),
    };
    let header =
        card_heading(&card_key, source.display_title(), source.pill_label(), bump).w_full();
    let body = render_source_body(text, bump).into_any_element();
    card_frame(&card_key, header, body)
}

fn render_preview_body(
    session_entity: &Entity<DesktopSession>,
    shell: CardShell<'_>,
) -> AnyElement {
    let (bump, card_key, cache_key, retry) =
        (shell.bump, shell.card_key, shell.cache_key, shell.retry);
    let meta = |s: String| components::metadata(theme::size::TRAY_LABEL + bump, s);
    match &shell.status {
        AkDesignCardStatus::Loading { .. } => hrow(8.0)
            .w_full()
            .px(px(12.0))
            .py(px(18.0))
            .child(components::icon("scan-eye", 13.0, theme::MUTED))
            .child(meta(format!("Rendering {} preview…", shell.pill_label)))
            .into_any_element(),
        AkDesignCardStatus::Ready {
            response,
            image,
            image_error,
        } => {
            let main = if let Some(render_img) = image {
                let pic = img(ImageSource::Render(Arc::clone(render_img)))
                    .max_w_full()
                    .max_h(px(PREVIEW_MAX_HEIGHT))
                    .object_fit(ObjectFit::Contain)
                    .rounded(px(radius::CHIP));
                hrow(0.0).w_full().p(px(10.0)).justify_center().child(pic)
            } else {
                let fallback = "Rendered without PNG image preview".to_owned();
                div()
                    .p(px(12.0))
                    .child(meta(image_error.clone().unwrap_or(fallback)))
            };
            let cached = if response.cache_hit { " · cached" } else { "" };
            let diag = if response.diagnostics.is_empty() {
                String::new()
            } else {
                format!(" · {} notes", response.diagnostics.len())
            };
            let footer = format!("{}×{} px{cached}{diag}", response.width, response.height);
            let foot = div()
                .w_full()
                .px(px(10.0))
                .py(px(5.0))
                .border_t_1()
                .border_color(theme::HAIRLINE)
                .child(meta(footer));
            vbox().child(main).child(foot).into_any_element()
        }
        AkDesignCardStatus::Unavailable { reason }
        | AkDesignCardStatus::Error { message: reason } => {
            let retry_entity = session_entity.clone();
            let info = hrow(6.0)
                .min_w_0()
                .child(components::icon("info", 13.0, theme::MUTED))
                .child(meta(reason.clone()));
            let btn = card_button(format!("akd-retry-{card_key}"), None, "Retry", bump).on_click(
                move |_: &ClickEvent, _, cx| match &retry {
                    RetryAction::Source(scope, tgt, src) => {
                        let (scope, tgt, src) = (scope.clone(), (**tgt).clone(), src.clone());
                        retry_entity.update(cx, |s, cx| {
                            refresh_design_card(s, src, &scope, tgt, cx);
                        });
                    }
                    RetryAction::Attachment(t, i, a) => {
                        cx.default_global::<AkDesignCardCache>().remove(&cache_key);
                        retry_entity.update(cx, |s, cx| {
                            start_attachment_card_load(s, t, i, a, cx);
                            cx.notify();
                        });
                    }
                },
            );
            hrow(8.0)
                .w_full()
                .justify_between()
                .px(px(12.0))
                .py(px(10.0))
                .child(info)
                .child(btn)
                .into_any_element()
        }
    }
}
