//! Loaded attachments, bounded by count and decoded size.

use super::*;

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
    pub(super) fn from_decode_error(name: &str, error: DecodeError) -> Self {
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

    pub(super) fn get(&mut self, key: &str) -> Option<MediaLoadState> {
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

    pub(super) fn is_in_flight(&self, key: &str) -> bool {
        self.in_flight.contains(key)
    }

    pub fn has_capacity_for_load(&self) -> bool {
        self.in_flight.len() < MAX_CONCURRENT_MEDIA_LOADS
    }

    pub(super) fn begin(&mut self, key: &str) {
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

    pub(super) fn insert(&mut self, key: String, state: MediaLoadState) {
        self.insert_inner(key, state, true);
    }

    pub(super) fn insert_rendered(&mut self, key: String, state: MediaLoadState) {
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

pub(super) fn normalize_media_type(media_type: &str) -> String {
    media_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

pub(super) fn is_html_media_type(media_type: &str) -> bool {
    matches!(
        normalize_media_type(media_type).as_str(),
        "text/html" | "application/xhtml+xml"
    )
}

pub(super) fn validate_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(super) fn attachment_cache_key(
    session: &DesktopSession,
    attachment: &v1::Attachment,
) -> String {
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
