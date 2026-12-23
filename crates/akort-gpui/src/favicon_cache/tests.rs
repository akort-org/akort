use super::FaviconSurface::{ProjectSettings, Rail};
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
    c.insert_at(key(id), g, st, sz, t, Rail);
}

fn put_ready(c: &mut FaviconCache, id: &str, r: &ReadyImg, t: Instant) {
    put(c, id, FaviconState::Ready(Arc::clone(&r.0)), r.1, t);
}

fn fetch_ok(c: &mut FaviconCache, k: &CacheKey, t: Instant, surface: FaviconSurface, r: &ReadyImg) {
    let LookupOutcome::Start(g) = c.lookup_or_begin_at(k, t, surface) else {
        panic!("expected Start for {}", k.0);
    };
    let st = FaviconState::Ready(Arc::clone(&r.0));
    c.insert_at(k.clone(), g, st, r.1, t, surface);
}

fn is_start(c: &mut FaviconCache, k: &CacheKey, t: Instant) -> bool {
    matches!(c.lookup_or_begin_at(k, t, Rail), LookupOutcome::Start(_))
}

fn pump(
    c: &mut FaviconCache,
    keys: &[CacheKey],
    t: Instant,
    r: &ReadyImg,
    mut counts: Option<&mut [usize]>,
) -> Vec<CacheKey> {
    c.begin_render_pass(Rail);
    let mut started = Vec::new();
    for (idx, k) in keys.iter().enumerate() {
        if let LookupOutcome::Start(g) = c.lookup_or_begin_at(k, t, Rail) {
            if let Some(cnt) = counts.as_deref_mut() {
                cnt[idx] += 1;
            }
            started.push((k.clone(), g));
        }
    }
    for (k, g) in &started {
        let st = FaviconState::Ready(Arc::clone(&r.0));
        c.insert_at(k.clone(), *g, st, r.1, t, Rail);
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
    c.insert_at(key(&last), stale, FaviconState::Empty, 0, t0, Rail);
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
        c.lookup_or_begin_at(&k, t1, Rail),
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
    let dec =
        |p: Vec<u8>| decode_raster_favicon_capped(SupportedImageFormat::Png, p, r.clone()).unwrap();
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
            if let LookupOutcome::Start(g) = c.lookup_or_begin_at(k, t0, Rail) {
                fetches[idx] += 1;
                started.push((k.clone(), g));
            }
        }
        if started.is_empty() {
            settled = true;
            break;
        }
        for (k, g) in started {
            c.insert_at(k, g, FaviconState::Empty, 65_536, t0, Rail);
        }
    }
    assert!(settled && c.len() == MAX_CACHED_FAVICONS && fetches.iter().all(|&n| n == 1));
    let soon = t0 + Duration::from_secs(5);
    assert!(matches!(
        c.lookup_or_begin_at(&keys[0], soon, Rail),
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
    c.begin_render_pass(Rail);
    for (i, k) in keys.iter().enumerate() {
        if i == 42 {
            put(&mut c, &k.0, FaviconState::Empty, 0, t0);
        } else {
            put_ready(&mut c, &k.0, &img, t0);
        }
    }
    fetch_ok(&mut c, &preview, t0, ProjectSettings, &img);
    assert!(c.state(&keys[42].0, REV).is_none() && c.lookup(&preview.0, REV).is_some());

    // Sidebar + active priority preview settle across frames without evicting preview.
    for _ in 0..6 {
        let _ = pump(&mut c, &keys, t0, &img, None);
        assert!(matches!(
            c.lookup_or_begin_at(&preview, t0, ProjectSettings),
            LookupOutcome::Hit(Some(_))
        ));
    }
    assert!(c.lookup(&preview.0, REV).is_some());

    // All 128 Ready pinned in pass E: priority evicts oldest LRU Ready entry and caches preview.
    let mut ready = FaviconCache::default();
    ready.begin_render_pass(Rail);
    for k in &keys {
        put_ready(&mut ready, &k.0, &img, t0);
    }
    fetch_ok(&mut ready, &preview, t0, ProjectSettings, &img);
    assert!(ready.state(&keys[0].0, REV).is_none() && ready.lookup(&preview.0, REV).is_some());

    // Filter switch from 128 cached entries (pass E) to 1 uncached entry (pass E+1) dispatches on first render.
    let filtered = key("filtered-only");
    ready.begin_render_pass(Rail);
    let ev = ready.evictions();
    fetch_ok(&mut ready, &filtered, t0, Rail, &img);
    assert_eq!(ready.evictions(), ev + 1);
    assert!(ready.lookup(&filtered.0, REV).is_some());
}

fn pinned(
    c: &mut FaviconCache,
    surface: FaviconSurface,
    ids: std::ops::Range<usize>,
    r: &ReadyImg,
) {
    c.begin_render_pass(surface);
    for ix in ids {
        let k = key(&format!("s-{ix:03}"));
        if let LookupOutcome::Start(g) = c.lookup_or_begin_at(&k, Instant::now(), surface) {
            let st = FaviconState::Ready(Arc::clone(&r.0));
            c.insert_at(k, g, st, r.1, Instant::now(), surface);
        }
    }
}

fn cached(c: &FaviconCache, ids: std::ops::Range<usize>) -> usize {
    ids.filter(|ix| c.lookup(&format!("s-{ix:03}"), REV).is_some())
        .count()
}

#[test]
fn a_surface_that_redraws_keeps_the_icons_of_the_ones_that_did_not() {
    let (img, mut c) = (tiny_img(), FaviconCache::default());
    pinned(&mut c, Rail, 0..20, &img);
    for page in 0..10 {
        let shown = 20 + page * 50..70 + page * 50;
        pinned(&mut c, FaviconSurface::Palette, shown.clone(), &img);
        assert_eq!(cached(&c, shown), 50, "page {page}");
        assert_eq!(cached(&c, 0..20), 20, "page {page}");
    }
    assert_eq!(c.len(), MAX_CACHED_FAVICONS);
}

#[test]
fn a_surface_full_of_icons_gives_them_up_only_once_it_is_closed() {
    let (img, mut c) = (tiny_img(), FaviconCache::default());
    pinned(&mut c, Rail, 0..20, &img);
    pinned(&mut c, FaviconSurface::Palette, 20..200, &img);
    assert_eq!(cached(&c, 20..200), MAX_CACHED_FAVICONS - 20);
    pinned(&mut c, FaviconSurface::Page, 200..230, &img);
    assert_eq!(cached(&c, 200..230), 0);

    c.passes[FaviconSurface::Palette as usize] = 0;
    pinned(&mut c, FaviconSurface::Page, 200..230, &img);
    assert_eq!(cached(&c, 200..230), 30);
    assert_eq!(cached(&c, 0..20), 20);
}
