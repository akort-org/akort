//! The text behind a card's "Source" view; an attachment's is fetched when it is asked for.

use gpui::{Context, SharedString};

use super::{AkDesignCardCache, MAX_AKDESIGN_ATTACHMENT_BYTES};
use crate::chat_view::late;
use crate::v1;
use akort_proto::DesignFileKind;
use akort_ui_design::design_inspector::akdesign::AkDesignSource;
use akort_ui_design::design_inspector::steer::collect_artifact_bytes;
use akort_ui_design::design_inspector::suffix_of;
use akort_ui_session::session::DesktopSession;

const MAX_SHOWN_CHARS: usize = 4_000;

/// Already clipped to what a card shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CardText {
    Loading { generation: u64 },
    Ready(SharedString),
    Failed(String),
}

/// Whether the card offers its source: a project file opens in an editor, and a `.fig` is not text.
pub(super) fn has_text(source: &AkDesignSource) -> bool {
    match source {
        AkDesignSource::Inline { .. } => true,
        AkDesignSource::Attachment { pill, .. } => *pill != suffix_of(DesignFileKind::Fig),
        AkDesignSource::WorkspaceFile { .. } => false,
    }
}

pub(super) fn clip(source: &str) -> SharedString {
    match source.char_indices().nth(MAX_SHOWN_CHARS) {
        Some((end, _)) => format!("{}\n… (truncated)", &source[..end]).into(),
        None => source.to_owned().into(),
    }
}

/// What the row waits for while the text under `cache_key` loads.
pub(super) fn wait_key(cache_key: &str) -> String {
    format!("{cache_key}:text")
}

/// The text of `source` if a card may show it; an attachment starts loading on the first call.
pub(super) fn ensure_text(
    session: &DesktopSession,
    source: &AkDesignSource,
    target: &v1::Target,
    cache_key: &str,
    cx: &mut Context<DesktopSession>,
) -> Option<CardText> {
    if !has_text(source) {
        return None;
    }
    let (artifact_id, sha256) = match source {
        AkDesignSource::Inline { source, .. } => return Some(CardText::Ready(clip(source))),
        AkDesignSource::Attachment {
            artifact_id,
            sha256,
            ..
        } => (artifact_id, sha256),
        AkDesignSource::WorkspaceFile { .. } => return None,
    };
    let cache = cx.default_global::<AkDesignCardCache>();
    if let Some(known) = cache.texts.get(cache_key) {
        return Some(known.clone());
    }
    let generation = cache.begin_text(cache_key);
    let rpc = session.fetch_artifact(target.clone(), artifact_id, sha256);
    let fetch = session.rt.spawn(async move {
        let stream = rpc.await.map_err(|error| error.to_string())?;
        let bytes = collect_artifact_bytes(stream, MAX_AKDESIGN_ATTACHMENT_BYTES)
            .await
            .map_err(|error| error.to_string())?;
        std::str::from_utf8(&bytes)
            .map(clip)
            .map_err(|_| "This file is not text".to_owned())
    });
    let key = cache_key.to_owned();
    cx.spawn(async move |this, cx| {
        let fetched = fetch
            .await
            .unwrap_or_else(|join| Err(format!("The source could not be loaded: {join}")));
        let text = match fetched {
            Ok(text) => CardText::Ready(text),
            Err(reason) => {
                tracing::warn!(
                    code = "design_source_unavailable",
                    %reason,
                    "the source of an attached design cannot be shown"
                );
                CardText::Failed(reason)
            }
        };
        // Without a session no card is left to show it.
        this.update(cx, |_, cx| {
            let cache = cx.default_global::<AkDesignCardCache>();
            if cache.commit_text(&key, generation, text) {
                late::ended(&wait_key(&key), cx);
                cx.notify();
            }
        })
        .ok();
    })
    .detach();
    Some(CardText::Loading { generation })
}
