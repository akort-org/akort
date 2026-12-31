//! Authorized, bounded artifact media loading, caching, and inline transcript attachment rendering.

mod attachments;
mod cache;
mod cards;
mod load;
#[cfg(test)]
mod tests;

pub use attachments::render_item_attachments_for_window;
pub use cache::{MediaArtifactCache, MediaLoadState, begin_media_frame, inline_svg_cache_key};
pub use load::{ensure_attachment_loaded, ensure_inline_svg_decoded, thread_attachments};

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
