use std::sync::Arc;

use super::*;

const MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];

/// Bytes zstd cannot shrink, the same on every run.
fn noise(len: usize) -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let words = std::iter::repeat_with(|| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state.to_le_bytes()
    });
    words.flatten().take(len).collect()
}

fn rows(count: usize) -> Vec<u8> {
    (0..count)
        .flat_map(|id| format!("{{\"id\":{id},\"role\":\"assistant\"}}").into_bytes())
        .collect()
}

/// The frame of `raw`, without `encode`'s limits.
fn frame(raw: &[u8]) -> Vec<u8> {
    let mut compressor = Compressor::new(LEVEL).expect("compressor");
    compressor.include_checksum(true).expect("checksum");
    compressor.compress(raw).expect("frame")
}

/// A frame of one block that repeats `x` `count` times, after a hand-written header.
fn repeated(header: &[u8], count: u32) -> Vec<u8> {
    let block = (count << 3) | 0b011;
    [&MAGIC, header, &block.to_le_bytes()[..3], b"x"].concat()
}

fn assert_raw(raw: &[u8], min: usize) {
    let stored = encode(raw, min).expect("encode");
    assert_eq!(stored.codec, RAW, "{} bytes", raw.len());
    assert!(matches!(stored.body, Cow::Borrowed(body) if std::ptr::eq(body, raw)));
}

fn assert_zstd(raw: &[u8], min: usize) {
    let stored = encode(raw, min).expect("encode");
    assert_eq!(stored.codec, ZSTD, "{} bytes", raw.len());
    assert!(stored.body.len() < raw.len());
    let back = decode(&"row", stored.codec, &stored.body).expect("decode");
    assert!(*back == *raw, "{} bytes changed", raw.len());
}

fn refused(codec: i64, stored: &[u8]) -> String {
    match decode(&"event 7", codec, stored) {
        Err(DaemonError::Corrupt(reason)) => reason,
        Err(other) => panic!("not a corrupt row: {other:?}"),
        Ok(body) => panic!("{} bytes were accepted", body.len()),
    }
}

fn assert_refused(stored: &[u8], why: &str) {
    let reason = refused(ZSTD, stored);
    assert!(reason.starts_with("event 7: codec 1: "), "{reason}");
    assert!(reason.contains(why), "{why} in {reason}");
}

#[test]
fn compressible_bodies_round_trip() {
    for count in [10, 100, 10_000] {
        assert_zstd(&rows(count), MIN_ROW_BYTES);
    }
}

#[test]
fn tiny_and_incompressible_bodies_stay_raw() {
    for raw in [&b""[..], b"{}", b"x"] {
        assert_raw(raw, 0);
        assert_raw(raw, MIN_ROW_BYTES);
    }
    assert_raw(&noise(100_000), MIN_ROW_BYTES);
}

#[test]
fn the_threshold_is_the_first_compressed_length() {
    for min in [MIN_ROW_BYTES, MIN_SNAPSHOT_BYTES] {
        let raw = vec![b'x'; min + 1];
        assert_raw(&raw[..min - 1], min);
        assert_zstd(&raw[..min], min);
        assert_zstd(&raw, min);
    }
}

#[test]
fn a_raw_body_is_borrowed_whatever_it_holds() {
    let frame = frame(&rows(100));
    for stored in [&b""[..], b"{}", &frame, &vec![0; MAX_RAW_BYTES + 1]] {
        let body = decode(&"row", RAW, stored).expect("raw");
        assert!(matches!(body, Cow::Borrowed(body) if std::ptr::eq(body, stored)));
    }
}

/// Fails when a zstd upgrade widens the window the level writes, which is what a decoder allocates.
#[test]
fn a_body_just_under_the_cap_round_trips_with_a_window_of_2_21() {
    const SINGLE_SEGMENT: u8 = 1 << 5;
    let mut raw = rows(200_000);
    assert!(raw.len() > MAX_RAW_BYTES, "{} bytes", raw.len());
    raw.truncate(MAX_RAW_BYTES - 1);
    assert_zstd(&raw, MIN_ROW_BYTES);
    let stored = encode(&raw, MIN_ROW_BYTES).expect("encode").body;
    assert_eq!(stored[4] & SINGLE_SEGMENT, 0, "the window is the body");
    assert_eq!(stored[5], (21 - 10) << 3);
}

#[test]
fn encode_never_writes_what_decode_refuses() {
    let raw = vec![0; MAX_RAW_BYTES + 1];
    assert_zstd(&raw[..MAX_RAW_BYTES], MIN_ROW_BYTES);
    assert_raw(&raw, MIN_ROW_BYTES);

    let bomb = frame(&raw);
    assert!(bomb.len() < 16 * 1024, "{} bytes", bomb.len());
    assert_refused(&bomb, "inflates past");

    let mut stored = noise(MAX_RAW_BYTES);
    assert_refused(&stored, "Unknown frame descriptor");
    stored.push(0);
    assert_refused(&stored, "stored in more than");
}

#[test]
fn a_declared_size_allocates_nothing() {
    let declared = (16_u64 << 30).to_le_bytes();
    let window_2_21 = [0b1100_0000, 11 << 3];
    let windowed = repeated(&[&window_2_21[..], &declared].concat(), 1000);
    let single_segment = repeated(&[&[0b1110_0000][..], &declared].concat(), 1000);
    for (stored, why) in [
        (windowed, "corruption"),
        (single_segment, "too much memory"),
    ] {
        assert_refused(&stored, why);
        let mut raw = Vec::new();
        inflate(&stored, &mut raw).expect_err("refused");
        assert!(raw.capacity() < 1 << 20, "{} bytes", raw.capacity());
    }
}

#[test]
fn the_window_limit_is_exact() {
    let window = |log: u8| repeated(&[0, (log - 10) << 3], 1000);
    let widest = window(22);
    let body = decode(&"row", ZSTD, &widest).expect("2^22");
    assert_eq!(*body, [b'x'; 1000]);
    assert_refused(&window(23), "too much memory");
}

#[test]
fn unknown_codecs_are_refused() {
    for codec in [2, -1, i64::MAX, i64::MIN] {
        let reason = refused(codec, b"{}");
        assert_eq!(reason, format!("event 7: codec {codec}: unknown codec"));
    }
}

#[test]
fn every_truncation_is_refused() {
    let whole = frame(&rows(100));
    for len in 0..whole.len() {
        assert_refused(&whole[..len], "");
    }
}

/// zstd ignores reserved and padding bits, so a flip is refused or harmless, never a different body.
#[test]
fn no_bit_flip_changes_a_body() {
    let raw = rows(100);
    let whole = frame(&raw);
    let mut harmless = 0;
    for bit in 0..whole.len() * 8 {
        let mut flipped = whole.clone();
        flipped[bit / 8] ^= 1 << (bit % 8);
        match decode(&"row", ZSTD, &flipped) {
            Ok(body) => {
                assert!(*body == *raw, "bit {bit} changed the body");
                harmless += 1;
            }
            Err(error) => assert!(matches!(error, DaemonError::Corrupt(_)), "{error:?}"),
        }
    }
    let flips = whole.len() * 8;
    assert!(harmless * 10 < flips, "{harmless} of {flips} went unseen");
}

#[test]
fn only_one_whole_frame_with_a_body_is_accepted() {
    let whole = frame(&rows(100));
    let skippable = [0x50, 0x2a, 0x4d, 0x18, 0, 0, 0, 0];
    assert_refused(&[&whole[..], b"xx"].concat(), "2 bytes after the frame");
    assert_refused(&[&whole[..], &whole].concat(), "bytes after the frame");
    assert_refused(&[&whole[..], &skippable].concat(), "8 bytes after");
    assert_refused(&[&skippable[..], &whole].concat(), "bytes after the frame");
    assert_refused(&skippable, "an empty frame");
    assert_refused(&frame(b""), "an empty frame");
    assert_refused(b"", "incomplete frame");
    assert_refused(b"{\"not\":\"a frame\"}", "");
}

/// What `run` logged on this thread.
pub(in crate::storage) fn logged(run: impl FnOnce()) -> String {
    // With one dispatcher alive, tracing asks only the thread that reaches a warning first, and caches its "never".
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let (mut log, writer) = std::io::pipe().expect("pipe");
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(Arc::new(writer))
        .finish();
    tracing::subscriber::with_default(subscriber, run);
    let mut text = String::new();
    log.read_to_string(&mut text).expect("log");
    text
}

#[test]
fn a_refusal_logs_one_warning_without_the_body() {
    let text = logged(|| {
        refused(ZSTD, b"hunter2");
        decode(&"row", RAW, b"hunter2").expect("raw");
    });
    assert_eq!(text.lines().count(), 1, "{text}");
    for part in [
        "WARN",
        "row=event 7",
        "codec=1",
        "stored_bytes=7",
        "reason=",
    ] {
        assert!(text.contains(part), "{part} in {text}");
    }
    assert!(!text.contains("hunter2"), "{text}");
}
