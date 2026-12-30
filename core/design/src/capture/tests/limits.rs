use super::*;
use crate::bundle::{MAX_BUNDLE_BYTES, MAX_BUNDLE_FILES};
use crate::error::CaptureLimit;

fn limit_of(fs: &MemFs, entry: &str) -> CaptureLimit {
    match alone(fs, entry) {
        Err(DesignHostError::Capture(limit)) => limit,
        other => panic!("{other:?}"),
    }
}

#[test]
fn each_capture_limit_fails_by_name() {
    let missing = |images: &[String]| limit_of(&gallery(images, &[]), "a.akd").limit;
    let probes = numbered(recorder::MAX_PROBES, |i| format!("assets/{i}"));
    assert_eq!(missing(&probes), "MAX_CAPTURE_PROBES");
    let text = numbered(1_500, |i| format!("assets/{i:0200}"));
    assert_eq!(missing(&text), "MAX_CAPTURE_PATH_TEXT_BYTES");
    let long = format!("assets/{}", "a".repeat(1_024));
    assert_eq!(missing(&[long]), "MAX_CAPTURE_PATH_BYTES");
    let deep = format!("assets{}", "/a".repeat(recorder::MAX_PATH_SEGMENTS));
    assert_eq!(missing(&[deep]), "MAX_CAPTURE_PATH_SEGMENTS");

    let image = ["assets/none".to_owned()];
    let folders = numbered(recorder::MAX_FOLDERS, |i| format!("assets/{i}/x"));
    let limit = limit_of(&gallery(&image, &folders), "a.akd");
    assert_eq!(limit.limit, "MAX_CAPTURE_FOLDERS");
    assert_eq!((limit.actual, limit.max), (65, 64));

    let entries = numbered(20 * 250, |i| format!("assets/{}/{i}", i % 20));
    let limit = limit_of(&gallery(&image, &entries), "a.akd");
    assert_eq!(limit.limit, "MAX_CAPTURE_ENTRIES");
    assert_eq!((limit.actual, limit.max), (4_097, 4_096));

    let big = numbered(2, |i| format!("assets/{i}.png"));
    let fs = gallery(&big, &[]);
    for path in &big {
        fs.write(path, &vec![0; 9 * 1024 * 1024]);
    }
    let CaptureLimit { limit, max, .. } = limit_of(&fs, "a.akd");
    assert_eq!((limit, max), ("MAX_CAPTURE_BYTES", MAX_BUNDLE_BYTES as u64));
}

#[test]
fn the_file_limit_counts_the_entry_and_its_comparison_together() {
    let images = numbered(300, |i| format!("assets/{}/{i}.png", i % 2));
    let fs = gallery(&images[..150], &images);
    fs.write("b.akd", page(images[150..].iter().cloned()).as_bytes());
    let error = capture(&fs, "a.akd", compare("b.akd")).unwrap_err();
    let limit = CaptureLimit {
        limit: "MAX_CAPTURE_FILES",
        actual: MAX_BUNDLE_FILES as u64 + 1,
        max: MAX_BUNDLE_FILES as u64,
    };
    assert_eq!(error, limit.into());
    let reads = fs
        .log
        .lock()
        .iter()
        .filter(|line| line.starts_with("read "))
        .count();
    assert_eq!(reads, MAX_BUNDLE_FILES);
}

#[test]
fn a_huge_asset_folder_stops_at_the_limit() {
    let present = numbered(20_000, |i| format!("assets/{i}.png"));
    let fs = gallery(&["none".to_owned()], &present);
    assert_eq!(alone(&fs, "a.akd").unwrap_err().code(), "LIMIT_EXCEEDED");
    assert!(*fs.operations.lock() < 300);
}

#[test]
fn the_names_a_listing_returns_count_as_path_text() {
    let folder = |i: usize| format!("assets/{i}{}", "x".repeat(228));
    let present = numbered(6 * 200, |i| {
        format!("{}/{}", folder(i / 200), 100 + i % 200)
    });
    let fs = gallery(&["none".to_owned()], &present);
    let limit = limit_of(&fs, "a.akd");
    assert_eq!(limit.limit, "MAX_CAPTURE_PATH_TEXT_BYTES");
    let operations = *fs.operations.lock();
    assert!(operations < 1_150, "the last folder was listed to its end");
}

#[test]
fn the_byte_limit_is_the_size_of_the_encoded_bundle() {
    let over = CaptureLimit {
        limit: "MAX_CAPTURE_BYTES",
        actual: MAX_BUNDLE_BYTES as u64 + 1,
        max: MAX_BUNDLE_BYTES as u64,
    };
    let fs = MemFs::default();
    let encoded = |fs: &MemFs, entry: &str| alone(fs, entry).unwrap().bundle.encode().len();
    fs.write("x/a.fig", &vec![0; MAX_BUNDLE_BYTES - 1_000]);
    let rest = MAX_BUNDLE_BYTES - encoded(&fs, "x/a.fig");
    fs.write("x/a.fig", &vec![0; MAX_BUNDLE_BYTES - 1_000 + rest]);
    assert_eq!(encoded(&fs, "x/a.fig"), MAX_BUNDLE_BYTES);
    fs.write("x/a.fig", &vec![0; MAX_BUNDLE_BYTES - 999 + rest]);
    assert_eq!(limit_of(&fs, "x/a.fig"), over);

    let images = numbered(2, |i| format!("assets/{i}.png"));
    let fs = gallery(&images, &images);
    let first = 9 * 1024 * 1024;
    let second = MAX_BUNDLE_BYTES - first - 1_000;
    fs.write(&images[0], &vec![0; first]);
    fs.write(&images[1], &vec![0; second]);
    let rest = MAX_BUNDLE_BYTES - encoded(&fs, "a.akd");
    fs.write(&images[1], &vec![0; second + rest]);
    assert_eq!(encoded(&fs, "a.akd"), MAX_BUNDLE_BYTES);
    fs.write(&images[1], &vec![0; second + rest + 1]);
    assert_eq!(limit_of(&fs, "a.akd"), over);
}
