//! Editable per-window, per-agent multi-line composer for inline and detached agent chat surfaces.

use std::collections::HashMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use gpui::{
    AnyElement, App, ClickEvent, ClipboardEntry, Context, Entity, EntityId, ExternalPaths,
    FontWeight, Global, InteractiveElement, IntoElement, KeyDownEvent, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Window, WindowId, div, px,
};

use crate::components;
use crate::layout::LayoutRects;
use crate::session::{
    AgentPresentation, AgentTarget, DesktopSession, HandoffContextMode, HandoffTiming,
    StagedHandoff, resolve_agent_route_view,
};
use crate::text_input::{self, TextInput, TextInputConfig, TextInputEvent};
use crate::theme;
use crate::views::shortcuts::{self, is_primary_mod};

use super::decode::{
    self, DecodeError, MAX_IMAGE_BYTES, SupportedImageFormat, max_bytes_for_format,
};
use super::{StopButtonSpec, stop_spec_for_session};

pub const MAX_STAGED_ATTACHMENTS: usize = 8;

static NEXT_STAGED_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct StagedComposerAttachment {
    pub id: String,
    pub name: String,
    pub format: SupportedImageFormat,
    pub width: u32,
    pub height: u32,
    pub byte_size: usize,
}

#[derive(Default)]
pub struct ComposerAttachmentsState {
    by_thread: HashMap<String, Vec<StagedComposerAttachment>>,
}

impl Global for ComposerAttachmentsState {}

fn next_staged_id() -> String {
    format!(
        "staged-att-{}",
        NEXT_STAGED_ID.fetch_add(1, Ordering::SeqCst)
    )
}

fn push_staged_attachment(
    thread_id: &str,
    validated: decode::ValidatedImage,
    fallback_name: String,
    cx: &mut App,
) -> Result<StagedComposerAttachment, DecodeError> {
    let state = cx.default_global::<ComposerAttachmentsState>();
    let entries = state.by_thread.entry(thread_id.to_owned()).or_default();
    if entries.len() >= MAX_STAGED_ATTACHMENTS {
        return Err(DecodeError::DecodeFailed(format!(
            "attachment limit of {MAX_STAGED_ATTACHMENTS} reached"
        )));
    }
    let id = next_staged_id();
    let attachment = StagedComposerAttachment {
        id,
        name: fallback_name,
        format: validated.format,
        width: validated.width,
        height: validated.height,
        byte_size: validated.byte_size,
    };
    entries.push(attachment.clone());
    Ok(attachment)
}

fn gpui_format_to_supported(format: gpui::ImageFormat) -> Option<SupportedImageFormat> {
    match format {
        gpui::ImageFormat::Png => Some(SupportedImageFormat::Png),
        gpui::ImageFormat::Jpeg => Some(SupportedImageFormat::Jpeg),
        gpui::ImageFormat::Webp => Some(SupportedImageFormat::Webp),
        gpui::ImageFormat::Svg => Some(SupportedImageFormat::Svg),
        _ => None,
    }
}

pub fn stage_pasted_image(
    thread_id: &str,
    image: &gpui::Image,
    cx: &mut App,
) -> Result<StagedComposerAttachment, DecodeError> {
    let format = gpui_format_to_supported(image.format).ok_or_else(|| {
        DecodeError::UnsupportedFormat(format!("{:?}", image.format).to_ascii_lowercase())
    })?;
    let validated = decode::validate_image_bytes(format, &image.bytes)?;
    let name = format!("pasted-image.{}", format.to_gpui_format().extension());
    push_staged_attachment(thread_id, validated, name, cx)
}

fn read_bounded_file(path: &Path) -> Result<Vec<u8>, DecodeError> {
    let file = std::fs::File::open(path)
        .map_err(|err| DecodeError::DecodeFailed(format!("{}: {err}", path.display())))?;
    let mut buf = Vec::new();
    file.take((MAX_IMAGE_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|err| DecodeError::DecodeFailed(format!("{}: {err}", path.display())))?;
    if buf.len() > MAX_IMAGE_BYTES {
        return Err(DecodeError::ByteCapExceeded {
            actual: buf.len(),
            max: MAX_IMAGE_BYTES,
        });
    }
    Ok(buf)
}

pub fn stage_dropped_paths(
    thread_id: &str,
    paths: &[PathBuf],
    cx: &mut App,
) -> Result<usize, DecodeError> {
    let mut staged = 0usize;
    for path in paths {
        if path.is_dir() {
            continue;
        }
        let extension_format = path
            .extension()
            .and_then(|ext| ext.to_str())
            .and_then(SupportedImageFormat::from_extension);
        let bytes = match read_bounded_file(path) {
            Ok(bytes) => bytes,
            Err(error) => {
                if extension_format.is_none() {
                    continue;
                }
                return Err(error);
            }
        };
        let format = extension_format
            .or_else(|| SupportedImageFormat::sniff_magic(&bytes))
            .ok_or_else(|| {
                DecodeError::UnsupportedFormat(path.file_name().map_or_else(
                    || path.display().to_string(),
                    |n| n.to_string_lossy().to_string(),
                ))
            })?;
        let cap = max_bytes_for_format(format);
        if bytes.len() > cap {
            return Err(DecodeError::ByteCapExceeded {
                actual: bytes.len(),
                max: cap,
            });
        }
        let validated = decode::validate_image_bytes(format, &bytes)?;
        let name = path.file_name().map_or_else(
            || format!("image.{}", format.to_gpui_format().extension()),
            |n| n.to_string_lossy().to_string(),
        );
        push_staged_attachment(thread_id, validated, name, cx)?;
        staged += 1;
    }
    Ok(staged)
}

pub fn stage_clipboard_item(
    thread_id: &str,
    item: &gpui::ClipboardItem,
    cx: &mut App,
) -> Result<usize, DecodeError> {
    let mut staged = 0usize;
    for entry in item.entries() {
        match entry {
            ClipboardEntry::Image(image) => {
                stage_pasted_image(thread_id, image, cx)?;
                staged += 1;
            }
            ClipboardEntry::ExternalPaths(paths) => {
                let image_paths: Vec<PathBuf> = paths
                    .paths()
                    .iter()
                    .filter(|path| {
                        path.extension()
                            .and_then(|ext| ext.to_str())
                            .and_then(SupportedImageFormat::from_extension)
                            .is_some()
                            && !path.is_dir()
                    })
                    .cloned()
                    .collect();
                if !image_paths.is_empty() {
                    staged += stage_dropped_paths(thread_id, &image_paths, cx)?;
                }
            }
            ClipboardEntry::String(_) => {}
        }
    }
    Ok(staged)
}

pub fn staged_attachments(thread_id: &str, cx: &App) -> Vec<StagedComposerAttachment> {
    cx.try_global::<ComposerAttachmentsState>()
        .and_then(|state| state.by_thread.get(thread_id).cloned())
        .unwrap_or_default()
}

pub fn remove_staged_attachment(thread_id: &str, attachment_id: &str, cx: &mut App) {
    let state = cx.default_global::<ComposerAttachmentsState>();
    if let Some(entries) = state.by_thread.get_mut(thread_id) {
        entries.retain(|entry| entry.id != attachment_id);
        if entries.is_empty() {
            state.by_thread.remove(thread_id);
        }
    }
}

pub fn clear_staged_attachments(thread_id: &str, cx: &mut App) {
    cx.default_global::<ComposerAttachmentsState>()
        .by_thread
        .remove(thread_id);
}

fn format_staged_byte_size(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

const LOCAL_ONLY_TOOLTIP: &str =
    "Local preview only — attachment upload is not yet supported in v1 protocol; not sent to agent";

fn compose_submission(thread_id: &str, text: &str, cx: &mut App) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        if !staged_attachments(thread_id, cx).is_empty() {
            clear_staged_attachments(thread_id, cx);
        }
        return None;
    }
    clear_staged_attachments(thread_id, cx);
    Some(trimmed.to_owned())
}

fn render_staged_chip(
    thread_id: &str,
    attachment: &StagedComposerAttachment,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let thread_for_remove = thread_id.to_owned();
    let id_for_remove = attachment.id.clone();
    div()
        .id(SharedString::from(format!(
            "staged-attachment-{}",
            attachment.id
        )))
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .max_w(px(260.0))
        .min_w_0()
        .h(px(26.0))
        .pl(px(7.0))
        .pr(px(4.0))
        .rounded(px(6.0))
        .bg(theme::RAISED)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .tooltip(components::text_tooltip(LOCAL_ONLY_TOOLTIP))
        .child(components::icon("paperclip", 12.0, theme::ACCENT))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(
                    components::text(
                        theme::size::TRAY_LABEL + bump,
                        theme::INK,
                        attachment.name.clone(),
                    )
                    .min_w_0()
                    .truncate(),
                )
                .child(
                    components::mono(
                        theme::size::MONO_COUNTER + bump - 1.0,
                        theme::MUTED,
                        format!(
                            "{} · {}×{} · {}",
                            attachment.format.label(),
                            attachment.width,
                            attachment.height,
                            format_staged_byte_size(attachment.byte_size)
                        ),
                    )
                    .min_w_0()
                    .truncate(),
                ),
        )
        .child(
            div()
                .flex_none()
                .h(px(16.0))
                .px(px(5.0))
                .flex()
                .items_center()
                .rounded(px(4.0))
                .bg(theme::STATUS_WARN)
                .child(components::text(
                    theme::size::TRAY_LABEL + bump - 1.0,
                    theme::BRAND,
                    "Local only",
                )),
        )
        .child(
            div()
                .id(SharedString::from(format!(
                    "staged-attachment-remove-{}",
                    attachment.id
                )))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .size(px(18.0))
                .rounded(px(4.0))
                .hover(|s| s.bg(theme::PANEL))
                .cursor_pointer()
                .child(components::icon("x", 11.0, theme::MUTED))
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    remove_staged_attachment(&thread_for_remove, &id_for_remove, cx);
                    cx.notify();
                })),
        )
        .into_any_element()
}

fn render_staged_strip(
    thread_id: &str,
    entries: &[StagedComposerAttachment],
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let mut row = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(6.0))
        .w_full()
        .min_w_0();
    for entry in entries {
        row = row.child(render_staged_chip(thread_id, entry, bump, cx));
    }
    row.into_any_element()
}

pub(crate) fn composer_stop_spec(session: &DesktopSession, agent_id: &str) -> StopButtonSpec {
    stop_spec_for_session(session, agent_id)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ComposerKey {
    presentation: AgentPresentation,
    draft_key: String,
    thread_id: String,
}

#[derive(Default)]
struct AgentChatInputState {
    inputs: HashMap<ComposerKey, Entity<TextInput>>,
    subscriptions: HashMap<String, (EntityId, Subscription)>,
    last_synced_drafts: HashMap<String, String>,
}

impl Global for AgentChatInputState {}

pub(crate) fn composer_draft_key(
    presentation: AgentPresentation,
    window_id: Option<WindowId>,
    agent_id: &str,
) -> String {
    let pres_tag = match presentation {
        AgentPresentation::Inline => "inline",
        AgentPresentation::Detached => "detached",
    };
    match window_id {
        Some(id) => format!("agent-composer:{pres_tag}:{id:?}:{agent_id}"),
        None => format!("agent-composer:{pres_tag}:main:{agent_id}"),
    }
}

pub fn is_any_composer_focused(window: &Window, cx: &App) -> bool {
    cx.try_global::<AgentChatInputState>().is_some_and(|state| {
        state
            .inputs
            .values()
            .any(|entity| entity.read(cx).is_focused(window))
    })
}

pub fn prune_unmounted_composers(
    presentation: AgentPresentation,
    active_thread_id: Option<&str>,
    cx: &mut App,
) {
    let stale_keys: Vec<ComposerKey> = cx
        .try_global::<AgentChatInputState>()
        .map(|state| {
            state
                .inputs
                .keys()
                .filter(|key| {
                    key.presentation == presentation
                        && active_thread_id != Some(key.thread_id.as_str())
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    if stale_keys.is_empty() {
        return;
    }
    let state = cx.global_mut::<AgentChatInputState>();
    for key in &stale_keys {
        state.inputs.remove(key);
        state.subscriptions.remove(&key.draft_key);
        state.last_synced_drafts.remove(&key.draft_key);
    }
    if presentation == AgentPresentation::Inline && active_thread_id.is_none() {
        text_input::prune_text_inputs("agent-composer:inline:", None, cx);
    }
}

pub(crate) fn handoff_context_mode_label(mode: HandoffContextMode) -> &'static str {
    match mode {
        HandoffContextMode::SmartSummary => "Smart summary",
        HandoffContextMode::FullContext => "Full context",
        HandoffContextMode::FreshStart => "Fresh start",
    }
}

pub(crate) fn format_staged_handoff_pill_summary(
    staged: &StagedHandoff,
    backend_queued: bool,
) -> String {
    let mode_label = handoff_context_mode_label(staged.context_mode);
    if backend_queued {
        format!(
            "Queued for next turn → {} · {mode_label}",
            staged.display_label
        )
    } else {
        format!("Next message → {} · {mode_label}", staged.display_label)
    }
}

pub(crate) fn render_staged_handoff_pill(
    agent_id: &str,
    staged: &StagedHandoff,
    backend_queued: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let summary = format_staged_handoff_pill_summary(staged, backend_queued);
    let mut pill = div()
        .id(SharedString::from(format!("staged-handoff-{agent_id}")))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .w_full()
        .min_w_0()
        .gap(px(8.0))
        .px(px(10.0))
        .py(px(5.0))
        .rounded(px(7.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::ACCENT.alpha(0.45))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .overflow_hidden()
                .child(components::icon("arrow-left-right", 12.0, theme::ACCENT))
                .child(
                    components::text(theme::size::CHROME_SMALL + bump, theme::INK, summary)
                        .min_w_0()
                        .truncate(),
                ),
        );

    if !backend_queued {
        let now_agent = agent_id.to_owned();
        let now_handoff = StagedHandoff {
            timing: HandoffTiming::Immediate,
            ..staged.clone()
        };
        let undo_agent = agent_id.to_owned();
        pill = pill.child(
            div()
                .flex_none()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(
                    components::secondary_button(
                        SharedString::from(format!("staged-handoff-now-{agent_id}")),
                        "Hand off now",
                    )
                    .h(px(22.0))
                    .px(px(8.0))
                    .text_size(theme::type_px(theme::size::TRAY_LABEL, bump))
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        s.handoff_agent_route(&now_agent, now_handoff.clone(), cx);
                    })),
                )
                .child(
                    components::secondary_button(
                        SharedString::from(format!("staged-handoff-undo-{agent_id}")),
                        "Undo",
                    )
                    .h(px(22.0))
                    .px(px(8.0))
                    .text_size(theme::type_px(theme::size::TRAY_LABEL, bump))
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        s.cancel_staged_handoff(&undo_agent, cx);
                    })),
                ),
        );
    }

    pill.into_any_element()
}

fn ensure_agent_composer_input(
    session: &DesktopSession,
    target: &AgentTarget,
    presentation: AgentPresentation,
    window_id: Option<WindowId>,
    placeholder: String,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> (String, Entity<TextInput>) {
    let draft_key = composer_draft_key(presentation, window_id, &target.agent_id);
    let mut config = TextInputConfig::composer(placeholder);
    config.font_size = theme::size::CONVERSATION + bump;
    config.line_height = 20.0 + bump;
    let input = text_input::input_for(&draft_key, config, cx);

    let composer_key = ComposerKey {
        presentation,
        draft_key: draft_key.clone(),
        thread_id: target.thread_id.clone(),
    };

    if presentation == AgentPresentation::Inline {
        let stale: Vec<ComposerKey> = cx
            .try_global::<AgentChatInputState>()
            .map(|state| {
                state
                    .inputs
                    .keys()
                    .filter(|k| k.presentation == AgentPresentation::Inline && *k != &composer_key)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        if !stale.is_empty() {
            let state = cx.global_mut::<AgentChatInputState>();
            for k in stale {
                state.inputs.remove(&k);
                state.subscriptions.remove(&k.draft_key);
                state.last_synced_drafts.remove(&k.draft_key);
            }
        }
    }

    let ext_draft = session.thread_draft(&target.thread_id);
    let needs_sync = cx
        .try_global::<AgentChatInputState>()
        .and_then(|s| s.last_synced_drafts.get(&draft_key))
        .is_none_or(|prev| prev != &ext_draft);
    if needs_sync {
        input.update(cx, |ti, cx| ti.sync_external(&ext_draft, cx));
        cx.default_global::<AgentChatInputState>()
            .last_synced_drafts
            .insert(draft_key.clone(), ext_draft);
    }

    let entity_id = input.entity_id();
    let needs_sub = cx
        .try_global::<AgentChatInputState>()
        .and_then(|s| s.subscriptions.get(&draft_key))
        .is_none_or(|(id, _)| *id != entity_id);

    if needs_sub {
        let sub_target = target.clone();
        let sub_key = draft_key.clone();
        let sub = cx.subscribe(
            &input,
            move |session, entity, event: &TextInputEvent, cx| match event {
                TextInputEvent::Change(text) => {
                    cx.default_global::<AgentChatInputState>()
                        .last_synced_drafts
                        .insert(sub_key.clone(), text.clone());
                    session.set_thread_draft(&sub_target.thread_id, text.clone(), cx);
                }
                TextInputEvent::Submit => {
                    let current = entity.read(cx).text().to_owned();
                    let thread_id = sub_target.thread_id.clone();
                    if let Some(payload) = compose_submission(&thread_id, &current, cx) {
                        if presentation == AgentPresentation::Inline && session.inline_steer_armed {
                            session.inline_steer_armed = false;
                        }
                        session.send_or_queue_for_target(&sub_target, payload, cx);
                    } else if !staged_attachments(&thread_id, cx).is_empty() {
                        session.push_info_toast(
                            "Attachment upload isn't supported yet — enter a message to send",
                            None,
                            cx,
                        );
                    }
                }
                TextInputEvent::SecondarySubmit => {
                    let current = entity.read(cx).text().to_owned();
                    let thread_id = sub_target.thread_id.clone();
                    if let Some(payload) = compose_submission(&thread_id, &current, cx) {
                        session.steer_thread(&sub_target, payload, cx);
                    } else if !staged_attachments(&thread_id, cx).is_empty() {
                        session.push_info_toast(
                            "Attachment upload isn't supported yet — enter a message to send",
                            None,
                            cx,
                        );
                    }
                }
                TextInputEvent::TertiarySubmit
                | TextInputEvent::Up
                | TextInputEvent::Down
                | TextInputEvent::Tab(_) => {}
            },
        );
        let state = cx.default_global::<AgentChatInputState>();
        state
            .subscriptions
            .insert(draft_key.clone(), (entity_id, sub));
    }

    cx.default_global::<AgentChatInputState>()
        .inputs
        .insert(composer_key, input.clone());

    (draft_key, input)
}

#[cfg(test)]
pub(crate) fn focus_handle_for_test(
    presentation: AgentPresentation,
    thread_id: &str,
    cx: &mut App,
) -> gpui::FocusHandle {
    use gpui::Focusable as _;
    if let Some(existing) = cx.try_global::<AgentChatInputState>().and_then(|state| {
        state
            .inputs
            .iter()
            .find(|(k, _)| k.presentation == presentation && k.thread_id == thread_id)
            .map(|(_, entity)| entity.focus_handle(cx))
    }) {
        return existing;
    }
    let draft_key = composer_draft_key(presentation, None, thread_id);
    let entity = text_input::input_for(&draft_key, TextInputConfig::composer("Message…"), cx);
    let handle = entity.focus_handle(cx);
    cx.default_global::<AgentChatInputState>().inputs.insert(
        ComposerKey {
            presentation,
            draft_key,
            thread_id: thread_id.to_owned(),
        },
        entity,
    );
    handle
}

#[cfg(test)]
pub(crate) fn tracked_composer_count_for_test(presentation: AgentPresentation, cx: &App) -> usize {
    cx.try_global::<AgentChatInputState>().map_or(0, |state| {
        state
            .inputs
            .keys()
            .filter(|k| k.presentation == presentation)
            .count()
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_composer(
    session: &DesktopSession,
    target: &AgentTarget,
    presentation: AgentPresentation,
    window_id: Option<WindowId>,
    agent_title: &str,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let stop_spec = composer_stop_spec(session, &target.agent_id);
    let bump = layout.type_bump;
    let compact = layout.panel.h < 500.0;
    let steer_armed = presentation == AgentPresentation::Inline && session.inline_steer_armed;
    let overlay_owns_focus =
        presentation == AgentPresentation::Inline && session.main_window_overlay_open();

    let placeholder = if steer_armed {
        format!("Steer {agent_title} on the current turn…")
    } else {
        format!("Message {agent_title}…")
    };

    let (draft_key, input_entity) = ensure_agent_composer_input(
        session,
        target,
        presentation,
        window_id,
        placeholder,
        bump,
        cx,
    );
    let draft_text = input_entity.read(cx).text().to_owned();
    let staged = staged_attachments(&target.thread_id, cx);
    let draft_is_blank = draft_text.trim().is_empty();
    let has_staged = !staged.is_empty();
    let thread_id = target.thread_id.clone();

    // Paste capture for media/attachment clipboard entries; plain text falls through to TextInput.
    let paste_thread_id = thread_id.clone();

    let route_view = resolve_agent_route_view(&session.snapshot, &target.agent_id);
    let route_agent_id = target.agent_id.clone();
    let route_picker_active = session.route_picker_open
        && session.route_picker_target_agent.as_deref() == Some(target.agent_id.as_str());

    let queue_target = target.clone();
    let queue_input = input_entity.clone();
    let queue_thread_id = thread_id.clone();
    let steer_target = target.clone();
    let steer_input = input_entity.clone();
    let steer_thread_id = thread_id.clone();
    let stop_target = target.clone();

    let btn_h = if compact { 26.0 } else { 28.0 };
    let queue_primary = !steer_armed && !overlay_owns_focus && !draft_is_blank;
    let steer_primary = steer_armed && !overlay_owns_focus && !draft_is_blank;

    let queue_icon_color = if draft_is_blank {
        theme::DISABLED
    } else if queue_primary {
        theme::ON_PRIMARY
    } else {
        theme::BODY
    };
    let steer_icon_color = if draft_is_blank {
        theme::DISABLED
    } else if steer_primary {
        theme::ON_PRIMARY
    } else if steer_armed {
        theme::ACCENT
    } else {
        theme::BODY
    };

    let queue_btn = {
        let base = div()
            .id("agent-chat-queue")
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .whitespace_nowrap()
            .gap(px(5.0))
            .h(px(btn_h))
            .px(px(10.0))
            .rounded(px(7.0))
            .font_family(theme::FONT_SANS)
            .text_size(theme::type_px(theme::size::CHROME, bump))
            .font_weight(FontWeight::MEDIUM)
            .child(components::icon("list-plus", 13.0, queue_icon_color))
            .child("Send")
            .tooltip(components::text_tooltip(if draft_is_blank {
                "Type a message to send or queue"
            } else {
                "Send or queue message (Enter)"
            }))
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                let text = queue_input.read(cx).text().to_owned();
                let Some(payload) = compose_submission(&queue_thread_id, &text, cx) else {
                    return;
                };
                if presentation == AgentPresentation::Inline && s.inline_steer_armed {
                    s.inline_steer_armed = false;
                }
                s.send_or_queue_for_target(&queue_target, payload, cx);
            }));
        if draft_is_blank {
            base.bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .text_color(theme::DISABLED)
                .cursor_not_allowed()
        } else if queue_primary {
            base.bg(theme::PRIMARY)
                .text_color(theme::ON_PRIMARY)
                .cursor_pointer()
        } else {
            base.bg(theme::RAISED)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .text_color(theme::BODY)
                .cursor_pointer()
                .hover(|s| s.border_color(theme::HOVER_EDGE).text_color(theme::INK))
        }
    };

    let steer_shortcut = shortcuts::chord("↵");
    let steer_btn = {
        let mut base = div()
            .id("agent-chat-steer")
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .whitespace_nowrap()
            .gap(px(5.0))
            .h(px(btn_h))
            .px(px(10.0))
            .rounded(px(7.0))
            .font_family(theme::FONT_SANS)
            .text_size(theme::type_px(theme::size::CHROME, bump))
            .font_weight(FontWeight::MEDIUM)
            .child(components::icon("zap", 13.0, steer_icon_color))
            .child("Steer")
            .tooltip(components::tooltip_with_shortcut(
                "Steer current turn now",
                steer_shortcut.clone(),
            ))
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                let text = steer_input.read(cx).text().to_owned();
                let Some(payload) = compose_submission(&steer_thread_id, &text, cx) else {
                    return;
                };
                s.steer_thread(&steer_target, payload, cx);
            }));
        if !compact {
            base = base.child(components::keycap(steer_shortcut));
        }
        if draft_is_blank {
            base.bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .text_color(theme::DISABLED)
                .cursor_not_allowed()
        } else if steer_primary {
            base.bg(theme::PRIMARY)
                .text_color(theme::ON_PRIMARY)
                .cursor_pointer()
        } else if steer_armed {
            base.bg(theme::STATUS_PURPLE)
                .border_1()
                .border_color(theme::ACCENT)
                .text_color(theme::INK)
                .cursor_pointer()
        } else {
            base.bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .text_color(theme::BODY)
                .cursor_pointer()
                .hover(|s| s.border_color(theme::HOVER_EDGE).text_color(theme::INK))
        }
    };

    let stop_btn = {
        let base = div()
            .id("agent-chat-stop")
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .whitespace_nowrap()
            .gap(px(5.0))
            .h(px(btn_h))
            .px(px(10.0))
            .rounded(px(7.0))
            .bg(theme::PANEL)
            .border_1()
            .border_color(theme::CARD_EDGE)
            .font_family(theme::FONT_SANS)
            .text_size(theme::type_px(theme::size::CHROME, bump))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme::BODY)
            .cursor_pointer()
            .child(components::icon(stop_spec.icon, 12.0, theme::BODY))
            .child(stop_spec.label)
            .on_click(cx.listener(move |s, _: &ClickEvent, window, cx| {
                s.dispatch_agent_action(stop_target.clone(), stop_spec.action, window, cx);
            }));
        if stop_spec.is_resume() {
            base.hover(|s| {
                s.bg(theme::RAISED)
                    .border_color(theme::HOVER_EDGE)
                    .text_color(theme::INK)
            })
        } else {
            base.hover(|s| s.text_color(theme::DANGER).border_color(theme::DANGER))
        }
    };

    let route_pill = div()
        .id("agent-chat-route-pill")
        .min_w_0()
        .flex_shrink(1.0)
        .overflow_hidden()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .h(px(btn_h))
        .px(px(8.0))
        .rounded(px(6.0))
        .bg(theme::RAISED)
        .border_1()
        .border_color(if route_picker_active {
            theme::ACCENT
        } else {
            theme::LINE
        })
        .hover(|s| s.border_color(theme::HOVER_EDGE).text_color(theme::INK))
        .font_family(theme::FONT_SANS)
        .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
        .text_color(theme::BODY)
        .cursor_pointer()
        .tooltip(components::tooltip_with_shortcut(
            "Switch model / Context handoff",
            shortcuts::chord("M"),
        ))
        .child(div().min_w_0().truncate().child(route_view.display_pill))
        .child(components::icon("chevron-down", 12.0, theme::TERTIARY))
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            s.open_route_picker_for(Some(route_agent_id.clone()), cx);
        }));

    let mut controls_left = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_row()
        .items_center()
        .overflow_hidden()
        .gap(px(6.0))
        .child(route_pill)
        .child(
            div()
                .id("agent-chat-steer-method")
                .flex_none()
                .flex()
                .items_center()
                .h(px(btn_h))
                .px(px(8.0))
                .rounded(px(6.0))
                .bg(theme::RAISED)
                .border_1()
                .border_color(theme::hairline_rgba())
                .hover(|s| s.border_color(theme::HOVER_EDGE).text_color(theme::INK))
                .font_family(theme::FONT_SANS)
                .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
                .text_color(theme::MUTED)
                .cursor_pointer()
                .child(if session.composer_steer_native {
                    "Live steer"
                } else {
                    "Restart & steer"
                })
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    s.composer_steer_native = !s.composer_steer_native;
                    cx.notify();
                })),
        );

    if steer_armed {
        controls_left = controls_left.child(
            div()
                .id("agent-chat-steer-armed-chip")
                .min_w_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .h(px(btn_h))
                .px(px(8.0))
                .rounded(px(6.0))
                .bg(theme::STATUS_PURPLE)
                .border_1()
                .border_color(theme::ACCENT.alpha(0.6))
                .cursor_pointer()
                .child(components::icon("zap", 11.0, theme::ACCENT))
                .child(
                    components::text(theme::size::CHROME_SMALL + bump, theme::INK, "Steer armed")
                        .truncate(),
                )
                .child(components::icon("x", 11.0, theme::MUTED))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    s.inline_steer_armed = false;
                    cx.notify();
                })),
        );
    }

    let controls_right = div()
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .child(stop_btn)
        .child(steer_btn)
        .child(queue_btn);

    let box_el = div()
        .id(SharedString::from(format!(
            "agent-chat-composer-{draft_key}"
        )))
        .flex()
        .flex_col()
        .w_full()
        .min_w_0()
        .gap(px(if compact { 6.0 } else { 8.0 }))
        .px(px(if compact { 10.0 } else { 12.0 }))
        .py(px(if compact { 7.0 } else { 10.0 }))
        .rounded(px(if compact { 8.0 } else { 10.0 }))
        .bg(theme::COMPOSER)
        .border_1()
        .border_color(if steer_armed {
            theme::ACCENT
        } else {
            theme::CARD_EDGE
        })
        .capture_key_down(cx.listener(move |s, event: &KeyDownEvent, _window, cx| {
            let ks = &event.keystroke;
            if ks.key != "v" || !is_primary_mod(&ks.modifiers) || ks.modifiers.alt {
                return;
            }
            let Some(item) = cx.read_from_clipboard() else {
                return;
            };
            let has_image_entry = item.entries().iter().any(|entry| match entry {
                ClipboardEntry::Image(_) => true,
                ClipboardEntry::ExternalPaths(paths) => paths.paths().iter().any(|path| {
                    path.extension()
                        .and_then(|ext| ext.to_str())
                        .and_then(SupportedImageFormat::from_extension)
                        .is_some()
                        && !path.is_dir()
                }),
                ClipboardEntry::String(_) => false,
            });
            if !has_image_entry {
                return;
            }
            match stage_clipboard_item(&paste_thread_id, &item, cx) {
                Ok(0) => {}
                Ok(_) => {
                    s.push_info_toast("Attachment staged · local only", None, cx);
                    cx.stop_propagation();
                }
                Err(error) => {
                    s.push_error_toast("Attachment rejected", Some(error.to_string().into()), cx);
                    cx.stop_propagation();
                }
            }
        }))
        .drag_over::<ExternalPaths>(|style, _, _, _| {
            style
                .bg(theme::RAISED)
                .border_color(theme::ACCENT)
                .border_2()
        })
        .on_drop::<ExternalPaths>({
            let drop_thread_id = thread_id.clone();
            let drop_session = cx.entity();
            move |paths: &ExternalPaths, _window, cx: &mut App| match stage_dropped_paths(
                &drop_thread_id,
                paths.paths(),
                cx,
            ) {
                Ok(0) => {}
                Ok(_) => {
                    drop_session.update(cx, |_, cx| cx.notify());
                }
                Err(error) => {
                    drop_session.update(cx, |s, cx| {
                        s.push_error_toast(
                            "Dropped attachment rejected",
                            Some(error.to_string().into()),
                            cx,
                        );
                    });
                }
            }
        })
        .children(has_staged.then(|| render_staged_strip(&thread_id, &staged, bump, cx)))
        .child(
            div()
                .id("agent-chat-input")
                .w_full()
                .min_w_0()
                .min_h(px(if compact { 22.0 } else { 26.0 }))
                .child(input_entity),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .w_full()
                .min_w_0()
                .gap(px(6.0))
                .child(controls_left)
                .child(controls_right),
        );

    if let Some(staged) = session.staged_handoffs.get(&target.agent_id) {
        return div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .gap(px(6.0))
            .child(render_staged_handoff_pill(
                &target.agent_id,
                staged,
                session.is_handoff_backend_queued(&target.agent_id),
                bump,
                cx,
            ))
            .child(box_el)
            .into_any_element();
    }

    box_el.into_any_element()
}
