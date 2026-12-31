//! Parsed messages kept between frames, those drawn longest ago out first.

use super::*;

struct RichTextCacheEntry {
    message: Arc<PreparedRichMessage>,
    last_used_frame: u64,
}

/// One entry for each message, so that a streamed reply replaces its own.
#[derive(Default)]
pub struct RichTextCache {
    entries: HashMap<String, RichTextCacheEntry>,
    frame: u64,
}

impl Global for RichTextCache {}

pub const MAX_RICH_TEXT_CACHE_ENTRIES: usize = 256;

impl RichTextCache {
    pub fn begin_frame(&mut self) {
        self.frame = self.frame.wrapping_add(1);
    }

    /// The parsed message, unless its text changed since.
    pub(super) fn get(
        &mut self,
        message_key: &str,
        body: BodyText<'_>,
    ) -> Option<Arc<PreparedRichMessage>> {
        let entry = self.entries.get_mut(message_key)?;
        if !entry.message.from.is(body) {
            return None;
        }
        entry.last_used_frame = self.frame;
        Some(Arc::clone(&entry.message))
    }

    pub(super) fn insert(&mut self, message_key: &str, message: Arc<PreparedRichMessage>) {
        let entry = RichTextCacheEntry {
            message,
            last_used_frame: self.frame,
        };
        self.entries.insert(message_key.to_owned(), entry);
        while self.entries.len() > MAX_RICH_TEXT_CACHE_ENTRIES {
            let others = self.entries.iter().filter(|(key, _)| *key != message_key);
            let oldest = others.min_by_key(|(_, entry)| entry.last_used_frame);
            let Some(oldest) = oldest.map(|(key, _)| key.clone()) else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }

    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }
}

pub fn begin_rich_text_frame(cx: &mut App) {
    cx.default_global::<RichTextCache>().begin_frame();
}

/// The parsed message; its text is parsed once for each change, not for each frame.
pub(super) fn cached_rich_message<'a>(
    message_key: &str,
    body: impl Into<BodyText<'a>>,
    cx: &mut App,
) -> Arc<PreparedRichMessage> {
    let body = body.into();
    let cache = cx.default_global::<RichTextCache>();
    if let Some(message) = cache.get(message_key, body) {
        return message;
    }
    let message = Arc::new(prepare_rich_message(body));
    cache.insert(message_key, Arc::clone(&message));
    message
}

/// The text of a message as it was sent, for its Copy button.
pub(crate) fn message_source(message_key: &str, text: &str, cx: &mut App) -> SharedString {
    cached_rich_message(message_key, text, cx).source().clone()
}

#[cfg(test)]
#[path = "cache_tests.rs"]
mod tests;
