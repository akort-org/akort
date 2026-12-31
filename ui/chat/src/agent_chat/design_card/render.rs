//! Draws a design card: name, status and buttons, then the picture, the source or what went wrong.

use std::sync::Arc;

use gpui::{
    AnyElement, App, ClickEvent, Context, Div, Entity, FontWeight, ImageSource, InteractiveElement,
    IntoElement, ObjectFit, ParentElement, SharedString, Stateful, StatefulInteractiveElement,
    Styled, StyledImage as _, div, img, px,
};

use crate::chat_view::late;
use crate::v1::{self, Attachment, TranscriptItem};
use akort_proto::DesignFileKind;
use akort_ui_design::design_inspector::akdesign::{AkDesignScopeKey, AkDesignSource};
use akort_ui_design::design_inspector::open::open_design_inspector_akdesign_with_target;
use akort_ui_design::design_inspector::{attach_refusal, suffix_of};
use akort_ui_kit::components;
use akort_ui_kit::components::Tone;
use akort_ui_kit::theme::{self, radius};
use akort_ui_session::session::{AgentTarget, DesktopSession};

use super::super::row_height::RowRef;
use super::source_text::{CardText, clip, ensure_text, has_text, wait_key};
use super::{
    AkDesignCardCache, AkDesignCardStatus, AkDesignCardViewMode, attachment_design_source,
    card_view_mode, refresh_design_card, scoped_target_for_source, start_card_load,
    toggle_card_view_mode,
};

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

pub(super) fn status_label(status: &AkDesignCardStatus) -> (String, Tone) {
    match status {
        AkDesignCardStatus::Loading { .. } => ("Rendering".into(), Tone::Info),
        AkDesignCardStatus::Unavailable { .. } => ("Unavailable".into(), Tone::Warn),
        AkDesignCardStatus::Error { .. } => ("Failed".into(), Tone::Danger),
        AkDesignCardStatus::Ready { image: None, .. } => ("Preview failed".into(), Tone::Danger),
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

fn status_pill(card_key: &str, status: &AkDesignCardStatus) -> Div {
    let (label, tone) = status_label(status);
    let id = format!("akd-status-{card_key}-{label}");
    components::state_pill(label, tone.fg(), tone.fill()).debug_selector(move || id)
}

/// One design in one place, with all that its buttons act on.
struct Card<'a> {
    card_key: String,
    cache_key: String,
    scope: AkDesignScopeKey,
    target: v1::Target,
    source: &'a AkDesignSource,
    status: AkDesignCardStatus,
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
    let card = Card {
        card_key,
        cache_key: source.cache_key(&scope.environment_id, &scope.mission_id, &scope.project_id),
        status: start_card_load(session, target, source.clone(), cx),
        scope,
        target: scoped_target,
        source,
        row,
        bump,
    };
    match card.status {
        AkDesignCardStatus::Loading { generation: 0 } => late::waits_for_slot(cx),
        AkDesignCardStatus::Loading { .. } => late::waits_for(&card.cache_key, cx),
        _ => {}
    }
    let shows_source =
        has_text(source) && card_view_mode(&card.card_key, cx) == AkDesignCardViewMode::Source;
    let text = if shows_source {
        ensure_text(session, source, &card.target, &card.cache_key, cx)
    } else {
        None
    };
    if matches!(text, Some(CardText::Loading { .. })) {
        late::waits_for(&wait_key(&card.cache_key), cx);
    }

    let title = match &card.status {
        AkDesignCardStatus::Ready { response, .. } if !response.title.trim().is_empty() => {
            response.title.clone()
        }
        _ => source.display_title(),
    };
    let heading = card_heading(&card.card_key, title, source.pill_label(), bump);
    let status = status_pill(&card.card_key, &card.status);
    let controls = render_controls(&card, session_entity, shows_source);
    let body = match text {
        Some(text) => render_text(&card, session_entity, text),
        None => render_preview_body(&card, session_entity),
    };
    card_frame(&card.card_key, header(heading, status, controls), body)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_attachment_design_card(
    session: &DesktopSession,
    session_entity: &Entity<DesktopSession>,
    target: &AgentTarget,
    item: &TranscriptItem,
    attachment: &Attachment,
    kind: DesignFileKind,
    card_key: String,
    row: Option<RowRef>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    match attachment_design_source(item, attachment, kind) {
        Ok(source) => render_inline_design_card(
            session,
            session_entity,
            Some(target),
            card_key,
            row,
            &source,
            bump,
            cx,
        ),
        Err(message) => {
            let name = match attachment.name.trim() {
                "" => "Attached design",
                name => name,
            };
            let heading = card_heading(&card_key, name.to_owned(), suffix_of(kind), bump);
            let body = render_failure(&card_key, vec![message.clone()], None, bump);
            let status = status_pill(&card_key, &AkDesignCardStatus::Error { message });
            card_frame(&card_key, header(heading, status, Vec::new()), body)
        }
    }
}

/// Status and buttons have their own row, and wrap there, so that the name keeps its width.
fn header(heading: Div, status: Div, controls: Vec<Stateful<Div>>) -> Div {
    let actions = hrow(6.0)
        .w_full()
        .min_w_0()
        .flex_wrap()
        .child(status)
        .children(controls);
    vbox().gap(px(6.0)).child(heading.w_full()).child(actions)
}

fn render_controls(
    card: &Card<'_>,
    session_entity: &Entity<DesktopSession>,
    shows_source: bool,
) -> Vec<Stateful<Div>> {
    let (key, bump) = (&card.card_key, card.bump);
    let mut controls = Vec::new();
    if has_text(card.source) {
        let label = if shows_source { "Preview" } else { "Source" };
        let (key, row, session) = (key.clone(), card.row.clone(), session_entity.clone());
        let id = format!("akd-toggle-{key}");
        controls.push(card_button(id, Some("file-text"), label, bump).on_click(
            move |_: &ClickEvent, _, cx| {
                toggle_card_view_mode(&key, cx);
                redraw(&session, row.as_ref(), cx);
            },
        ));
    }
    let is_loading = matches!(card.status, AkDesignCardStatus::Loading { .. });
    if matches!(card.source, AkDesignSource::WorkspaceFile { .. }) && !is_loading {
        let id = format!("akd-refresh-{key}");
        let button = card_button(id, Some("rotate-cw"), "Refresh", bump);
        controls.push(render_again(button, card, session_entity));
    }
    let (session, source, target) = (
        session_entity.clone(),
        card.source.clone(),
        card.target.clone(),
    );
    let id = format!("akd-open-{key}");
    controls.push(card_button(id, None, "Open canvas", bump).on_click(
        move |_: &ClickEvent, _, cx| {
            let (source, target) = (source.clone(), target.clone());
            session.update(cx, |s, cx| {
                open_design_inspector_akdesign_with_target(s, source, Some(target), cx)
            });
        },
    ));
    controls
}

fn redraw(session: &Entity<DesktopSession>, row: Option<&RowRef>, cx: &mut App) {
    if let Some(row) = row {
        row.height_changed(cx);
    }
    session.update(cx, |_, cx| cx.notify());
}

/// Makes `button` ask the host for the preview again.
fn render_again(
    button: Stateful<Div>,
    card: &Card<'_>,
    session: &Entity<DesktopSession>,
) -> Stateful<Div> {
    let (session, row) = (session.clone(), card.row.clone());
    let (source, scope, target) = (card.source.clone(), card.scope.clone(), card.target.clone());
    button.on_click(move |_: &ClickEvent, _, cx| {
        let (source, target) = (source.clone(), target.clone());
        session.update(cx, |s, cx| {
            refresh_design_card(s, source, &scope, target, cx);
        });
        redraw(&session, row.as_ref(), cx);
    })
}

fn card_heading(card_key: &str, title: String, pill_label: &'static str, bump: f32) -> Div {
    let pill_id = format!("akd-pill-{card_key}-{pill_label}");
    let title_id = format!("akd-title-{card_key}");
    hrow(8.0)
        .min_w_0()
        .child(components::icon("layers", 14.0, theme::MUTED))
        .child(
            components::title(theme::size::NODE_TITLE + bump, title)
                .debug_selector(move || title_id)
                .flex_1()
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
            .debug_selector(move || pill_id),
        )
}

fn card_frame(card_key: &str, header: Div, body: AnyElement) -> AnyElement {
    let id = format!("akd-card-{card_key}");
    components::card()
        .id(SharedString::from(id.clone()))
        .debug_selector(move || id)
        .w_full()
        .max_w(px(CARD_MAX_WIDTH))
        .gap(px(10.0))
        .p(px(14.0))
        .child(header)
        .child(components::sub_card().w_full().child(body))
        .into_any_element()
}

fn render_source_body(text: SharedString, bump: f32) -> Div {
    div()
        .w_full()
        .px(px(12.0))
        .py(px(10.0))
        .font_family(theme::FONT_MONO)
        .text_size(px(12.0 + bump))
        .line_height(px(18.0 + bump))
        .text_color(theme::INK)
        .child(text)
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
    let body = render_source_body(clip(text), bump).into_any_element();
    card_frame(&card_key, header, body)
}

fn meta(text: String, bump: f32) -> Div {
    components::metadata(theme::size::TRAY_LABEL + bump, text)
}

fn render_waiting(text: String, bump: f32) -> AnyElement {
    hrow(8.0)
        .w_full()
        .px(px(12.0))
        .py(px(18.0))
        .child(components::icon("scan-eye", 13.0, theme::MUTED))
        .child(meta(text, bump))
        .into_any_element()
}

/// The reasons wrap beside the button and never run under it.
fn render_failure(
    card_key: &str,
    reasons: Vec<String>,
    retry: Option<Stateful<Div>>,
    bump: f32,
) -> AnyElement {
    let id = format!("akd-reason-{card_key}");
    let reasons = reasons.into_iter().map(|reason| meta(reason, bump));
    let words = div()
        .debug_selector(move || id)
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .gap(px(4.0))
        .children(reasons);
    let info = hrow(6.0)
        .flex_1()
        .min_w_0()
        .child(components::icon("info", 13.0, theme::MUTED))
        .child(words);
    hrow(8.0)
        .w_full()
        .px(px(12.0))
        .py(px(10.0))
        .child(info)
        .children(retry)
        .into_any_element()
}

fn retry_button(card: &Card<'_>) -> Stateful<Div> {
    card_button(
        format!("akd-retry-{}", card.card_key),
        None,
        "Retry",
        card.bump,
    )
}

fn render_text(card: &Card<'_>, session: &Entity<DesktopSession>, text: CardText) -> AnyElement {
    match text {
        CardText::Loading { .. } => render_waiting("Loading the source…".to_owned(), card.bump),
        CardText::Ready(text) => render_source_body(text, card.bump).into_any_element(),
        CardText::Failed(reason) => {
            let (session, row) = (session.clone(), card.row.clone());
            let cache_key = card.cache_key.clone();
            let retry = retry_button(card).on_click(move |_: &ClickEvent, _, cx| {
                cx.default_global::<AkDesignCardCache>()
                    .forget_text(&cache_key);
                redraw(&session, row.as_ref(), cx);
            });
            render_failure(&card.card_key, vec![reason], Some(retry), card.bump)
        }
    }
}

/// The host takes only lower-case suffixes, so for such a file a retry alone never helps.
pub(super) fn failure_reasons(source: &AkDesignSource, reason: &str) -> Vec<String> {
    let is_project_file = matches!(source, AkDesignSource::WorkspaceFile { .. });
    let hint = is_project_file.then(|| attach_refusal(source)).flatten();
    [reason.to_owned()].into_iter().chain(hint).collect()
}

fn render_preview_failure(
    card: &Card<'_>,
    session: &Entity<DesktopSession>,
    reason: &str,
) -> AnyElement {
    let reasons = failure_reasons(card.source, reason);
    let retry = render_again(retry_button(card), card, session);
    render_failure(&card.card_key, reasons, Some(retry), card.bump)
}

fn render_preview_body(card: &Card<'_>, session: &Entity<DesktopSession>) -> AnyElement {
    let bump = card.bump;
    match &card.status {
        AkDesignCardStatus::Loading { .. } => {
            let kind = card.source.pill_label();
            render_waiting(format!("Rendering {kind} preview…"), bump)
        }
        AkDesignCardStatus::Unavailable { reason }
        | AkDesignCardStatus::Error { message: reason } => {
            render_preview_failure(card, session, reason)
        }
        AkDesignCardStatus::Ready {
            image: None,
            image_error,
            ..
        } => {
            let reason = image_error.as_deref();
            render_preview_failure(card, session, reason.unwrap_or("The picture is missing"))
        }
        AkDesignCardStatus::Ready {
            response,
            image: Some(picture),
            ..
        } => {
            let picture = img(ImageSource::Render(Arc::clone(picture)))
                .max_w_full()
                .max_h(px(PREVIEW_MAX_HEIGHT))
                .object_fit(ObjectFit::Contain)
                .rounded(px(radius::CHIP));
            let main = hrow(0.0)
                .w_full()
                .p(px(10.0))
                .justify_center()
                .child(picture);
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
                .child(meta(footer, bump));
            vbox().child(main).child(foot).into_any_element()
        }
    }
}
