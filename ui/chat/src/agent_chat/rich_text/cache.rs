//! Parsed messages kept between frames, least recently used first out.

use super::*;

struct RichTextCacheEntry {
    message: Arc<PreparedRichMessage>,
    last_used_gen: u64,
}

#[derive(Default)]
pub struct RichTextCache {
    entries: HashMap<(u64, usize, String), RichTextCacheEntry>,
    lru: Vec<(u64, usize, String)>,
    frame_gen: u64,
}

impl Global for RichTextCache {}

pub const MAX_RICH_TEXT_CACHE_ENTRIES: usize = 256;

fn hash_text_bytes(text: &str) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

impl RichTextCache {
    pub fn begin_frame(&mut self) {
        self.frame_gen = self.frame_gen.wrapping_add(1);
    }

    pub(super) fn get(&mut self, text: &str) -> Option<Arc<PreparedRichMessage>> {
        let key = (hash_text_bytes(text), text.len(), text.to_owned());
        let frame_gen = self.frame_gen;
        let entry = self.entries.get_mut(&key)?;
        entry.last_used_gen = frame_gen;
        let message = Arc::clone(&entry.message);
        self.touch(&key);
        Some(message)
    }

    fn touch(&mut self, key: &(u64, usize, String)) {
        if let Some(pos) = self.lru.iter().position(|existing| existing == key) {
            self.lru.remove(pos);
        }
        self.lru.insert(0, key.clone());
    }

    pub(super) fn insert(&mut self, text: &str, message: Arc<PreparedRichMessage>) {
        let key = (hash_text_bytes(text), text.len(), text.to_owned());
        let frame_gen = self.frame_gen;
        self.entries.insert(
            key.clone(),
            RichTextCacheEntry {
                message,
                last_used_gen: frame_gen,
            },
        );
        self.touch(&key);
        while self.entries.len() > MAX_RICH_TEXT_CACHE_ENTRIES {
            let pos = self
                .lru
                .iter()
                .rposition(|candidate| {
                    self.entries
                        .get(candidate)
                        .is_some_and(|entry| entry.last_used_gen != frame_gen)
                })
                .unwrap_or_else(|| self.lru.len().saturating_sub(1));
            let evicted = self.lru.remove(pos);
            self.entries.remove(&evicted);
        }
    }

    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }
}

pub fn begin_rich_text_frame(cx: &mut App) {
    cx.default_global::<RichTextCache>().begin_frame();
}
