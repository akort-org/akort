//! Rendering and header controls for inline `.akdesign` chat cards.

use std::sync::Arc;

use gpui::{
    AnyElement, ClickEvent, Context, Div, Entity, FontWeight, ImageSource, InteractiveElement,
    IntoElement, ObjectFit, ParentElement, SharedString, Stateful, StatefulInteractiveElement,
    Styled, StyledImage as _, div, img, px,
};

use crate::components;
use crate::session::{AgentTarget, DesktopSession};
use crate::theme::{self, AgentState};
use crate::v1::{self, Attachment, TranscriptItem};
use crate::views::design_inspector::akdesign::{AkDesignScopeKey, AkDesignSource};
use crate::views::details;

use super::{
    AkDesignCardCache, AkDesignCardStatus, AkDesignCardViewMode, attachment_card_cache_key,
    attachment_design_ext, attachment_display_title, card_view_mode, refresh_design_card,
    scoped_target_for_source, start_attachment_card_load, start_card_load, toggle_card_view_mode,
};

const MAX_INLINE_SOURCE_PREVIEW_CHARS: usize = 4_000;
const CARD_MAX_WIDTH: f32 = 520.0;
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
    accent: bool,
    bump: f32,
) -> Stateful<Div> {
    let debug_id = id.clone();
    let (b, hb, tc, ic) = if accent {
        (
            theme::ACCENT.alpha(0.45),
            theme::ACCENT.hsla(),
            theme::ACCENT,
            theme::ACCENT,
        )
    } else {
        (
            theme::LINE.hsla(),
            theme::ACCENT.alpha(0.5),
            theme::INK,
            theme::MUTED,
        )
    };
    hrow(4.0)
        .id(SharedString::from(id))
        .debug_selector(move || debug_id.clone())
        .h(px(24.0))
        .px(px(8.0))
        .rounded(px(5.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(b)
        .hover(move |s| s.bg(theme::RAISED).border_color(hb))
        .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
        .font_weight(FontWeight::MEDIUM)
        .text_color(tc)
        .cursor_pointer()
        .children(glyph.map(|g| components::icon(g, 11.0, ic)))
        .child(label)
}

fn status_badge(status: &AkDesignCardStatus, bump: f32) -> Div {
    let (wcol, rcol, pcol) = (
        AgentState::NeedsYou.color(),
        theme::DANGER,
        AgentState::Running.color(),
    );
    let (label, fill, col) = match status {
        AkDesignCardStatus::Loading { .. } => (
            "RENDERING".into(),
            theme::STATUS_BLUE,
            AgentState::Waiting.color(),
        ),
        AkDesignCardStatus::Unavailable { .. } => ("UNAVAILABLE".into(), theme::STATUS_WARN, wcol),
        AkDesignCardStatus::Error { .. } => ("ERROR".into(), theme::STATUS_RED, rcol),
        AkDesignCardStatus::Ready { response: r, .. } => {
            match (r.error_count, r.warning_count, r.check_passed) {
                (e, _, _) if e > 0 => (format!("{e} ERR"), theme::STATUS_RED, rcol),
                (_, 0, false) => ("FAIL".into(), theme::STATUS_RED, rcol),
                (_, w, _) if w > 0 => (format!("{w} WARN"), theme::STATUS_WARN, wcol),
                _ => ("PASS".into(), theme::STATUS_POSITIVE, pcol),
            }
        }
    };
    hrow(0.0)
        .h(px(20.0))
        .px(px(7.0))
        .rounded(px(5.0))
        .bg(fill)
        .text_size(theme::type_px(theme::size::TRAY_LABEL, bump))
        .text_color(col)
        .font_weight(FontWeight::MEDIUM)
        .child(label)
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
    bump: f32,
}

#[allow(clippy::too_many_arguments)]
pub fn render_inline_design_card(
    session: &DesktopSession,
    session_entity: &Entity<DesktopSession>,
    target: Option<&AgentTarget>,
    card_key: String,
    source: &AkDesignSource,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let (scoped_target, scope) = scoped_target_for_source(session, target, source);
    let cache_key = source.cache_key(&scope.environment_id, &scope.mission_id, &scope.project_id);
    let raw_source = match source {
        AkDesignSource::Inline { source, .. } => Some(source.as_str()),
        AkDesignSource::WorkspaceFile { .. } => None,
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
            bump,
        },
        cx,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn render_attachment_design_card(
    session: &DesktopSession,
    session_entity: &Entity<DesktopSession>,
    target: &AgentTarget,
    item: &TranscriptItem,
    attachment: &Attachment,
    card_key: String,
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

    let mut controls = hrow(6.0);
    if shell.raw_source.is_some() {
        let (k, ent) = (shell.card_key.clone(), session_entity.clone());
        let lbl = if view_mode == AkDesignCardViewMode::Source {
            "Preview"
        } else {
            "Source"
        };
        controls = controls.child(
            card_button(
                format!("akd-toggle-{k}"),
                Some("file-text"),
                lbl,
                false,
                bump,
            )
            .on_click(move |_: &ClickEvent, _, cx| {
                toggle_card_view_mode(&k, cx);
                ent.update(cx, |_, cx| cx.notify());
            }),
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
                false,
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
        controls = controls.child(
            card_button(
                id,
                Some("drafting-compass"),
                "Open in Design Inspector",
                true,
                bump,
            )
            .on_click(move |_: &ClickEvent, _, cx| {
                let src = open_source.clone();
                let tgt = open_target_scope.clone();
                ent.update(cx, |s, cx| {
                    details::open_design_inspector_akdesign_with_target(s, src, Some(tgt), cx)
                });
            }),
        );
    }

    let pill_id = format!("akd-pill-{}-{}", shell.card_key, shell.pill_label);
    let header = hrow(8.0)
        .w_full()
        .justify_between()
        .px(px(10.0))
        .py(px(7.0))
        .bg(theme::RAISED)
        .border_b_1()
        .border_color(theme::LINE)
        .child(
            hrow(6.0)
                .min_w_0()
                .overflow_hidden()
                .child(components::icon("layers", 13.0, theme::ACCENT))
                .child(
                    components::text(theme::size::CHROME_SMALL + bump, theme::INK, title)
                        .font_weight(FontWeight::SEMIBOLD)
                        .truncate(),
                )
                .child(
                    components::pill_chip(shell.pill_label, true)
                        .h(px(20.0))
                        .debug_selector(move || pill_id.clone()),
                )
                .child(status_badge(&shell.status, bump)),
        )
        .child(controls);
    let card_id = format!("akd-card-{}", shell.card_key);
    let body = match (view_mode, shell.raw_source) {
        (AkDesignCardViewMode::Source, Some(src)) => {
            let clipped = if src.chars().count() > MAX_INLINE_SOURCE_PREVIEW_CHARS {
                let head: String = src.chars().take(MAX_INLINE_SOURCE_PREVIEW_CHARS).collect();
                format!("{head}\n… (truncated)")
            } else {
                src.to_owned()
            };
            div()
                .w_full()
                .px(px(12.0))
                .py(px(10.0))
                .bg(theme::NAV)
                .font_family(theme::FONT_MONO)
                .text_size(px(12.0 + bump))
                .line_height(px(18.0 + bump))
                .text_color(theme::INK)
                .child(SharedString::from(clipped))
                .into_any_element()
        }
        _ => render_preview_body(session_entity, shell),
    };
    vbox()
        .id(SharedString::from(card_id))
        .max_w(px(CARD_MAX_WIDTH))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::LINE)
        .overflow_hidden()
        .child(header)
        .child(body)
        .into_any_element()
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
            .bg(theme::NAV)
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
                    .rounded(px(4.0));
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
                format!(" · {} diag", response.diagnostics.len())
            };
            let footer = format!("{}×{} px{cached}{diag}", response.width, response.height);
            let foot = div()
                .w_full()
                .px(px(10.0))
                .py(px(5.0))
                .border_t_1()
                .border_color(theme::LINE)
                .bg(theme::PANEL)
                .child(meta(footer));
            vbox()
                .bg(theme::NAV)
                .child(main)
                .child(foot)
                .into_any_element()
        }
        AkDesignCardStatus::Unavailable { reason }
        | AkDesignCardStatus::Error { message: reason } => {
            let retry_entity = session_entity.clone();
            let info = hrow(6.0)
                .min_w_0()
                .child(components::icon("info", 13.0, theme::MUTED))
                .child(meta(reason.clone()));
            let btn = card_button(format!("akd-retry-{card_key}"), None, "Retry", false, bump)
                .h(px(22.0))
                .rounded(px(4.0))
                .on_click(move |_: &ClickEvent, _, cx| match &retry {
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
                });
            hrow(8.0)
                .w_full()
                .justify_between()
                .px(px(12.0))
                .py(px(10.0))
                .bg(theme::NAV)
                .child(info)
                .child(btn)
                .into_any_element()
        }
    }
}
