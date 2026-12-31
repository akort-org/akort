//! Fetches and decodes attachments in the background.

use super::cache::{
    attachment_cache_key, is_html_media_type, normalize_media_type, validate_sha256_hex,
};
use super::*;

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
