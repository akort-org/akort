//! Authorized, bounded artifact media loading, caching, and inline transcript attachment rendering.

use std::collections::{HashMap, HashSet};

use gpui::{
    AnyElement, ClickEvent, Context, FontWeight, Global, ImageSource, InteractiveElement,
    IntoElement, ObjectFit, ParentElement, SharedString, StatefulInteractiveElement, Styled,
    StyledImage as _, WindowId, div, img, px,
};
use tokio_stream::StreamExt as _;

use crate::chat_view::late;
use crate::v1;
use akort_ui_kit::components;
use akort_ui_kit::theme;
use akort_ui_session::session::{AgentTarget, DesktopSession};

use super::decode::{
    self, DecodeError, MAX_IMAGE_BYTES, MAX_IMAGE_DIMENSION, MAX_IMAGE_PIXELS,
    SupportedImageFormat, max_bytes_for_format,
};
use super::overlays::{self, MediaPreviewItem};
use super::row_height::RowRef;
use super::sanitize::{self, InertHtmlResult, MAX_HTML_BYTES};

pub const MAX_CACHED_MEDIA_ENTRIES: usize = 64;
pub const MAX_CONCURRENT_MEDIA_LOADS: usize = 8;
pub const MAX_CACHED_DECODED_BYTES: usize = 128 * 1024 * 1024;

const PREVIEW_MAX_W: f32 = 420.0;
const PREVIEW_MAX_H: f32 = 260.0;

pub fn build_transcript_attachment_target(
    session: &DesktopSession,
    target: &AgentTarget,
    item: &v1::TranscriptItem,
    _attachment: &v1::Attachment,
) -> v1::Target {
    let mission_id = if !target.mission_id.is_empty() {
        target.mission_id.clone()
    } else {
        session.mission_id_for_agent(&target.agent_id)
    };
    let thread_id = if !item.thread_id.is_empty() {
        item.thread_id.clone()
    } else {
        target.thread_id.clone()
    };
    v1::Target {
        environment_id: session.store.scope().environment_id.clone(),
        mission_id: (!mission_id.is_empty()).then_some(mission_id),
        thread_id: (!thread_id.is_empty()).then_some(thread_id),
        entity_id: (!target.agent_id.is_empty()).then(|| target.agent_id.clone()),
        turn_id: (!item.turn_id.is_empty()).then(|| item.turn_id.clone()),
        ..Default::default()
    }
}

fn byte_cap_error(actual: usize, max: usize) -> DecodeError {
    DecodeError::ByteCapExceeded { actual, max }
}

pub async fn collect_bounded_artifact_stream(
    mut stream: akort_client::ArtifactStream,
    max_bytes: usize,
) -> Result<Vec<u8>, DecodeError> {
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|err| DecodeError::DecodeFailed(err.to_string()))?;
        let total = usize::try_from(chunk.total_bytes).unwrap_or(usize::MAX);
        if total > max_bytes {
            return Err(byte_cap_error(total, max_bytes));
        }
        let next_len = buf.len().saturating_add(chunk.data.len());
        if next_len > max_bytes {
            return Err(byte_cap_error(next_len, max_bytes));
        }
        buf.extend_from_slice(&chunk.data);
        if chunk.final_chunk {
            break;
        }
    }
    Ok(buf)
}

#[derive(Clone)]
pub enum MediaLoadState {
    Loading,
    Ready(MediaPreviewItem),
    InertHtml {
        name: String,
        preview: InertHtmlResult,
    },
    Blocked {
        name: String,
        reason: String,
    },
    Failed {
        name: String,
        reason: String,
    },
}

impl MediaLoadState {
    fn from_decode_error(name: &str, error: DecodeError) -> Self {
        let reason = error.to_string();
        match error {
            DecodeError::ByteCapExceeded { .. }
            | DecodeError::SanitizeDenied(_)
            | DecodeError::DimensionCapExceeded { .. }
            | DecodeError::PixelCapExceeded { .. }
            | DecodeError::AnimatedMediaDisallowed(_)
            | DecodeError::UnsupportedFormat(_) => Self::Blocked {
                name: name.to_owned(),
                reason,
            },
            DecodeError::InvalidHeader(_)
            | DecodeError::ZeroDimensions
            | DecodeError::DecodeFailed(_) => Self::Failed {
                name: name.to_owned(),
                reason,
            },
        }
    }
}

struct CacheEntry {
    state: MediaLoadState,
    decoded_bytes: usize,
    last_used_gen: u64,
}

impl CacheEntry {
    fn new(state: MediaLoadState) -> Self {
        let decoded_bytes = match &state {
            MediaLoadState::Ready(item) => (item.width as usize)
                .saturating_mul(item.height as usize)
                .saturating_mul(4),
            _ => 0,
        };
        Self {
            state,
            decoded_bytes,
            last_used_gen: 0,
        }
    }
}

#[derive(Default)]
pub struct MediaArtifactCache {
    entries: HashMap<String, CacheEntry>,
    lru: Vec<String>,
    in_flight: HashSet<String>,
    frame_gen: u64,
    advance_pending: bool,
    total_decoded_bytes: usize,
}

impl Global for MediaArtifactCache {}

pub fn begin_media_frame(cx: &mut gpui::App) {
    cx.default_global::<MediaArtifactCache>().begin_frame();
}

impl MediaArtifactCache {
    pub const MAX_ENTRIES: usize = MAX_CACHED_MEDIA_ENTRIES;

    pub fn begin_frame(&mut self) {
        self.frame_gen = self.frame_gen.wrapping_add(1);
        self.advance_pending = false;
    }

    fn touch(&mut self, key: &str) {
        if let Some(pos) = self.lru.iter().position(|k| k == key) {
            self.lru.remove(pos);
        }
        self.lru.insert(0, key.to_owned());
    }

    fn get(&mut self, key: &str) -> Option<MediaLoadState> {
        let state = self.entries.get(key)?.state.clone();
        if self.advance_pending {
            self.frame_gen = self.frame_gen.wrapping_add(1);
            self.advance_pending = false;
        }
        let frame_gen = self.frame_gen;
        if let Some(entry) = self.entries.get_mut(key) {
            entry.last_used_gen = frame_gen;
        }
        self.touch(key);
        self.evict();
        Some(state)
    }

    fn is_in_flight(&self, key: &str) -> bool {
        self.in_flight.contains(key)
    }

    pub fn has_capacity_for_load(&self) -> bool {
        self.in_flight.len() < MAX_CONCURRENT_MEDIA_LOADS
    }

    fn begin(&mut self, key: &str) {
        self.in_flight.insert(key.to_owned());
    }

    fn evict(&mut self) {
        let current_gen = self.frame_gen;
        while self.entries.len() > MAX_CACHED_MEDIA_ENTRIES
            || self.total_decoded_bytes > MAX_CACHED_DECODED_BYTES
        {
            let Some(pos) = self.lru.iter().rposition(|key| {
                self.entries
                    .get(key)
                    .is_some_and(|entry| current_gen.saturating_sub(entry.last_used_gen) > 1)
            }) else {
                break;
            };
            let key = self.lru.remove(pos);
            if let Some(entry) = self.entries.remove(&key) {
                self.total_decoded_bytes =
                    self.total_decoded_bytes.saturating_sub(entry.decoded_bytes);
            }
        }
    }

    fn insert(&mut self, key: String, state: MediaLoadState) {
        self.insert_inner(key, state, true);
    }

    fn insert_rendered(&mut self, key: String, state: MediaLoadState) {
        self.insert_inner(key, state, false);
    }

    fn insert_inner(&mut self, key: String, state: MediaLoadState, mark_pending: bool) {
        self.in_flight.remove(&key);
        let frame_gen = self.frame_gen;
        if let Some(old) = self.entries.remove(&key) {
            self.total_decoded_bytes = self.total_decoded_bytes.saturating_sub(old.decoded_bytes);
        }
        let mut entry = CacheEntry::new(state);
        entry.last_used_gen = frame_gen;
        self.total_decoded_bytes = self.total_decoded_bytes.saturating_add(entry.decoded_bytes);
        self.entries.insert(key.clone(), entry);
        self.touch(&key);
        self.evict();
        if mark_pending {
            self.advance_pending = true;
        }
    }

    pub fn invalidate(&mut self, key: &str) {
        self.in_flight.remove(key);
        if let Some(pos) = self.lru.iter().position(|k| k == key) {
            self.lru.remove(pos);
        }
        if let Some(old) = self.entries.remove(key) {
            self.total_decoded_bytes = self.total_decoded_bytes.saturating_sub(old.decoded_bytes);
        }
    }

    pub fn cached_entry_count(&self) -> usize {
        self.entries.len()
    }

    pub fn cached_decoded_bytes(&self) -> usize {
        self.total_decoded_bytes
    }

    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }
}

fn inline_svg_cache_key_inner(bytes: &[u8]) -> String {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("inline-svg:{hash:016x}:{}", bytes.len())
}

pub fn inline_svg_cache_key(svg_bytes: &[u8]) -> String {
    inline_svg_cache_key_inner(svg_bytes)
}

fn normalize_media_type(media_type: &str) -> String {
    media_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

fn is_html_media_type(media_type: &str) -> bool {
    matches!(
        normalize_media_type(media_type).as_str(),
        "text/html" | "application/xhtml+xml"
    )
}

fn validate_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn attachment_cache_key(session: &DesktopSession, attachment: &v1::Attachment) -> String {
    let env_id = attachment
        .artifact
        .as_ref()
        .map(|r| r.environment_id.as_str())
        .filter(|id| !id.is_empty())
        .unwrap_or(session.store.scope().environment_id.as_str());
    let artifact_id = attachment
        .artifact
        .as_ref()
        .map(|r| r.id.trim())
        .filter(|id| !id.is_empty())
        .unwrap_or(attachment.id.as_str());
    format!(
        "attachment:{env_id}:{}:{artifact_id}:{}:{}",
        attachment.id,
        normalize_media_type(&attachment.media_type),
        attachment.sha256
    )
}

pub fn thread_attachments<'a>(
    session: &'a DesktopSession,
    thread_id: &str,
) -> Vec<(&'a v1::TranscriptItem, &'a v1::Attachment)> {
    session.transcript_attachments_for_thread(thread_id)
}

fn fail_immediately(
    key: String,
    state: MediaLoadState,
    cx: &mut Context<DesktopSession>,
) -> MediaLoadState {
    let returned = state.clone();
    late::ended(&key, cx);
    cx.default_global::<MediaArtifactCache>()
        .insert_rendered(key, state);
    returned
}

/// Schedules off-UI-thread SVG decoding for an inline sanitized SVG block, cached by content hash.
pub fn ensure_inline_svg_decoded(
    cache_key: &str,
    title: &str,
    svg_bytes: Vec<u8>,
    cx: &mut Context<DesktopSession>,
) -> Option<MediaLoadState> {
    let key = cache_key.to_owned();
    let byte_size = svg_bytes.len();
    if byte_size > sanitize::MAX_SVG_BYTES {
        let state = MediaLoadState::Blocked {
            name: title.to_owned(),
            reason: DecodeError::ByteCapExceeded {
                actual: byte_size,
                max: sanitize::MAX_SVG_BYTES,
            }
            .to_string(),
        };
        return Some(fail_immediately(key, state, cx));
    }
    {
        let cache = cx.default_global::<MediaArtifactCache>();
        if let Some(state) = cache.get(&key) {
            return Some(state);
        }
        if cache.is_in_flight(&key) {
            late::waits_for(&key, cx);
            return Some(MediaLoadState::Loading);
        }
        if !cache.has_capacity_for_load() {
            late::waits_for_slot(cx);
            return Some(MediaLoadState::Loading);
        }
        cache.begin(&key);
        late::waits_for(&key, cx);
    }

    let svg_renderer = cx.svg_renderer();
    let executor = cx.background_executor().clone();
    let decode_task = decode::decode_image_off_thread(
        SupportedImageFormat::Svg,
        svg_bytes,
        svg_renderer,
        &executor,
    );
    let title_owned = title.to_owned();
    let cache_key_owned = cache_key.to_owned();
    cx.spawn(async move |this, cx| {
        let result = decode_task.await;
        let state = match result {
            Ok((image, width, height)) => MediaLoadState::Ready(MediaPreviewItem {
                id: cache_key_owned.clone(),
                title: title_owned.clone(),
                media_type: SupportedImageFormat::Svg.media_type().to_owned(),
                width,
                height,
                byte_size,
                image: Some(image),
            }),
            Err(error) => MediaLoadState::from_decode_error(&title_owned, error),
        };
        let _ = this.update(cx, |_, cx| {
            let cache = cx.default_global::<MediaArtifactCache>();
            cache.insert(cache_key_owned.clone(), state);
            late::ended(&cache_key_owned, cx);
            cx.notify();
        });
    })
    .detach();
    None
}

fn image_metadata_blocked(attachment: &v1::Attachment) -> Option<String> {
    let (Some(width), Some(height)) = (attachment.width, attachment.height) else {
        return None;
    };
    if width == 0 || height == 0 {
        return Some("attachment declares zero width or height".to_owned());
    }
    if width > MAX_IMAGE_DIMENSION || height > MAX_IMAGE_DIMENSION {
        return Some(format!(
            "attachment is {width}x{height}, exceeding the {MAX_IMAGE_DIMENSION}px dimension cap"
        ));
    }
    let pixels = u64::from(width).saturating_mul(u64::from(height));
    if pixels > MAX_IMAGE_PIXELS {
        return Some(format!(
            "attachment is {width}x{height} ({pixels} pixels), exceeding the {MAX_IMAGE_PIXELS} pixel cap"
        ));
    }
    None
}

/// Fetches an attachment exclusively through `DesktopSession::fetch_artifact` and caches its preview state.
pub fn ensure_attachment_loaded(
    session: &DesktopSession,
    target: &AgentTarget,
    item: &v1::TranscriptItem,
    attachment: &v1::Attachment,
    cx: &mut Context<DesktopSession>,
) -> MediaLoadState {
    let key = attachment_cache_key(session, attachment);
    {
        let cache = cx.default_global::<MediaArtifactCache>();
        if let Some(state) = cache.get(&key) {
            return state;
        }
        if cache.is_in_flight(&key) {
            late::waits_for(&key, cx);
            return MediaLoadState::Loading;
        }
    }

    let name = if attachment.name.is_empty() {
        attachment.id.clone()
    } else {
        attachment.name.clone()
    };

    let media_type = normalize_media_type(&attachment.media_type);
    let format = SupportedImageFormat::from_media_type(&media_type);
    let html = is_html_media_type(&media_type);
    if format.is_none() && !html {
        return MediaLoadState::Blocked {
            name,
            reason: format!("unsupported attachment media type `{media_type}`"),
        };
    }

    let max_bytes = match format {
        Some(fmt) => max_bytes_for_format(fmt),
        None => MAX_HTML_BYTES,
    };
    let declared = usize::try_from(attachment.byte_size).unwrap_or(usize::MAX);
    if declared > max_bytes {
        let state = MediaLoadState::Blocked {
            name,
            reason: DecodeError::ByteCapExceeded {
                actual: declared,
                max: max_bytes,
            }
            .to_string(),
        };
        return fail_immediately(key, state, cx);
    }
    if format.is_some()
        && let Some(reason) = image_metadata_blocked(attachment)
    {
        let state = MediaLoadState::Blocked { name, reason };
        return fail_immediately(key, state, cx);
    }

    let artifact_id = attachment
        .artifact
        .as_ref()
        .map(|r| r.id.trim().to_owned())
        .filter(|id| !id.is_empty());
    let Some(artifact_id) = artifact_id else {
        let state = MediaLoadState::Blocked {
            name,
            reason: "attachment is missing its artifact reference".to_owned(),
        };
        return fail_immediately(key, state, cx);
    };
    if !validate_sha256_hex(&attachment.sha256) {
        let state = MediaLoadState::Blocked {
            name,
            reason: "attachment is missing a valid integrity digest".to_owned(),
        };
        return fail_immediately(key, state, cx);
    }

    {
        let cache = cx.default_global::<MediaArtifactCache>();
        if !cache.has_capacity_for_load() {
            late::waits_for_slot(cx);
            return MediaLoadState::Loading;
        }
        cache.begin(&key);
        late::waits_for(&key, cx);
    }
    let artifact_target = build_transcript_attachment_target(session, target, item, attachment);
    let expected_sha = attachment.sha256.clone();
    let rpc = session.fetch_artifact(artifact_target, &artifact_id, &expected_sha);
    let fetch_handle = session.rt.spawn(async move {
        let stream = rpc
            .await
            .map_err(|err| DecodeError::DecodeFailed(err.to_string()))?;
        collect_bounded_artifact_stream(stream, max_bytes).await
    });
    let svg_renderer = cx.svg_renderer();
    let executor = cx.background_executor().clone();
    let attachment_id = attachment.id.clone();
    let media_type_clone = media_type.clone();
    let declared_size = declared.min(MAX_IMAGE_BYTES);
    let key_for_task = key.clone();
    let name_for_task = name.clone();

    let sanitize_executor = executor.clone();
    cx.spawn(async move |this, cx| {
        let final_state = match fetch_handle.await {
            Ok(Ok(bytes)) => {
                let actual_byte_size = if bytes.is_empty() {
                    declared_size
                } else {
                    bytes.len().min(MAX_IMAGE_BYTES)
                };
                if let Some(fmt) = format {
                    match decode::decode_image_off_thread(fmt, bytes, svg_renderer, &executor).await
                    {
                        Ok((image, width, height)) => MediaLoadState::Ready(MediaPreviewItem {
                            id: attachment_id.clone(),
                            title: name_for_task.clone(),
                            media_type: media_type_clone.clone(),
                            width,
                            height,
                            byte_size: actual_byte_size,
                            image: Some(image),
                        }),
                        Err(error) => MediaLoadState::from_decode_error(&name_for_task, error),
                    }
                } else {
                    let name_for_html = name_for_task.clone();
                    let preview = sanitize_executor
                        .spawn(async move {
                            let text = String::from_utf8_lossy(&bytes);
                            sanitize::inspect_html_inert(&text)
                        })
                        .await;
                    MediaLoadState::InertHtml {
                        name: name_for_html,
                        preview,
                    }
                }
            }
            Ok(Err(error)) => MediaLoadState::from_decode_error(&name_for_task, error),
            Err(error) => MediaLoadState::Failed {
                name: name_for_task.clone(),
                reason: error.to_string(),
            },
        };
        let _ = this.update(cx, |_, cx| {
            let cache = cx.default_global::<MediaArtifactCache>();
            cache.insert(key_for_task.clone(), final_state);
            late::ended(&key_for_task, cx);
            cx.notify();
        });
    })
    .detach();

    MediaLoadState::Loading
}

fn format_byte_size(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn fit_preview_dimensions(width: u32, height: u32) -> (f32, f32) {
    let w = width.max(1) as f32;
    let h = height.max(1) as f32;
    let scale = (PREVIEW_MAX_W / w).min(PREVIEW_MAX_H / h).min(1.0);
    ((w * scale).max(1.0), (h * scale).max(1.0))
}

fn truncate_preview(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    let mut out: String = trimmed.chars().take(max_chars).collect();
    out.push('…');
    out
}

fn security_card(
    id: String,
    icon: &'static str,
    title: impl Into<SharedString>,
    detail: impl Into<SharedString>,
    bump: f32,
) -> AnyElement {
    div()
        .id(SharedString::from(id))
        .w_full()
        .min_w_0()
        .flex()
        .flex_row()
        .items_start()
        .gap(px(8.0))
        .px(px(10.0))
        .py(px(8.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::DANGER.alpha(0.45))
        .child(
            div()
                .flex_none()
                .pt(px(1.0))
                .child(components::icon(icon, 14.0, theme::DANGER)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    components::text(theme::size::CHROME_SMALL + bump, theme::DANGER, title)
                        .font_weight(FontWeight::MEDIUM)
                        .truncate(),
                )
                .child(
                    components::metadata(theme::size::TRAY_LABEL + bump, detail)
                        .min_w_0()
                        .truncate(),
                ),
        )
        .into_any_element()
}

fn failed_attachment_card(
    id: String,
    title: impl Into<SharedString>,
    detail: impl Into<SharedString>,
    cache_key: String,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let retry_id = SharedString::from(format!("{id}-retry"));
    div()
        .id(SharedString::from(id))
        .w_full()
        .min_w_0()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .px(px(10.0))
        .py(px(8.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::DANGER.alpha(0.45))
        .child(
            div()
                .flex_none()
                .child(components::icon("triangle", 14.0, theme::DANGER)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    components::text(theme::size::CHROME_SMALL + bump, theme::DANGER, title)
                        .font_weight(FontWeight::MEDIUM)
                        .truncate(),
                )
                .child(
                    components::metadata(theme::size::TRAY_LABEL + bump, detail)
                        .min_w_0()
                        .truncate(),
                ),
        )
        .child(
            components::secondary_button(retry_id, "Retry")
                .h(px(22.0))
                .px(px(8.0))
                .text_size(theme::type_px(theme::size::TRAY_LABEL, bump))
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    cx.default_global::<MediaArtifactCache>()
                        .invalidate(&cache_key);
                    cx.notify();
                })),
        )
        .into_any_element()
}

fn render_image_ready_card(
    session_entity: &gpui::Entity<DesktopSession>,
    item_key: &str,
    attachment: &v1::Attachment,
    preview_item: &MediaPreviewItem,
    bump: f32,
    window_id: Option<WindowId>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let title = if preview_item.title.is_empty() {
        attachment.name.clone()
    } else {
        preview_item.title.clone()
    };
    let (dw, dh) = fit_preview_dimensions(preview_item.width, preview_item.height);
    let lightbox_item = preview_item.clone();
    let preview_element = if let Some(image) = preview_item.image.clone() {
        div()
            .id(SharedString::from(format!(
                "attachment-image-{item_key}-{}",
                attachment.id
            )))
            .w_full()
            .min_w_0()
            .px(px(10.0))
            .py(px(8.0))
            .flex()
            .justify_center()
            .cursor_pointer()
            .on_click(cx.listener(move |_, _: &ClickEvent, window, cx| {
                overlays::open_lightbox_in_window(window_id, lightbox_item.clone(), window, cx);
                cx.notify();
            }))
            .child(
                img(ImageSource::from(image))
                    .w(px(dw))
                    .h(px(dh))
                    .object_fit(ObjectFit::Contain),
            )
            .into_any_element()
    } else {
        div()
            .px(px(10.0))
            .py(px(8.0))
            .child(components::metadata(
                theme::size::TRAY_LABEL + bump,
                "Decoded preview unavailable",
            ))
            .into_any_element()
    };

    let inspect_item = preview_item.clone();
    let inspect_id = SharedString::from(format!("attachment-inspect-{item_key}-{}", attachment.id));
    let metadata = format!(
        "{} · {}×{} · {}",
        preview_item.media_type,
        preview_item.width,
        preview_item.height,
        format_byte_size(preview_item.byte_size)
    );
    let _ = session_entity;

    div()
        .id(SharedString::from(format!(
            "attachment-card-{item_key}-{}",
            attachment.id
        )))
        .w_full()
        .min_w_0()
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::LINE)
        .overflow_hidden()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .w_full()
                .min_w_0()
                .h(px(28.0))
                .px(px(10.0))
                .bg(theme::RAISED)
                .border_b_1()
                .border_color(theme::LINE)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .min_w_0()
                        .child(components::icon("scan-eye", 12.0, theme::ACCENT))
                        .child(
                            components::mono(theme::size::MONO_COUNTER + bump, theme::MUTED, title)
                                .min_w_0()
                                .truncate(),
                        ),
                )
                .child(
                    div()
                        .id(inspect_id)
                        .flex_none()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .h(px(20.0))
                        .px(px(7.0))
                        .rounded(px(5.0))
                        .bg(theme::PANEL)
                        .border_1()
                        .border_color(theme::CARD_EDGE)
                        .hover(|s| s.bg(theme::RAISED).border_color(theme::HOVER_EDGE))
                        .cursor_pointer()
                        .child(components::icon("maximize-2", 11.0, theme::BODY))
                        .child(components::text(
                            theme::size::TRAY_LABEL + bump,
                            theme::BODY,
                            "Inspect",
                        ))
                        .on_click(cx.listener(move |_, _: &ClickEvent, window, cx| {
                            overlays::open_lightbox_in_window(
                                window_id,
                                inspect_item.clone(),
                                window,
                                cx,
                            );
                            cx.notify();
                        })),
                ),
        )
        .child(preview_element)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .w_full()
                .min_w_0()
                .px(px(10.0))
                .py(px(5.0))
                .border_t_1()
                .border_color(theme::LINE)
                .child(components::icon("shield-check", 11.0, theme::ACCENT))
                .child(
                    components::mono(theme::size::TRAY_LABEL + bump, theme::MUTED, metadata)
                        .min_w_0()
                        .truncate(),
                ),
        )
        .into_any_element()
}

fn render_inert_html_card(
    item_key: &str,
    attachment: &v1::Attachment,
    name: &str,
    preview: &InertHtmlResult,
    bump: f32,
) -> AnyElement {
    let violation_count = preview.violations.len();
    let (icon, color, label) = if violation_count == 0 {
        (
            "shield-check",
            theme::ACCENT,
            "Inert HTML · no active content".to_owned(),
        )
    } else {
        (
            "triangle",
            theme::RECONNECT,
            format!("Inert HTML · {violation_count} violation(s) blocked in preview"),
        )
    };
    let plain = if preview.plain_preview.trim().is_empty() {
        "(no text preview)".to_owned()
    } else {
        truncate_preview(&preview.plain_preview, 1200)
    };
    let mut body = div()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .w_full()
        .min_w_0()
        .p(px(10.0));
    for violation in preview.violations.iter().take(3) {
        body = body.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.0))
                .min_w_0()
                .child(components::icon("circle-x", 11.0, theme::DANGER))
                .child(
                    components::metadata(theme::size::TRAY_LABEL + bump, violation.to_string())
                        .min_w_0()
                        .truncate(),
                ),
        );
    }
    body = body.child(
        div()
            .w_full()
            .min_w_0()
            .px(px(8.0))
            .py(px(6.0))
            .rounded(px(6.0))
            .bg(theme::BG)
            .font_family(theme::FONT_MONO)
            .text_size(px(theme::size::MONO_COUNTER + bump))
            .line_height(px(theme::size::MONO_COUNTER_LINE + bump))
            .text_color(theme::BODY)
            .child(SharedString::from(plain)),
    );

    div()
        .id(SharedString::from(format!(
            "attachment-html-{item_key}-{}",
            attachment.id
        )))
        .w_full()
        .min_w_0()
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::LINE)
        .overflow_hidden()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .w_full()
                .h(px(28.0))
                .px(px(10.0))
                .bg(theme::RAISED)
                .border_b_1()
                .border_color(theme::LINE)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .min_w_0()
                        .child(components::icon(icon, 12.0, color))
                        .child(
                            components::mono(theme::size::MONO_COUNTER + bump, theme::MUTED, label)
                                .min_w_0()
                                .truncate(),
                        ),
                )
                .child(
                    components::text(
                        theme::size::TRAY_LABEL + bump,
                        theme::MUTED,
                        name.to_owned(),
                    )
                    .min_w_0()
                    .truncate(),
                ),
        )
        .child(body)
        .into_any_element()
}

fn render_attachment_chip(item_key: &str, attachment: &v1::Attachment, bump: f32) -> AnyElement {
    let name = if attachment.name.is_empty() {
        attachment.id.clone()
    } else {
        attachment.name.clone()
    };
    let media_type = normalize_media_type(&attachment.media_type);
    let media_type = if media_type.is_empty() {
        "application/octet-stream".to_owned()
    } else {
        media_type
    };
    let meta = format!(
        "{} · {}",
        media_type,
        format_byte_size(usize::try_from(attachment.byte_size).unwrap_or(usize::MAX))
    );
    div()
        .id(SharedString::from(format!(
            "attachment-chip-{item_key}-{}",
            attachment.id
        )))
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .max_w(px(320.0))
        .min_w_0()
        .px(px(10.0))
        .py(px(6.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::LINE)
        .child(components::icon("paperclip", 13.0, theme::MUTED))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(1.0))
                .child(
                    components::text(theme::size::CHROME_SMALL + bump, theme::INK, name)
                        .min_w_0()
                        .truncate(),
                )
                .child(
                    components::mono(theme::size::TRAY_LABEL + bump, theme::MUTED, meta)
                        .min_w_0()
                        .truncate(),
                ),
        )
        .into_any_element()
}

pub fn render_item_attachments(
    session: &DesktopSession,
    target: &AgentTarget,
    item: &v1::TranscriptItem,
    item_key: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    render_item_attachments_for_window(session, target, item, item_key, bump, None, cx)
}

#[allow(clippy::too_many_arguments)]
pub fn render_item_attachments_for_window(
    session: &DesktopSession,
    target: &AgentTarget,
    item: &v1::TranscriptItem,
    item_key: &str,
    bump: f32,
    window_id: Option<WindowId>,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    if item.attachments.is_empty() {
        return None;
    }

    let session_entity = cx.entity();
    let mut cards: Vec<AnyElement> = Vec::new();
    let mut ready_images: Vec<MediaPreviewItem> = Vec::new();

    for attachment in &item.attachments {
        let name = if attachment.name.is_empty() {
            attachment.id.clone()
        } else {
            attachment.name.clone()
        };
        let format = SupportedImageFormat::from_media_type(&attachment.media_type);
        let html = is_html_media_type(&attachment.media_type);

        if format.is_some() {
            let state = ensure_attachment_loaded(session, target, item, attachment, cx);
            match state {
                MediaLoadState::Loading => {
                    cards.push(
                        div()
                            .id(SharedString::from(format!(
                                "attachment-loading-{item_key}-{}",
                                attachment.id
                            )))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .px(px(10.0))
                            .py(px(7.0))
                            .rounded(px(8.0))
                            .bg(theme::PANEL)
                            .border_1()
                            .border_color(theme::LINE)
                            .child(components::icon("scan-eye", 13.0, theme::MUTED))
                            .child(components::metadata(
                                theme::size::TRAY_LABEL + bump,
                                format!("Loading {name}…"),
                            ))
                            .into_any_element(),
                    );
                }
                MediaLoadState::Ready(preview) => {
                    if preview.image.is_some() {
                        ready_images.push(preview.clone());
                    }
                    cards.push(render_image_ready_card(
                        &session_entity,
                        item_key,
                        attachment,
                        &preview,
                        bump,
                        window_id,
                        cx,
                    ));
                }
                MediaLoadState::Blocked {
                    name: blocked_name,
                    reason,
                } => cards.push(security_card(
                    format!("attachment-blocked-{item_key}-{}", attachment.id),
                    "circle-x",
                    format!("Blocked · {blocked_name}"),
                    reason,
                    bump,
                )),
                MediaLoadState::Failed {
                    name: failed_name,
                    reason,
                } => cards.push(failed_attachment_card(
                    format!("attachment-failed-{item_key}-{}", attachment.id),
                    format!("Unavailable · {failed_name}"),
                    reason,
                    attachment_cache_key(session, attachment),
                    bump,
                    cx,
                )),
                MediaLoadState::InertHtml {
                    name: html_name,
                    preview,
                } => cards.push(render_inert_html_card(
                    item_key, attachment, &html_name, &preview, bump,
                )),
            }
        } else if html {
            let state = ensure_attachment_loaded(session, target, item, attachment, cx);
            match state {
                MediaLoadState::Loading => cards.push(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .px(px(10.0))
                        .py(px(7.0))
                        .rounded(px(8.0))
                        .bg(theme::PANEL)
                        .border_1()
                        .border_color(theme::LINE)
                        .child(components::icon("scan-eye", 13.0, theme::MUTED))
                        .child(components::metadata(
                            theme::size::TRAY_LABEL + bump,
                            format!("Loading {name}…"),
                        ))
                        .into_any_element(),
                ),
                MediaLoadState::InertHtml {
                    name: html_name,
                    preview,
                } => cards.push(render_inert_html_card(
                    item_key, attachment, &html_name, &preview, bump,
                )),
                MediaLoadState::Blocked {
                    name: blocked_name,
                    reason,
                } => cards.push(security_card(
                    format!("attachment-blocked-{item_key}-{}", attachment.id),
                    "circle-x",
                    format!("Blocked · {blocked_name}"),
                    reason,
                    bump,
                )),
                MediaLoadState::Failed {
                    name: failed_name,
                    reason,
                } => cards.push(failed_attachment_card(
                    format!("attachment-failed-{item_key}-{}", attachment.id),
                    format!("Unavailable · {failed_name}"),
                    reason,
                    attachment_cache_key(session, attachment),
                    bump,
                    cx,
                )),
                MediaLoadState::Ready(preview) => cards.push(render_image_ready_card(
                    &session_entity,
                    item_key,
                    attachment,
                    &preview,
                    bump,
                    window_id,
                    cx,
                )),
            }
        } else if super::design_card::is_akdesign_attachment(attachment) {
            cards.push(super::design_card::render_attachment_design_card(
                session,
                &session_entity,
                target,
                item,
                attachment,
                format!("att-{item_key}-{}", attachment.id),
                Some(RowRef::new(&target.thread_id, item_key)),
                bump,
                cx,
            ));
        } else {
            cards.push(render_attachment_chip(item_key, attachment, bump));
        }
    }

    if ready_images.len() >= 2 {
        let before = ready_images[0].clone();
        let after = ready_images[1].clone();
        let compare_button = div()
            .id(SharedString::from(format!("attachment-compare-{item_key}")))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(5.0))
            .h(px(26.0))
            .px(px(9.0))
            .rounded(px(6.0))
            .bg(theme::PANEL)
            .border_1()
            .border_color(theme::ACCENT.alpha(0.45))
            .hover(|s| {
                s.bg(theme::RAISED)
                    .border_color(theme::ACCENT)
                    .text_color(theme::INK)
            })
            .font_family(theme::FONT_SANS)
            .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme::ACCENT)
            .cursor_pointer()
            .child(components::icon("arrow-left-right", 12.0, theme::ACCENT))
            .child("Compare Before/After")
            .on_click(cx.listener(move |_, _: &ClickEvent, window, cx| {
                overlays::open_swipe_diff_in_window(
                    window_id,
                    before.clone(),
                    after.clone(),
                    window,
                    cx,
                );
                cx.notify();
            }));
        cards.push(compare_button.into_any_element());
    }

    if cards.is_empty() {
        return None;
    }

    let mut column = div().w_full().min_w_0().flex().flex_col().gap(px(6.0));
    for card in cards {
        column = column.child(card);
    }
    Some(column.into_any_element())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use akort_client::shadow::atlas::ENV_LOCAL;
    use akort_client::{AkortStore, BackendMode, DeviceScope, connect};
    use akort_ui_session::session::{AgentPresentation, bootstrap_store};

    fn chunk(offset: u64, data: &[u8], total: u64, final_chunk: bool) -> v1::ArtifactChunk {
        v1::ArtifactChunk {
            offset,
            data: data.to_vec(),
            final_chunk,
            total_bytes: total,
            sha256: "a".repeat(64),
        }
    }

    fn stream_of(
        chunks: Vec<Result<v1::ArtifactChunk, akort_client::ClientError>>,
    ) -> akort_client::ArtifactStream {
        Box::pin(tokio_stream::iter(chunks))
    }

    #[tokio::test]
    async fn bounded_stream_collects_and_rejects_caps_and_errors() {
        let ok = collect_bounded_artifact_stream(
            stream_of(vec![
                Ok(chunk(0, b"abc", 6, false)),
                Ok(chunk(3, b"def", 6, true)),
            ]),
            6,
        )
        .await
        .expect("collect ok");
        assert_eq!(ok, b"abcdef");

        let total_cap =
            collect_bounded_artifact_stream(stream_of(vec![Ok(chunk(0, b"ab", 100, true))]), 10)
                .await
                .unwrap_err();
        assert!(matches!(total_cap, DecodeError::ByteCapExceeded { .. }));

        let accumulated_cap = collect_bounded_artifact_stream(
            stream_of(vec![
                Ok(chunk(0, b"abcdef", 0, false)),
                Ok(chunk(6, b"ghij", 0, true)),
            ]),
            8,
        )
        .await
        .unwrap_err();
        assert_eq!(
            accumulated_cap,
            DecodeError::ByteCapExceeded { actual: 10, max: 8 }
        );

        let stream_err = collect_bounded_artifact_stream(
            stream_of(vec![Err(akort_client::ClientError::Closed)]),
            16,
        )
        .await
        .unwrap_err();
        assert!(matches!(stream_err, DecodeError::DecodeFailed(_)));
    }

    #[gpui::test]
    fn cache_is_bounded_with_lru_eviction(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let cache = cx.default_global::<MediaArtifactCache>();
            for i in 0..MAX_CACHED_MEDIA_ENTRIES {
                cache.begin_frame();
                cache.insert(
                    format!("k-{i}"),
                    MediaLoadState::Blocked {
                        name: "x".to_owned(),
                        reason: "r".to_owned(),
                    },
                );
            }
            cache.begin_frame();
            for i in 0..5 {
                cache.insert(
                    format!("k-{}", MAX_CACHED_MEDIA_ENTRIES + i),
                    MediaLoadState::Blocked {
                        name: "x".to_owned(),
                        reason: "r".to_owned(),
                    },
                );
            }
            assert_eq!(cache.cached_entry_count(), MAX_CACHED_MEDIA_ENTRIES);
            assert!(cache.get("k-0").is_none());
            assert!(cache.get("k-5").is_some());
            cache.begin_frame();
            cache.insert(
                "k-new".to_owned(),
                MediaLoadState::Blocked {
                    name: "n".to_owned(),
                    reason: "r".to_owned(),
                },
            );
            assert_eq!(cache.cached_entry_count(), MAX_CACHED_MEDIA_ENTRIES);
            assert!(cache.get("k-5").is_some());
        });
    }

    #[gpui::test]
    fn attachment_byte_cap_blocks_before_fetch_and_inline_svg_decodes(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::AppContext as _;

        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime"),
        );
        let (store, shadow, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let scope = DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            };
            let store = AkortStore::new(connected.client.clone(), scope);
            let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
            (store, connected.shadow, mission_id)
        });
        let session =
            cx.new(|cx| DesktopSession::new(rt, store, shadow, "shadow", mission_id, false, cx));

        let target = AgentTarget {
            mission_id: "mission-live".to_owned(),
            agent_id: "agent-client".to_owned(),
            thread_id: "thread-live".to_owned(),
        };
        let item = v1::TranscriptItem {
            thread_id: "thread-live".to_owned(),
            turn_id: "turn-1".to_owned(),
            ..Default::default()
        };
        let oversize = v1::Attachment {
            id: "att-big".to_owned(),
            media_type: "image/png".to_owned(),
            byte_size: (MAX_IMAGE_BYTES + 1) as u64,
            sha256: "a".repeat(64),
            name: "big.png".to_owned(),
            artifact: Some(v1::Ref {
                kind: "artifact".to_owned(),
                id: "art-big".to_owned(),
                revision: 1,
                environment_id: ENV_LOCAL.to_owned(),
            }),
            ..Default::default()
        };
        let built = cx.update(|cx| {
            build_transcript_attachment_target(session.read(cx), &target, &item, &oversize)
        });
        assert_eq!(built.environment_id, ENV_LOCAL);
        assert_eq!(built.mission_id.as_deref(), Some("mission-live"));
        assert_eq!(built.thread_id.as_deref(), Some("thread-live"));
        assert_eq!(built.entity_id.as_deref(), Some("agent-client"));

        session.update(cx, |session, cx| {
            let state = ensure_attachment_loaded(session, &target, &item, &oversize, cx);
            assert!(matches!(
                state,
                MediaLoadState::Blocked { ref reason, .. } if reason.contains("exceeding")
            ));
        });

        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="24"><rect width="32" height="24" /></svg>"#.to_vec();
        let key = inline_svg_cache_key(&svg);
        let first = session.update(cx, |_, cx| {
            ensure_inline_svg_decoded(&key, "Inline SVG", svg.clone(), cx)
        });
        assert!(first.is_none());
        cx.run_until_parked();
        session.update(cx, |_, cx| {
            let cached = ensure_inline_svg_decoded(&key, "Inline SVG", svg, cx);
            let Some(MediaLoadState::Ready(item)) = cached else {
                panic!("expected decoded inline svg, got missing");
            };
            assert_eq!((item.width, item.height), (32, 24));
            assert!(item.image.is_some());
        });

        let _ = AgentPresentation::Inline;
    }
}
