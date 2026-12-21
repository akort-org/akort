//! LRU-bounded GPUI Global cache for asynchronously loaded and decoded project favicons.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gpui::{Context, Global, Image, ImageFormat, RenderImage};

use crate::session::DesktopSession;
use crate::views::agent_chat::decode::{
    self, MAX_FAVICON_DIMENSION, MAX_FAVICON_PIXELS, SupportedImageFormat, ValidatedImage,
    decode_validated_image_with_limits, validate_image_bytes_with_limits,
};
use crate::views::agent_chat::sanitize;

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

type CacheKey = (String, String);

struct CacheEntry {
    state: FaviconState,
    decoded_bytes: usize,
    recorded_at: Instant,
    last_seen_epoch: AtomicU64,
    last_seen_order: AtomicU64,
    priority_epoch: AtomicU64,
}

impl CacheEntry {
    fn is_expired(&self, now: Instant) -> bool {
        matches!(self.state, FaviconState::Empty | FaviconState::Failed)
            && now.saturating_duration_since(self.recorded_at) >= NEGATIVE_FAVICON_TTL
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
    render_order: AtomicU64,
    fetch_dispatches: u64,
    evictions: u64,
}

impl Global for FaviconCache {}

impl FaviconCache {
    pub const MAX_ENTRIES: usize = MAX_CACHED_FAVICONS;
    pub const MAX_DECODED_BYTES: usize = MAX_FAVICON_DECODED_BYTES;

    pub fn begin_render_pass(&mut self) {
        self.render_epoch = self.render_epoch.wrapping_add(1).max(1);
        self.render_order.store(0, Ordering::Relaxed);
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

    fn next_render_order(&self) -> u64 {
        if self.render_epoch > 0 {
            self.render_order.fetch_add(1, Ordering::Relaxed)
        } else {
            0
        }
    }

    fn mark_seen(&self, entry: &CacheEntry, priority: bool) {
        let ep = self.render_epoch;
        if ep > 0 {
            if entry.last_seen_epoch.swap(ep, Ordering::Relaxed) != ep {
                let order = self.render_order.fetch_add(1, Ordering::Relaxed);
                entry.last_seen_order.store(order, Ordering::Relaxed);
            }
            if priority {
                entry.priority_epoch.store(ep, Ordering::Relaxed);
            }
        } else if priority {
            entry.priority_epoch.store(1, Ordering::Relaxed);
        }
    }

    pub fn lookup(&self, project_id: &str, cache_key: &str) -> Option<Arc<RenderImage>> {
        let entry = self
            .entries
            .get(&(project_id.to_owned(), cache_key.to_owned()))?;
        self.mark_seen(entry, false);
        match &entry.state {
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

    fn is_epoch_pinned(&self, entry: &CacheEntry) -> bool {
        self.render_epoch > 0 && entry.last_seen_epoch.load(Ordering::Relaxed) >= self.render_epoch
    }

    fn is_evictable(&self, entry: &CacheEntry, priority: bool) -> bool {
        let p = entry.priority_epoch.load(Ordering::Relaxed);
        // Modals render after the sidebar, so non-priority sweeps protect priority entries across one pass.
        let ep = self.render_epoch;
        let p_protected = p > 0
            && if ep == 0 {
                !priority
            } else if priority {
                p >= ep
            } else {
                p >= ep.saturating_sub(1).max(1)
            };
        !p_protected && (priority || !self.is_epoch_pinned(entry))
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
                let rank = if !self.is_epoch_pinned(e) {
                    if self.render_epoch == 0 {
                        (true, 0u8, 0u64, 0u64, idx)
                    } else {
                        (
                            true,
                            u8::from(!matches!(e.state, FaviconState::Loading)),
                            u64::MAX - e.last_seen_epoch.load(Ordering::Relaxed),
                            e.last_seen_order.load(Ordering::Relaxed),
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
        meta: (u64, u64, u64),
    ) {
        self.total_decoded_bytes = self.total_decoded_bytes.saturating_add(decoded_bytes);
        self.entries.insert(
            key.clone(),
            CacheEntry {
                state,
                decoded_bytes,
                recorded_at,
                last_seen_epoch: AtomicU64::new(meta.0),
                last_seen_order: AtomicU64::new(meta.1),
                priority_epoch: AtomicU64::new(meta.2),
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
        priority: bool,
    ) {
        if self.generation(&key.0) != expected_gen {
            return;
        }
        self.in_flight.remove(&key);
        self.remove_project_keys(&key.0, Some(&key.1));
        if decoded_bytes > Self::MAX_DECODED_BYTES {
            self.remove_key(&key);
            return;
        }
        let prev = self.remove_key(&key).map(|r| {
            (
                r.last_seen_epoch.load(Ordering::Relaxed),
                r.last_seen_order.load(Ordering::Relaxed),
                r.priority_epoch.load(Ordering::Relaxed),
            )
        });
        self.evicted_cooldown.remove(&key);
        let eff_priority = priority && (prev.is_some() || self.render_epoch == 0);
        if !self.evict_for_capacity(now, 1, decoded_bytes, eff_priority) {
            return;
        }
        let (epoch, order, prev_p) =
            prev.unwrap_or_else(|| (self.render_epoch, self.next_render_order(), 0));
        let p_epoch = if eff_priority {
            prev_p.max(self.render_epoch.max(1))
        } else {
            prev_p
        };
        self.store_entry(&key, state, decoded_bytes, now, (epoch, order, p_epoch));
    }

    fn lookup_or_begin_at(
        &mut self,
        key: &CacheKey,
        now: Instant,
        priority: bool,
    ) -> LookupOutcome {
        if let Some(entry) = self.entries.get(key) {
            if entry.is_expired(now) {
                self.remove_key(key);
            } else {
                self.mark_seen(entry, priority);
                let state = entry.state.clone();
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
        let meta = (
            self.render_epoch,
            self.next_render_order(),
            if priority {
                self.render_epoch.max(1)
            } else {
                0
            },
        );
        self.store_entry(key, FaviconState::Loading, 0, now, meta);
        self.in_flight.insert(key.clone());
        self.fetch_dispatches = self.fetch_dispatches.saturating_add(1);
        LookupOutcome::Start(self.generation(&key.0))
    }

    pub fn ensure_loaded(
        project_id: &str,
        cache_key: &str,
        session: &DesktopSession,
        cx: &mut Context<DesktopSession>,
    ) -> Option<Arc<RenderImage>> {
        Self::ensure_loaded_inner(project_id, cache_key, false, session, cx)
    }

    pub fn ensure_loaded_priority(
        project_id: &str,
        cache_key: &str,
        session: &DesktopSession,
        cx: &mut Context<DesktopSession>,
    ) -> Option<Arc<RenderImage>> {
        Self::ensure_loaded_inner(project_id, cache_key, true, session, cx)
    }

    fn ensure_loaded_inner(
        project_id: &str,
        cache_key: &str,
        priority: bool,
        session: &DesktopSession,
        cx: &mut Context<DesktopSession>,
    ) -> Option<Arc<RenderImage>> {
        let key = (project_id.to_owned(), cache_key.to_owned());
        let expected_gen = match cx.default_global::<FaviconCache>().lookup_or_begin_at(
            &key,
            Instant::now(),
            priority,
        ) {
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
                    priority,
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
mod tests {
    use super::*;

    type ReadyImg = (Arc<RenderImage>, usize);
    const REV: &str = "rev:1:path:";

    fn key(id: &str) -> CacheKey {
        (id.to_owned(), REV.to_owned())
    }

    fn tiny_img() -> ReadyImg {
        let rgba = [0x33u8, 0x99, 0xEE, 0xFF].repeat(16 * 16);
        let png = encode_uncompressed_rgba_png(&rgba, 16, 16);
        let r = gpui::SvgRenderer::new(Arc::new(()));
        let (img, w, h) = decode_raster_favicon_capped(SupportedImageFormat::Png, png, r).unwrap();
        (img, rgba_byte_size(w, h))
    }

    fn put(c: &mut FaviconCache, id: &str, st: FaviconState, sz: usize, t: Instant) {
        let g = c.generation(id);
        c.insert_at(key(id), g, st, sz, t, false);
    }

    fn put_ready(c: &mut FaviconCache, id: &str, r: &ReadyImg, t: Instant) {
        put(c, id, FaviconState::Ready(Arc::clone(&r.0)), r.1, t);
    }

    fn fetch_ok(c: &mut FaviconCache, k: &CacheKey, t: Instant, prio: bool, r: &ReadyImg) {
        let LookupOutcome::Start(g) = c.lookup_or_begin_at(k, t, prio) else {
            panic!("expected Start for {}", k.0);
        };
        let st = FaviconState::Ready(Arc::clone(&r.0));
        c.insert_at(k.clone(), g, st, r.1, t, prio);
    }

    fn is_start(c: &mut FaviconCache, k: &CacheKey, t: Instant) -> bool {
        matches!(c.lookup_or_begin_at(k, t, false), LookupOutcome::Start(_))
    }

    fn pump(
        c: &mut FaviconCache,
        keys: &[CacheKey],
        t: Instant,
        r: &ReadyImg,
        mut counts: Option<&mut [usize]>,
    ) -> Vec<CacheKey> {
        c.begin_render_pass();
        let mut started = Vec::new();
        for (idx, k) in keys.iter().enumerate() {
            if let LookupOutcome::Start(g) = c.lookup_or_begin_at(k, t, false) {
                if let Some(cnt) = counts.as_deref_mut() {
                    cnt[idx] += 1;
                }
                started.push((k.clone(), g));
            }
        }
        for (k, g) in &started {
            let st = FaviconState::Ready(Arc::clone(&r.0));
            c.insert_at(k.clone(), *g, st, r.1, t, false);
        }
        started.into_iter().map(|(k, _)| k).collect()
    }

    #[test]
    fn cache_key_and_svg_dimensions_work() {
        assert_ne!(favicon_cache_key(1, "a.svg"), favicon_cache_key(2, "a.svg"));
        assert_ne!(favicon_cache_key(1, "a.svg"), favicon_cache_key(1, "b.svg"));
        assert_eq!(svg_target_dimensions(None, None), (64, 64));
        assert_eq!(svg_target_dimensions(Some(16), Some(16)), (64, 64));
        assert_eq!(svg_target_dimensions(Some(32), Some(16)), (64, 32));
    }

    #[test]
    fn lru_eviction_invalidation_and_byte_budget_work() {
        let (mut c, t0) = (FaviconCache::default(), Instant::now());
        for i in 0..(MAX_CACHED_FAVICONS + 10) {
            put(&mut c, &format!("p-{i}"), FaviconState::Empty, 0, t0);
        }
        let last = format!("p-{}", MAX_CACHED_FAVICONS + 9);
        assert_eq!(c.len(), MAX_CACHED_FAVICONS);
        assert!(c.state("p-0", REV).is_none());
        assert!(matches!(c.state(&last, REV), Some(FaviconState::Empty)));
        let stale = c.generation(&last);
        c.invalidate(&last);
        c.insert_at(key(&last), stale, FaviconState::Empty, 0, t0, false);
        assert!(c.state(&last, REV).is_none());

        c.clear();
        for i in 0..6 {
            put(&mut c, &format!("b-{i}"), FaviconState::Empty, 4 << 20, t0);
        }
        assert!(c.decoded_bytes() <= MAX_FAVICON_DECODED_BYTES && c.len() == 4);
        assert!(c.state("b-0", REV).is_none() && c.state("b-1", REV).is_none());
        assert!(c.state("b-5", REV).is_some());
    }

    #[test]
    fn negative_entries_expire_after_ttl_and_allow_refetch() {
        let (mut c, t0, k) = (FaviconCache::default(), Instant::now(), key("ttl"));
        put(&mut c, "ttl", FaviconState::Empty, 0, t0);
        let t1 = t0 + Duration::from_secs(10);
        assert!(matches!(
            c.state_at(&k.0, &k.1, t1),
            Some(FaviconState::Empty)
        ));
        assert!(matches!(
            c.lookup_or_begin_at(&k, t1, false),
            LookupOutcome::Hit(None)
        ));
        let exp = t0 + NEGATIVE_FAVICON_TTL + Duration::from_secs(1);
        assert!(c.state_at(&k.0, &k.1, exp).is_none() && is_start(&mut c, &k, exp));
    }

    #[test]
    fn raster_1024_favicon_downsamples_and_ten_fit_under_one_mib() {
        let rgba = [0x22u8, 0x88, 0xEE, 0xCC].repeat(1024 * 1024);
        let png = encode_uncompressed_rgba_png(&rgba, 1024, 1024);
        let r = gpui::SvgRenderer::new(Arc::new(()));
        let dec = |p: Vec<u8>| {
            decode_raster_favicon_capped(SupportedImageFormat::Png, p, r.clone()).unwrap()
        };
        let (img, w, h) = dec(png.clone());
        let bytes = img.as_bytes(0).unwrap();
        assert_eq!(
            (w, h, bytes.len()),
            (MAX_CACHED_FAVICON_DIM, MAX_CACHED_FAVICON_DIM, 65_536)
        );
        assert_eq!(&bytes[0..4], &[0xEE, 0x88, 0x22, 0xCC]);

        let (mut c, t0) = (FaviconCache::default(), Instant::now());
        for i in 0..10 {
            let (im, w, h) = dec(png.clone());
            put_ready(&mut c, &format!("hi-{i}"), &(im, rgba_byte_size(w, h)), t0);
        }
        assert_eq!((c.len(), c.decoded_bytes()), (10, 10 * 65_536));
        assert!(c.decoded_bytes() < 1024 * 1024);
        assert!((0..10).all(|i| c.lookup(&format!("hi-{i}"), REV).is_some()));
    }

    #[test]
    fn exceeding_max_entries_settles_without_eviction_refetch_loop() {
        let (mut c, t0, total) = (
            FaviconCache::default(),
            Instant::now(),
            MAX_CACHED_FAVICONS + 20,
        );
        let keys: Vec<CacheKey> = (0..total).map(|i| key(&format!("m-{i}"))).collect();
        let (mut fetches, mut settled) = (vec![0usize; total], false);
        for _ in 0..64 {
            let mut started = Vec::new();
            for (idx, k) in keys.iter().enumerate() {
                if let LookupOutcome::Start(g) = c.lookup_or_begin_at(k, t0, false) {
                    fetches[idx] += 1;
                    started.push((k.clone(), g));
                }
            }
            if started.is_empty() {
                settled = true;
                break;
            }
            for (k, g) in started {
                c.insert_at(k, g, FaviconState::Empty, 65_536, t0, false);
            }
        }
        assert!(settled && c.len() == MAX_CACHED_FAVICONS && fetches.iter().all(|&n| n == 1));
        let soon = t0 + Duration::from_secs(5);
        assert!(matches!(
            c.lookup_or_begin_at(&keys[0], soon, false),
            LookupOutcome::Deferred
        ));
        c.invalidate(&keys[0].0);
        assert!(is_start(&mut c, &keys[0], soon));
        let after = t0 + EVICTED_REFETCH_COOLDOWN + Duration::from_secs(1);
        assert!(is_start(&mut c, &keys[1], after));
    }

    #[test]
    fn render_epoch_pinning_handles_700_rows_with_zero_evictions_and_zero_refetches() {
        let (img, mut c, t0) = (tiny_img(), FaviconCache::default(), Instant::now());
        let keys: Vec<CacheKey> = (0..700).map(|i| key(&format!("row-{i:04}"))).collect();
        let (mut fetches, mut settled) = (vec![0usize; keys.len()], false);
        for _ in 0..64 {
            if pump(&mut c, &keys, t0, &img, Some(&mut fetches)).is_empty() {
                settled = true;
                break;
            }
        }
        assert!(settled && c.len() == MAX_CACHED_FAVICONS && c.evictions() == 0);
        assert_eq!(c.fetch_dispatches(), MAX_CACHED_FAVICONS as u64);
        assert!(c.evicted_cooldown.is_empty());
        assert!(fetches[..MAX_CACHED_FAVICONS].iter().all(|&n| n == 1));
        assert!(fetches[MAX_CACHED_FAVICONS..].iter().all(|&n| n == 0));

        let later = t0 + EVICTED_REFETCH_COOLDOWN + Duration::from_secs(60);
        assert!((0..10).all(|_| pump(&mut c, &keys, later, &img, None).is_empty()));
        assert_eq!(
            (c.fetch_dispatches(), c.evictions()),
            (MAX_CACHED_FAVICONS as u64, 0)
        );

        // Prepending a new front row evicts 1 stale entry, loads it once, and settles cleanly.
        let mut ext = vec![key("aaa-new")];
        ext.extend(keys.iter().cloned());
        assert_eq!(pump(&mut c, &ext, later, &img, None), vec![key("aaa-new")]);
        assert!((0..10).all(|_| pump(&mut c, &ext, later, &img, None).is_empty()));
        assert_eq!(
            (c.evictions(), c.fetch_dispatches()),
            (1, (MAX_CACHED_FAVICONS + 1) as u64)
        );

        // Removing the first 4 rows sweeps those 4 stale entries cleanly for 4 new rows.
        let swept: usize = (0..8)
            .map(|_| pump(&mut c, &ext[4..], later, &img, None).len())
            .sum();
        assert_eq!((swept, c.evictions(), c.len()), (4, 5, MAX_CACHED_FAVICONS));
        assert!(ext[..4].iter().all(|k| c.state(&k.0, &k.1).is_none()));
        assert!(
            ext[MAX_CACHED_FAVICONS..MAX_CACHED_FAVICONS + 4]
                .iter()
                .all(|k| c.state(&k.0, &k.1).is_some())
        );
    }

    #[test]
    fn priority_preview_and_filter_switch_dispatch_immediately_without_thrash() {
        let (img, t0) = (tiny_img(), Instant::now());
        let keys: Vec<CacheKey> = (0..MAX_CACHED_FAVICONS)
            .map(|i| key(&format!("p-{i:03}")))
            .collect();
        let preview = key("preview-129");

        // Mixed Ready + Empty pinned in pass E: priority #129 in SAME pass prefers evicting Empty.
        let mut c = FaviconCache::default();
        c.begin_render_pass();
        for (i, k) in keys.iter().enumerate() {
            if i == 42 {
                put(&mut c, &k.0, FaviconState::Empty, 0, t0);
            } else {
                put_ready(&mut c, &k.0, &img, t0);
            }
        }
        fetch_ok(&mut c, &preview, t0, true, &img);
        assert!(c.state(&keys[42].0, REV).is_none() && c.lookup(&preview.0, REV).is_some());

        // Sidebar + active priority preview settle across frames without evicting preview.
        for _ in 0..6 {
            let _ = pump(&mut c, &keys, t0, &img, None);
            assert!(matches!(
                c.lookup_or_begin_at(&preview, t0, true),
                LookupOutcome::Hit(Some(_))
            ));
        }
        assert!(c.lookup(&preview.0, REV).is_some());

        // All 128 Ready pinned in pass E: priority evicts oldest LRU Ready entry and caches preview.
        let mut ready = FaviconCache::default();
        ready.begin_render_pass();
        for k in &keys {
            put_ready(&mut ready, &k.0, &img, t0);
        }
        fetch_ok(&mut ready, &preview, t0, true, &img);
        assert!(ready.state(&keys[0].0, REV).is_none() && ready.lookup(&preview.0, REV).is_some());

        // Filter switch from 128 cached entries (pass E) to 1 uncached entry (pass E+1) dispatches on first render.
        let filtered = key("filtered-only");
        ready.begin_render_pass();
        let ev = ready.evictions();
        fetch_ok(&mut ready, &filtered, t0, false, &img);
        assert_eq!(ready.evictions(), ev + 1);
        assert!(ready.lookup(&filtered.0, REV).is_some());
    }
}
