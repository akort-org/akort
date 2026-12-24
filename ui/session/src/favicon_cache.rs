//! LRU-bounded GPUI Global cache for asynchronously loaded and decoded project favicons.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{Context, Global, Image, ImageFormat, RenderImage};

use crate::session::{DesktopSession, ManagementView, SettingsPage};
use akort_ui_kit::images::decode::{
    self, MAX_FAVICON_DIMENSION, MAX_FAVICON_PIXELS, SupportedImageFormat, ValidatedImage,
    decode_validated_image_with_limits, validate_image_bytes_with_limits,
};
use akort_ui_kit::images::sanitize;

pub const MAX_CACHED_FAVICONS: usize = 128;
pub const MAX_CACHED_FAVICON_DIM: u32 = 128;
pub const MAX_CONCURRENT_FAVICON_LOADS: usize = 8;
pub const MAX_FAVICON_BYTES: usize = 512 * 1024;
pub const MAX_FAVICON_DECODED_BYTES: usize = 16 * 1024 * 1024;
pub const NEGATIVE_FAVICON_TTL: Duration = Duration::from_secs(30);
pub const EVICTED_REFETCH_COOLDOWN: Duration = Duration::from_secs(30);
const MAX_EVICTED_COOLDOWN_ENTRIES: usize = 512;
const SVG_RASTER_EDGE_PX: f32 = 64.0;

#[derive(Clone)]
pub enum FaviconState {
    Loading,
    Ready(Arc<RenderImage>),
    Empty,
    Failed,
}

/// A part of the app that draws project icons and repaints on its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaviconSurface {
    Rail,
    Header,
    Page,
    Palette,
    NewThread,
    /// The preview the owner is editing; it may displace an icon that another surface shows.
    ProjectSettings,
}

impl FaviconSurface {
    const COUNT: usize = 6;
    /// Surfaces that come and go. The rail and header together show at most one screen of icons.
    const CLOSABLE: [Self; 4] = [
        Self::Page,
        Self::Palette,
        Self::NewThread,
        Self::ProjectSettings,
    ];

    fn is_open(self, session: &DesktopSession) -> bool {
        match self {
            Self::Rail | Self::Header => true,
            Self::Page => session.visible_management() == Some(ManagementView::Home),
            Self::Palette => session.command_palette_open,
            Self::NewThread => session.new_thread_popover_open,
            Self::ProjectSettings => {
                session.settings_open && matches!(session.settings_page, SettingsPage::Project(_))
            }
        }
    }

    fn has_priority(self) -> bool {
        self == Self::ProjectSettings
    }
}

type CacheKey = (String, String);

struct CacheEntry {
    state: FaviconState,
    decoded_bytes: usize,
    recorded_at: Instant,
    /// The pass of each surface that last drew this icon.
    seen: [u64; FaviconSurface::COUNT],
    last_seen_order: u64,
}

impl CacheEntry {
    fn is_expired(&self, now: Instant) -> bool {
        matches!(self.state, FaviconState::Empty | FaviconState::Failed)
            && now.saturating_duration_since(self.recorded_at) >= NEGATIVE_FAVICON_TTL
    }

    fn last_seen_epoch(&self) -> u64 {
        self.seen.into_iter().max().unwrap_or(0)
    }
}

pub fn favicon_cache_key(revision: u64, favicon_path: &str) -> String {
    format!("rev:{revision}:path:{favicon_path}")
}

#[derive(Default)]
pub struct FaviconCache {
    entries: HashMap<CacheKey, CacheEntry>,
    lru: Vec<CacheKey>,
    in_flight: HashSet<CacheKey>,
    evicted_cooldown: HashMap<CacheKey, Instant>,
    generations: HashMap<String, u64>,
    total_decoded_bytes: usize,
    render_epoch: u64,
    /// The latest pass of each surface, or 0 while it is closed. Icons seen in one are never evicted for another's.
    passes: [u64; FaviconSurface::COUNT],
    render_order: u64,
    revision: u64,
    fetch_dispatches: u64,
    evictions: u64,
}

impl Global for FaviconCache {}

impl FaviconCache {
    pub const MAX_ENTRIES: usize = MAX_CACHED_FAVICONS;
    pub const MAX_DECODED_BYTES: usize = MAX_FAVICON_DECODED_BYTES;

    /// Starts drawing `surface` anew: what it showed before no longer counts as visible.
    pub fn begin_render_pass(&mut self, surface: FaviconSurface) {
        self.render_epoch = self.render_epoch.wrapping_add(1).max(1);
        self.passes[surface as usize] = self.render_epoch;
        self.render_order = 0;
    }

    fn release_closed_surfaces(&mut self, session: &DesktopSession) {
        for surface in FaviconSurface::CLOSABLE {
            if !surface.is_open(session) {
                self.passes[surface as usize] = 0;
            }
        }
    }

    /// Changes when an icon that is already drawn may look different.
    #[doc(hidden)]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn fetch_dispatches(&self) -> u64 {
        self.fetch_dispatches
    }

    pub fn evictions(&self) -> u64 {
        self.evictions
    }

    pub fn in_flight_len(&self) -> usize {
        self.in_flight.len()
    }

    pub fn decoded_bytes(&self) -> usize {
        self.total_decoded_bytes
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn next_render_order(&mut self) -> u64 {
        let order = self.render_order;
        self.render_order += u64::from(self.render_epoch > 0);
        order
    }

    fn mark_seen(&mut self, key: &CacheKey, surface: FaviconSurface) {
        let pass = self.passes[surface as usize];
        let order = self.next_render_order();
        if let Some(entry) = self.entries.get_mut(key)
            && entry.seen[surface as usize] != pass
        {
            entry.seen[surface as usize] = pass;
            entry.last_seen_order = order;
        }
    }

    fn seen_only_by(&self, surface: FaviconSurface) -> [u64; FaviconSurface::COUNT] {
        let mut seen = [0; FaviconSurface::COUNT];
        seen[surface as usize] = self.passes[surface as usize];
        seen
    }

    pub fn lookup(&self, project_id: &str, cache_key: &str) -> Option<Arc<RenderImage>> {
        let key = (project_id.to_owned(), cache_key.to_owned());
        match &self.entries.get(&key)?.state {
            FaviconState::Ready(image) => Some(Arc::clone(image)),
            _ => None,
        }
    }

    pub fn state(&self, project_id: &str, cache_key: &str) -> Option<&FaviconState> {
        self.state_at(project_id, cache_key, Instant::now())
    }

    fn state_at(&self, project_id: &str, cache_key: &str, now: Instant) -> Option<&FaviconState> {
        self.entries
            .get(&(project_id.to_owned(), cache_key.to_owned()))
            .filter(|entry| !entry.is_expired(now))
            .map(|entry| &entry.state)
    }

    fn remove_project_keys(&mut self, project_id: &str, keep_key: Option<&str>) {
        let stale: Vec<CacheKey> = self
            .entries
            .keys()
            .filter(|(p, k)| p == project_id && keep_key != Some(k.as_str()))
            .cloned()
            .collect();
        for k in stale {
            self.remove_key(&k);
        }
    }

    pub fn invalidate(&mut self, project_id: &str) {
        let g = self.generations.entry(project_id.to_owned()).or_insert(0);
        *g = g.wrapping_add(1);
        self.revision += 1;
        self.remove_project_keys(project_id, None);
        self.in_flight.retain(|(pid, _)| pid != project_id);
        self.evicted_cooldown
            .retain(|(pid, _), _| pid != project_id);
    }

    pub fn clear(&mut self) {
        let mut generations = std::mem::take(&mut self.generations);
        for g in generations.values_mut() {
            *g = g.wrapping_add(1);
        }
        *self = Self {
            generations,
            revision: self.revision + 1,
            ..Self::default()
        };
    }

    fn generation(&self, project_id: &str) -> u64 {
        self.generations.get(project_id).copied().unwrap_or(0)
    }

    fn remove_key(&mut self, key: &CacheKey) -> Option<CacheEntry> {
        self.lru.retain(|k| k != key);
        let removed = self.entries.remove(key)?;
        self.total_decoded_bytes = self
            .total_decoded_bytes
            .saturating_sub(removed.decoded_bytes);
        Some(removed)
    }

    fn touch(&mut self, key: &CacheKey) {
        if let Some(pos) = self.lru.iter().position(|k| k == key) {
            self.lru.remove(pos);
        }
        self.lru.insert(0, key.clone());
    }

    fn record_evicted_cooldown(&mut self, key: CacheKey, now: Instant) {
        self.evicted_cooldown.insert(key, now);
        if self.evicted_cooldown.len() <= MAX_EVICTED_COOLDOWN_ENTRIES {
            return;
        }
        self.evicted_cooldown
            .retain(|_, ts| now.saturating_duration_since(*ts) < EVICTED_REFETCH_COOLDOWN);
        while self.evicted_cooldown.len() > MAX_EVICTED_COOLDOWN_ENTRIES {
            let Some(k) = self
                .evicted_cooldown
                .iter()
                .min_by_key(|(_, t)| **t)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.evicted_cooldown.remove(&k);
        }
    }

    fn is_on_screen(&self, entry: &CacheEntry) -> bool {
        self.passes
            .iter()
            .zip(entry.seen)
            .any(|(&pass, seen)| pass > 0 && seen == pass)
    }

    fn is_evictable(&self, entry: &CacheEntry, priority: bool) -> bool {
        priority || !self.is_on_screen(entry)
    }

    fn select_eviction_victim(&self, priority: bool) -> Option<usize> {
        self.lru
            .iter()
            .enumerate()
            .filter_map(|(idx, key)| {
                let e = self
                    .entries
                    .get(key)
                    .filter(|e| self.is_evictable(e, priority))?;
                let rank = if !self.is_on_screen(e) {
                    if self.render_epoch == 0 {
                        (true, 0u8, 0u64, 0u64, idx)
                    } else {
                        (
                            true,
                            u8::from(!matches!(e.state, FaviconState::Loading)),
                            u64::MAX - e.last_seen_epoch(),
                            e.last_seen_order,
                            idx,
                        )
                    }
                } else {
                    let b = match e.state {
                        FaviconState::Empty | FaviconState::Failed => 2,
                        FaviconState::Ready(_) => 1,
                        FaviconState::Loading => 0,
                    };
                    (false, b, 0, 0, idx)
                };
                Some((idx, rank))
            })
            .max_by_key(|&(_, r)| r)
            .map(|(i, _)| i)
    }

    fn evict_for_capacity(
        &mut self,
        now: Instant,
        slots: usize,
        bytes: usize,
        priority: bool,
    ) -> bool {
        if slots > Self::MAX_ENTRIES || bytes > Self::MAX_DECODED_BYTES {
            return false;
        }
        let (ev_s, ev_b) = self
            .entries
            .values()
            .filter(|e| self.is_evictable(e, priority))
            .fold((0usize, 0usize), |(s, b), e| {
                (s + 1, b.saturating_add(e.decoded_bytes))
            });
        if self.entries.len().saturating_sub(ev_s) + slots > Self::MAX_ENTRIES
            || self.total_decoded_bytes.saturating_sub(ev_b) + bytes > Self::MAX_DECODED_BYTES
        {
            return false;
        }
        while self.entries.len().saturating_add(slots) > Self::MAX_ENTRIES
            || self.total_decoded_bytes.saturating_add(bytes) > Self::MAX_DECODED_BYTES
        {
            let Some(victim_idx) = self.select_eviction_victim(priority) else {
                return false;
            };
            let victim = self.lru.remove(victim_idx);
            if let Some(removed) = self.entries.remove(&victim) {
                self.total_decoded_bytes = self
                    .total_decoded_bytes
                    .saturating_sub(removed.decoded_bytes);
                self.evictions = self.evictions.saturating_add(1);
                if self.render_epoch == 0 {
                    self.record_evicted_cooldown(victim, now);
                }
            }
        }
        true
    }

    fn store_entry(
        &mut self,
        key: &CacheKey,
        state: FaviconState,
        decoded_bytes: usize,
        recorded_at: Instant,
        (seen, last_seen_order): ([u64; FaviconSurface::COUNT], u64),
    ) {
        self.total_decoded_bytes = self.total_decoded_bytes.saturating_add(decoded_bytes);
        self.entries.insert(
            key.clone(),
            CacheEntry {
                state,
                decoded_bytes,
                recorded_at,
                seen,
                last_seen_order,
            },
        );
        self.touch(key);
    }

    fn insert_at(
        &mut self,
        key: CacheKey,
        expected_gen: u64,
        state: FaviconState,
        decoded_bytes: usize,
        now: Instant,
        surface: FaviconSurface,
    ) {
        if self.generation(&key.0) != expected_gen {
            return;
        }
        self.revision += 1;
        self.in_flight.remove(&key);
        self.remove_project_keys(&key.0, Some(&key.1));
        if decoded_bytes > Self::MAX_DECODED_BYTES {
            self.remove_key(&key);
            return;
        }
        let prev = self
            .remove_key(&key)
            .map(|entry| (entry.seen, entry.last_seen_order));
        self.evicted_cooldown.remove(&key);
        // A preview swept while it loaded is no longer shown, so it may not displace an icon that is.
        let priority = surface.has_priority() && prev.is_some();
        if !self.evict_for_capacity(now, 1, decoded_bytes, priority) {
            return;
        }
        let meta = prev.unwrap_or_else(|| (self.seen_only_by(surface), self.next_render_order()));
        self.store_entry(&key, state, decoded_bytes, now, meta);
    }

    fn lookup_or_begin_at(
        &mut self,
        key: &CacheKey,
        now: Instant,
        surface: FaviconSurface,
    ) -> LookupOutcome {
        let priority = surface.has_priority();
        if priority {
            self.begin_render_pass(surface);
        }
        if let Some(entry) = self.entries.get(key) {
            if entry.is_expired(now) {
                self.remove_key(key);
            } else {
                let state = entry.state.clone();
                self.mark_seen(key, surface);
                self.touch(key);
                return match state {
                    FaviconState::Ready(image) => LookupOutcome::Hit(Some(image)),
                    FaviconState::Loading | FaviconState::Empty | FaviconState::Failed => {
                        LookupOutcome::Hit(None)
                    }
                };
            }
        }
        if !priority && self.render_epoch == 0 {
            if let Some(&evicted_at) = self.evicted_cooldown.get(key) {
                if now.saturating_duration_since(evicted_at) < EVICTED_REFETCH_COOLDOWN {
                    return LookupOutcome::Deferred;
                }
                self.evicted_cooldown.remove(key);
            }
        } else {
            self.evicted_cooldown.remove(key);
        }
        if self.in_flight.contains(key)
            || (!priority && self.in_flight.len() >= MAX_CONCURRENT_FAVICON_LOADS)
        {
            return LookupOutcome::Deferred;
        }
        self.remove_project_keys(&key.0, Some(&key.1));
        if !self.evict_for_capacity(now, 1, 1, priority) {
            return LookupOutcome::Deferred;
        }
        let meta = (self.seen_only_by(surface), self.next_render_order());
        self.store_entry(key, FaviconState::Loading, 0, now, meta);
        self.in_flight.insert(key.clone());
        self.fetch_dispatches = self.fetch_dispatches.saturating_add(1);
        LookupOutcome::Start(self.generation(&key.0))
    }

    /// Returns the icon if it is loaded, and otherwise fetches it for `surface`, which draws it now.
    pub fn ensure_loaded(
        surface: FaviconSurface,
        project_id: &str,
        cache_key: &str,
        session: &DesktopSession,
        cx: &mut Context<DesktopSession>,
    ) -> Option<Arc<RenderImage>> {
        let key = (project_id.to_owned(), cache_key.to_owned());
        let cache = cx.default_global::<FaviconCache>();
        cache.release_closed_surfaces(session);
        let expected_gen = match cache.lookup_or_begin_at(&key, Instant::now(), surface) {
            LookupOutcome::Hit(image) => return image,
            LookupOutcome::Deferred => return None,
            LookupOutcome::Start(gen_id) => gen_id,
        };
        let fetch = session
            .rt
            .spawn(session.store.get_project_favicon(project_id));
        let (svg, exec) = (cx.svg_renderer(), cx.background_executor().clone());
        cx.spawn(async move |this, cx| {
            let (state, bytes) = match fetch.await {
                Ok(Ok(r)) if r.found && !r.data.is_empty() && r.data.len() <= MAX_FAVICON_BYTES => {
                    decode_favicon_payload(&r.media_type, r.data, svg, &exec).await
                }
                Ok(Ok(r)) if r.found && !r.data.is_empty() => (FaviconState::Failed, 0),
                Ok(Ok(_)) => (FaviconState::Empty, 0),
                Ok(Err(_)) | Err(_) => (FaviconState::Failed, 0),
            };
            // Always notify on completion so releasing an in-flight slot wakes queued visible favicons.
            let _ = this.update(cx, |_, cx| {
                cx.default_global::<FaviconCache>().insert_at(
                    key,
                    expected_gen,
                    state,
                    bytes,
                    Instant::now(),
                    surface,
                );
                cx.notify();
            });
        })
        .detach();
        None
    }
}

enum LookupOutcome {
    Hit(Option<Arc<RenderImage>>),
    Deferred,
    Start(u64),
}

fn normalized_media_type(raw: &str) -> String {
    raw.split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

fn svg_target_dimensions(width: Option<u32>, height: Option<u32>) -> (u32, u32) {
    match (width, height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => {
            let s = SVG_RASTER_EDGE_PX / (w.max(h) as f32);
            (
                ((w as f32) * s).round().max(1.0) as u32,
                ((h as f32) * s).round().max(1.0) as u32,
            )
        }
        _ => (SVG_RASTER_EDGE_PX as u32, SVG_RASTER_EDGE_PX as u32),
    }
}

fn rgba_byte_size(w: u32, h: u32) -> usize {
    (w as usize).saturating_mul(h as usize).saturating_mul(4)
}

pub fn capped_favicon_dimensions(w: u32, h: u32) -> (u32, u32) {
    if w <= MAX_CACHED_FAVICON_DIM && h <= MAX_CACHED_FAVICON_DIM {
        return (w.max(1), h.max(1));
    }
    let s = f64::from(MAX_CACHED_FAVICON_DIM) / f64::from(w.max(h));
    (
        ((f64::from(w) * s).round() as u32).clamp(1, MAX_CACHED_FAVICON_DIM),
        ((f64::from(h) * s).round() as u32).clamp(1, MAX_CACHED_FAVICON_DIM),
    )
}

fn downsample_bgra_to_rgba(src: &[u8], src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Vec<u8> {
    let mut out = vec![0u8; rgba_byte_size(dst_w, dst_h)];
    let (sw, sh, dw, dh) = (src_w as u64, src_h as u64, dst_w as u64, dst_h as u64);
    for dy in 0..dh {
        let y0 = (dy * sh) / dh;
        let y1 = (((dy + 1) * sh) / dh).max(y0 + 1).min(sh);
        for dx in 0..dw {
            let x0 = (dx * sw) / dw;
            let x1 = (((dx + 1) * sw) / dw).max(x0 + 1).min(sw);
            let count = (x1 - x0) * (y1 - y0);
            let (mut sr, mut sg, mut sb, mut sa) = (0u64, 0u64, 0u64, 0u64);
            for sy in y0..y1 {
                let row = (sy as usize) * (src_w as usize) * 4;
                for sx in x0..x1 {
                    let p = &src[row + (sx as usize) * 4..];
                    let a = u64::from(p[3]);
                    sb += u64::from(p[0]) * a;
                    sg += u64::from(p[1]) * a;
                    sr += u64::from(p[2]) * a;
                    sa += a;
                }
            }
            let h = sa / 2;
            let dst = ((dy as usize) * (dst_w as usize) + (dx as usize)) * 4;
            out[dst..dst + 4].copy_from_slice(&[
                (sr + h).checked_div(sa).unwrap_or(0) as u8,
                (sg + h).checked_div(sa).unwrap_or(0) as u8,
                (sb + h).checked_div(sa).unwrap_or(0) as u8,
                ((sa + count / 2) / count) as u8,
            ]);
        }
    }
    out
}

fn crc32(parts: &[&[u8]]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in parts.iter().flat_map(|p| p.iter()) {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (0u32.wrapping_sub(crc & 1)));
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let (mut s1, mut s2) = (1u32, 0u32);
    for &b in data {
        s1 = (s1 + u32::from(b)) % 65_521;
        s2 = (s2 + s1) % 65_521;
    }
    (s2 << 16) | s1
}

fn write_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    out.extend_from_slice(&crc32(&[chunk_type, data]).to_be_bytes());
}

pub(crate) fn encode_uncompressed_rgba_png(rgba: &[u8], width: u32, height: u32) -> Vec<u8> {
    let row_bytes = (width as usize) * 4;
    let mut raw = Vec::with_capacity((row_bytes + 1) * (height as usize));
    for row in rgba.chunks_exact(row_bytes) {
        raw.push(0);
        raw.extend_from_slice(row);
    }
    let mut zlib = Vec::with_capacity(raw.len() + (raw.len() / 65_535 + 1) * 5 + 6);
    zlib.extend_from_slice(&[0x78, 0x01]);
    let chunks = raw.chunks(u16::MAX as usize);
    let total = chunks.len().max(1);
    for (idx, blk) in chunks.enumerate() {
        let len = blk.len() as u16;
        zlib.push(u8::from(idx + 1 == total));
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(blk);
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());
    let mut png = Vec::with_capacity(zlib.len() + 64);
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    (ihdr[8], ihdr[9]) = (8, 6);
    write_png_chunk(&mut png, b"IHDR", &ihdr);
    write_png_chunk(&mut png, b"IDAT", &zlib);
    write_png_chunk(&mut png, b"IEND", &[]);
    png
}

pub(crate) fn decode_raster_favicon_capped(
    format: SupportedImageFormat,
    data: Vec<u8>,
    svg_renderer: gpui::SvgRenderer,
) -> Result<(Arc<RenderImage>, u32, u32), decode::DecodeError> {
    let validated =
        validate_image_bytes_with_limits(format, &data, MAX_FAVICON_DIMENSION, MAX_FAVICON_PIXELS)?;
    let (image, w, h) = decode_validated_image_with_limits(
        validated,
        svg_renderer.clone(),
        MAX_FAVICON_DIMENSION,
        MAX_FAVICON_PIXELS,
    )?;
    if w <= MAX_CACHED_FAVICON_DIM && h <= MAX_CACHED_FAVICON_DIM {
        return Ok((image, w, h));
    }
    let src_bgra = image
        .as_bytes(0)
        .filter(|buf| buf.len() >= rgba_byte_size(w, h))
        .ok_or_else(|| decode::DecodeError::DecodeFailed("missing decoded favicon frame".into()))?;
    let (dst_w, dst_h) = capped_favicon_dimensions(w, h);
    let rgba = downsample_bgra_to_rgba(src_bgra, w, h, dst_w, dst_h);
    let png = encode_uncompressed_rgba_png(&rgba, dst_w, dst_h);
    let downsampled = Image::from_bytes(ImageFormat::Png, png)
        .to_image_data(svg_renderer)
        .map_err(|err| decode::DecodeError::DecodeFailed(err.to_string()))?;
    let size = downsampled.size(0);
    Ok((
        downsampled,
        size.width.0.max(0) as u32,
        size.height.0.max(0) as u32,
    ))
}

async fn decode_favicon_payload(
    media_type: &str,
    data: Vec<u8>,
    svg_renderer: gpui::SvgRenderer,
    executor: &gpui::BackgroundExecutor,
) -> (FaviconState, usize) {
    let media_norm = normalized_media_type(media_type);
    let Some(format) = SupportedImageFormat::from_media_type(&media_norm)
        .or_else(|| SupportedImageFormat::sniff_magic(&data))
    else {
        return (FaviconState::Failed, 0);
    };
    let res = executor
        .spawn(async move {
            if format == SupportedImageFormat::Svg {
                let s =
                    sanitize::sanitize_svg(&data).map_err(decode::DecodeError::SanitizeDenied)?;
                let (width, height) = svg_target_dimensions(s.width, s.height);
                let v = ValidatedImage {
                    format,
                    width,
                    height,
                    byte_size: data.len(),
                    sanitized_bytes: s.bytes,
                };
                decode_validated_image_with_limits(
                    v,
                    svg_renderer,
                    MAX_FAVICON_DIMENSION,
                    MAX_FAVICON_PIXELS,
                )
            } else {
                decode_raster_favicon_capped(format, data, svg_renderer)
            }
        })
        .await;
    match res {
        Ok((image, w, h)) => (FaviconState::Ready(image), rgba_byte_size(w, h)),
        Err(_) => (FaviconState::Failed, 0),
    }
}

#[cfg(test)]
mod tests;
