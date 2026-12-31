//! Widths, counts and texts of the trigger.

use super::*;

fn job(label: &str) -> Option<Headline> {
    Some(Headline {
        label: label.to_owned().into(),
        animating: true,
    })
}

fn pulse(needs: usize, unread_failures: usize, running: usize, job: Option<Headline>) -> Pulse {
    Pulse {
        needs,
        unread_failures,
        running,
        job,
    }
}

#[test]
fn format_count_caps_above_99() {
    assert_eq!(format_count(0), "0");
    assert_eq!(format_count(1), "1");
    assert_eq!(format_count(99), "99");
    assert_eq!(format_count(100), "99+");
    assert_eq!(format_count(usize::MAX), "99+");
}

#[test]
fn trigger_width_idle_is_square_at_every_bump() {
    let idle = Pulse::default();
    assert_eq!(trigger_width(&idle, 800.0, 0.0), TRIGGER_H);
    assert_eq!(trigger_width(&idle, 1400.0, 0.0), TRIGGER_H);
    assert_eq!(trigger_width(&idle, 1400.0, 1.0), TRIGGER_H);
}

#[test]
fn trigger_width_working_only_and_count_scaling() {
    let (one, two, capped) = (
        pulse(0, 0, 3, None),
        pulse(0, 0, 42, None),
        pulse(0, 0, 120, None),
    );
    assert_eq!(trigger_width(&one, 1280.0, 0.0), 38.0);
    assert!(trigger_width(&two, 1280.0, 0.0) > trigger_width(&one, 1280.0, 0.0));
    assert!(trigger_width(&capped, 1280.0, 0.0) > trigger_width(&two, 1280.0, 0.0));
    assert!(trigger_width(&one, 1280.0, 1.0) > trigger_width(&one, 1280.0, 0.0));
    assert!(trigger_width(&capped, 1280.0, 1.0) > trigger_width(&capped, 1280.0, 0.0));
}

#[test]
fn trigger_width_grows_with_needs_failures_and_working() {
    let needs_only = pulse(2, 0, 0, None);
    let fail_only = pulse(0, 1, 0, None);
    let needs_working = pulse(2, 0, 3, None);
    let all_three = pulse(2, 1, 3, None);
    assert_eq!(
        trigger_width(&needs_only, 1000.0, 0.0),
        trigger_width(&fail_only, 1000.0, 0.0)
    );
    assert!(trigger_width(&needs_working, 1000.0, 0.0) > trigger_width(&needs_only, 1000.0, 0.0));
    assert!(trigger_width(&all_three, 1000.0, 0.0) > trigger_width(&needs_working, 1000.0, 0.0));
    for p in [&needs_only, &fail_only, &needs_working, &all_three] {
        assert!(trigger_width(p, 1280.0, 1.0) > trigger_width(p, 1280.0, 0.0));
    }
}

#[test]
fn trigger_width_headline_threshold_and_cap() {
    let with_job = pulse(2, 0, 1, job("Importing Codex"));
    assert!(
        trigger_width(&with_job, HEADLINE_MIN_HEADER_W, 0.0)
            > trigger_width(&with_job, HEADLINE_MIN_HEADER_W - 1.0, 0.0)
    );
    let long_a = pulse(0, 0, 1, job(&"A".repeat(40)));
    let long_b = pulse(0, 0, 1, job(&"A".repeat(200)));
    assert_eq!(
        trigger_width(&long_a, HEADLINE_MIN_HEADER_W, 0.0),
        trigger_width(&long_b, HEADLINE_MIN_HEADER_W, 0.0)
    );
    // Below 1200px a job still draws the 13px loader instead of the 7px dot.
    let job_only_narrow = trigger_width(&long_a, HEADLINE_MIN_HEADER_W - 1.0, 0.0);
    let thread_only = trigger_width(&pulse(0, 0, 1, None), HEADLINE_MIN_HEADER_W - 1.0, 0.0);
    assert_eq!(job_only_narrow - thread_only, ICON_SIZE - DOT_SIZE);
}

#[test]
fn trigger_tooltip_lists_only_nonzero_parts() {
    assert_eq!(trigger_tooltip(&Pulse::default()), "Command Center");
    assert_eq!(
        trigger_tooltip(&pulse(2, 1, 3, None)),
        "Command Center · 2 need you · 1 failed · 3 running"
    );
    assert_eq!(
        trigger_tooltip(&pulse(0, 0, 0, job("Importing Codex"))),
        "Command Center · Importing Codex"
    );
}

fn inter_regular_em(ch: char) -> Option<f32> {
    static FONT: &[u8] = include_bytes!("../../../../../../assets/fonts/Inter-Regular.ttf");
    let u16_at = |o: usize| u16::from_be_bytes([FONT[o], FONT[o + 1]]);
    let i16_at = |o: usize| i16::from_be_bytes([FONT[o], FONT[o + 1]]);
    let u32_at = |o: usize| u32::from_be_bytes([FONT[o], FONT[o + 1], FONT[o + 2], FONT[o + 3]]);
    let table = |tag: &[u8; 4]| -> usize {
        let n = usize::from(u16_at(4));
        (0..n)
            .map(|i| 12 + i * 16)
            .find(|&o| &FONT[o..o + 4] == tag)
            .map(|o| u32_at(o + 8) as usize)
            .expect("table in Inter-Regular.ttf")
    };
    let upem = f32::from(u16_at(table(b"head") + 18));
    let num_hmetrics = usize::from(u16_at(table(b"hhea") + 34));
    let cmap = table(b"cmap");
    let f4 = (0..usize::from(u16_at(cmap + 2)))
        .map(|i| cmap + 4 + i * 8)
        .find_map(|o| {
            let sub = cmap + u32_at(o + 4) as usize;
            (u16_at(sub) == 4 && matches!((u16_at(o), u16_at(o + 2)), (3, 1) | (0, 3)))
                .then_some(sub)
        })
        .expect("format 4 cmap in Inter-Regular.ttf");
    let segs = usize::from(u16_at(f4 + 6)) / 2;
    let ends = f4 + 14;
    let starts = ends + 2 * segs + 2;
    let deltas = starts + 2 * segs;
    let ranges = deltas + 2 * segs;
    let cp = u16::try_from(ch as u32).ok()?;
    let mut glyph = 0u16;
    for i in 0..segs {
        let start = u16_at(starts + 2 * i);
        let end = u16_at(ends + 2 * i);
        if (start..=end).contains(&cp) {
            let range = usize::from(u16_at(ranges + 2 * i));
            let delta = i16_at(deltas + 2 * i);
            if range == 0 {
                glyph = cp.wrapping_add_signed(delta);
            } else {
                let addr = ranges + 2 * i + range + 2 * usize::from(cp - start);
                let raw = u16_at(addr);
                if raw != 0 {
                    glyph = raw.wrapping_add_signed(delta);
                }
            }
            break;
        }
    }
    if glyph == 0 {
        return None;
    }
    let idx = usize::from(glyph).min(num_hmetrics - 1);
    let adv = f32::from(u16_at(table(b"hmtx") + 4 * idx));
    Some(adv / upem)
}

#[test]
fn headline_width_matches_shaped_text_without_truncating() {
    let samples = [
        "Importing Codex",
        "Importing Claude",
        "Importing Umcode",
        "Importing OpenCode",
        "Downloading update",
        "Downloading update 0.12.3",
        "Preparing update",
        "Installing update",
        "Installing update 0.12.3",
        "Installing update …",
        "Importing WWWMMM",
        "Importing 日本語",
        "Importing Кириллица",
        "Importing Ελληνικά",
        "Importing Türkçe",
    ];
    for bump in [0.0, theme::WIDE_TYPE_BUMP] {
        let font_size = theme::size::CHROME_SMALL + bump;
        for label in samples {
            let shaped: f32 = label
                .chars()
                .map(|ch| inter_regular_em(ch).unwrap_or(1.0) * font_size)
                .sum();
            let est = headline_width(label, bump);
            if shaped < HEADLINE_MAX_W {
                assert!(
                    est >= shaped,
                    "headline_width({label:?}, {bump}) = {est} < shaped {shaped}"
                );
            } else {
                assert_eq!(est, HEADLINE_MAX_W);
            }
            if label.is_ascii() && shaped + 2.0 < HEADLINE_MAX_W {
                assert!(
                    est - shaped <= 2.0,
                    "headline_width({label:?}, {bump}) = {est} has too much slack over shaped {shaped}"
                );
            }
        }
    }
}
