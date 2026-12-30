use std::collections::BTreeSet;

use akort_design::error::DesignResult;
use akort_design::fs::{DirEntryMeta, FileDigest};
use akort_design::linker::sha256_hex;
use parking_lot::Mutex;

use super::*;
use crate::bundle::{MAX_BUNDLE_BYTES, MAX_BUNDLE_FILES};
use crate::error::CaptureLimit;

pub(super) const PAGE: &str = "design/pages/home.akd";

/// A workspace in memory that counts what is asked of it.
#[derive(Default)]
pub(super) struct MemFs {
    pub(super) files: Mutex<BTreeMap<String, Vec<u8>>>,
    log: Mutex<Vec<String>>,
    operations: Mutex<u64>,
    /// Every read changes the file afterwards.
    is_torn: bool,
}

impl MemFs {
    fn new<P: Into<String>, D: Into<Vec<u8>>>(files: impl IntoIterator<Item = (P, D)>) -> Self {
        let files = files.into_iter().map(|(p, d)| (p.into(), d.into()));
        Self {
            files: Mutex::new(files.collect()),
            ..Self::default()
        }
    }

    fn write(&self, path: &str, data: &[u8]) {
        self.files.lock().insert(path.to_owned(), data.to_vec());
    }

    fn remove(&self, path: &str) {
        self.files.lock().remove(path).unwrap();
    }

    fn note(&self, what: &str, path: &str) {
        *self.operations.lock() += 1;
        self.log.lock().push(format!("{what} {path}"));
    }

    fn count(&self, line: &str) -> usize {
        self.log
            .lock()
            .iter()
            .filter(|entry| *entry == line)
            .count()
    }

    fn get(&self, path: &str, limit: &'static str, max: usize) -> DesignResult<Vec<u8>> {
        let files = self.files.lock();
        let Some(data) = files.get(path) else {
            return Err(DesignError::NotFound(path.to_owned()));
        };
        if data.len() > max {
            return Err(DesignError::LimitExceeded {
                limit,
                actual: data.len() as u64,
                max: max as u64,
            });
        }
        Ok(data.clone())
    }
}

impl WorkspaceFs for MemFs {
    fn root_display(&self) -> String {
        "memory".to_owned()
    }

    fn read_bytes(&self, path: &str, max: usize) -> DesignResult<Vec<u8>> {
        self.note("read", path);
        let data = self.get(path, "read_bytes", max)?;
        if self.is_torn {
            self.write(path, &[data.as_slice(), b"\n"].concat());
        }
        Ok(data)
    }

    fn read_to_string(&self, _: &str, _: usize) -> DesignResult<String> {
        unreachable!("the recorder reads bytes")
    }

    fn exists(&self, path: &str) -> DesignResult<bool> {
        self.note("probe", path);
        let folder = format!("{path}/");
        let files = self.files.lock();
        Ok(files.contains_key(path) || files.keys().any(|file| file.starts_with(&folder)))
    }

    fn list_dir(&self, _: &str) -> DesignResult<Vec<DirEntryMeta>> {
        unreachable!("a listing without a limit")
    }

    fn list_dir_with_limit(&self, folder: &str, max: usize) -> DesignResult<Vec<DirEntryMeta>> {
        self.note("list", folder);
        let prefix = format!("{folder}/");
        let mut entries = BTreeSet::new();
        for path in self.files.lock().keys() {
            let Some(rest) = path.strip_prefix(&prefix) else {
                continue;
            };
            let (name, is_dir) = rest
                .split_once('/')
                .map_or((rest, false), |(d, _)| (d, true));
            let rel_path = format!("{prefix}{name}");
            if !entries.insert(DirEntryMeta { rel_path, is_dir }) {
                continue;
            }
            *self.operations.lock() += 1;
            if entries.len() > max {
                return Err(DesignError::LimitExceeded {
                    limit: "MAX_PROJECT_FILES",
                    actual: entries.len() as u64,
                    max: max as u64,
                });
            }
        }
        if entries.is_empty() {
            return Err(DesignError::NotFound(folder.to_owned()));
        }
        Ok(entries.into_iter().collect())
    }

    fn write_atomic(&self, _: &str, _: &[u8]) -> DesignResult<()> {
        unreachable!("a capture never writes")
    }

    fn stat_digest(&self, _: &str) -> DesignResult<FileDigest> {
        unreachable!("a digest without a limit")
    }

    fn stat_digest_with_limit(&self, path: &str, max: usize) -> DesignResult<FileDigest> {
        self.note(if max == 0 { "size" } else { "hash" }, path);
        let data = self.get(path, "MAX_PROJECT_TOTAL_BYTES", max)?;
        Ok(FileDigest {
            len: data.len() as u64,
            mtime_nanos: 0,
            sha256: sha256_hex(&data),
        })
    }
}

fn page(images: impl IntoIterator<Item = String>) -> String {
    let mut source = "frame \"Home\" id=\"home\" w=100 h=100 {\n".to_owned();
    for (index, image) in images.into_iter().enumerate() {
        source += &format!("  image \"{image}\" id=\"i{index}\" w=10 h=10\n");
    }
    source + "}\n"
}

pub(super) fn project() -> MemFs {
    let home = format!(
        "use \"tokens/base.akd\" as tok\n{}",
        page(["logo".to_owned()])
    );
    let tokens = "tokens \"Base\" modes=[light] {\n  color bg = #ffffff\n}\n";
    MemFs::new([
        ("design/akdesign.toml", "name = \"demo\"\n"),
        (PAGE, home.as_str()),
        ("design/tokens/base.akd", tokens),
        ("design/themes/dark.akd", tokens),
        ("design/assets/logo.png", "logo"),
        ("design/assets/unused.png", "unused"),
        ("design/pages/other.akd", "not even a design"),
        ("other/akdesign.toml", "name = \"other\"\n"),
        ("other/pages/home.akd", tokens),
        ("README.md", "text"),
    ])
}

pub(super) fn alone(fs: &MemFs, entry: &str) -> Result<CapturedDesign, DesignHostError> {
    capture(fs, entry, Companions::default())
}

fn theme(path: &str) -> Companions<'_> {
    Companions {
        theme: Some(path),
        compare: None,
    }
}

fn compare(path: &str) -> Companions<'_> {
    Companions {
        theme: None,
        compare: Some(path),
    }
}

fn paths(captured: &CapturedDesign) -> Vec<&str> {
    captured.bundle.files().keys().map(String::as_str).collect()
}

fn limit_of(fs: &MemFs, entry: &str) -> CaptureLimit {
    match alone(fs, entry) {
        Err(DesignHostError::Capture(limit)) => limit,
        other => panic!("{other:?}"),
    }
}

fn numbered(count: usize, name: impl Fn(usize) -> String) -> Vec<String> {
    (0..count).map(name).collect()
}

/// A single-file design that shows `images`; those in `present` exist.
fn gallery(images: &[String], present: &[String]) -> MemFs {
    let fs = MemFs::new(present.iter().map(|path| (path.clone(), "x")));
    fs.write("a.akd", page(images.iter().cloned()).as_bytes());
    fs
}

#[test]
fn a_capture_packs_the_used_files_relative_to_the_project() {
    let fs = project();
    let captured = alone(&fs, PAGE).unwrap();
    assert_eq!(captured.bundle.entry(), "pages/home.akd");
    let used = [
        "akdesign.toml",
        "assets/logo.png",
        "pages/home.akd",
        "tokens/base.akd",
    ];
    assert_eq!(paths(&captured), used);
    let witness = &captured.witness;
    let recorded: Vec<_> = witness.files.keys().cloned().collect();
    assert_eq!(recorded, used.map(|path| format!("design/{path}")));
    assert!(witness.listings.keys().eq(["design/assets"]));
    let probe = |path: &str| witness.probes.get(path).copied();
    assert_eq!(
        probe("design/pages/akdesign.toml"),
        Some(ProbedKind::Absent)
    );
    assert_eq!(probe("design/akdesign.toml"), Some(ProbedKind::File));
    assert_eq!(probe("akdesign.toml"), None);
    assert_eq!(
        probe("design/pages/home.akdesign"),
        Some(ProbedKind::Absent)
    );
    assert_eq!(probe("design/assets"), Some(ProbedKind::Dir));
    for file in witness.files.keys() {
        assert_eq!(fs.count(&format!("read {file}")), 1, "{file}");
    }
    witness.verify(&fs).unwrap();
}

#[test]
fn the_witness_ignores_unused_files_and_notices_every_used_one() {
    let fs = project();
    let witness = alone(&fs, PAGE).unwrap().witness;
    for path in [
        "README.md",
        "design/pages/other.akd",
        "design/assets/unused.png",
    ] {
        fs.write(path, b"new content");
    }
    witness.verify(&fs).unwrap();

    for path in witness.files.keys() {
        let old = fs.files.lock()[path].clone();
        let mut same_length = old.clone();
        same_length[0] ^= 1;
        for new in [same_length, [old.as_slice(), b"x"].concat(), Vec::new()] {
            fs.write(path, &new);
            assert_eq!(&witness.verify(&fs).unwrap_err().path, path);
        }
        fs.remove(path);
        witness.verify(&fs).unwrap_err();
        fs.write(path, &old);
        witness.verify(&fs).unwrap();
    }
}

#[test]
fn the_witness_notices_files_that_would_join_the_design() {
    for (new, noticed) in [
        ("design/assets/logo.webp", "design/assets"),
        ("design/pages/home.akdesign", "design/pages/home.akdesign"),
        ("design/tokens/base.akdesign", "design/tokens/base.akdesign"),
        ("design/pages/akdesign.toml", "design/pages/akdesign.toml"),
        (
            "design/preservation/fig-envelope.json",
            "design/preservation/fig-envelope.json",
        ),
    ] {
        let fs = project();
        let witness = alone(&fs, PAGE).unwrap().witness;
        fs.write(new, b"x");
        assert_eq!(witness.verify(&fs).unwrap_err().path, noticed, "{new}");
    }

    for new in [
        "x/a.akd.fig-envelope.json",
        "x/a.akdesign.fig-envelope.json",
        "x/akdesign.toml",
        "akdesign.toml",
    ] {
        let fs = MemFs::new([("x/a.akd", page([]))]);
        let captured = alone(&fs, "x/a.akd").unwrap();
        assert_eq!(paths(&captured), ["x/a.akd"]);
        fs.write(new, b"x");
        assert_eq!(captured.witness.verify(&fs).unwrap_err().path, new);
    }
}

#[test]
fn a_fig_on_its_own_is_one_file_without_probes() {
    let fs = MemFs::new([("x/shop.fig", "fig"), ("akdesign.toml", "broken")]);
    let captured = alone(&fs, "x/shop.fig").unwrap();
    assert_eq!(captured.bundle.entry(), "shop.fig");
    assert_eq!(paths(&captured), ["shop.fig"]);
    assert!(captured.witness.files.keys().eq(["x/shop.fig"]));
    assert!(captured.witness.probes.is_empty() && captured.witness.listings.is_empty());
    captured.witness.verify(&fs).unwrap();
}

#[test]
fn companions_share_the_project_root_of_the_entry() {
    let fs = project();
    fs.write("design/old.fig", b"fig");
    fs.write("design/shot.png", b"png");
    for compare in ["design/old.fig", "design/shot.png", PAGE] {
        let with = Companions {
            theme: Some("design/themes/dark.akd"),
            compare: Some(compare),
        };
        let captured = capture(&fs, PAGE, with).unwrap();
        assert_eq!(captured.theme.as_deref(), Some("themes/dark.akd"));
        assert_eq!(captured.compare.as_deref(), compare.strip_prefix("design/"));
        for path in [&captured.theme, &captured.compare].into_iter().flatten() {
            assert!(captured.bundle.files().contains_key(path), "{path}");
        }
        let twin = "design/themes/dark.akdesign";
        assert_eq!(captured.witness.probes[twin], ProbedKind::Absent);
        captured.witness.verify(&fs).unwrap();
    }
}

#[test]
fn a_companion_of_another_project_is_refused_with_both_roots() {
    let fs = project();
    fs.write("loose.akd", b"");
    fs.write("design/themes/near/akdesign.toml", b"");
    fs.write("design/themes/near/dark.akd", b"");
    for (path, root) in [
        ("other/pages/home.akd", "\"other\""),
        ("loose.akd", "\".\""),
        ("design/themes/near/dark.akd", "\"design/themes/near\""),
    ] {
        for with in [theme(path), compare(path)] {
            let error = capture(&fs, PAGE, with).unwrap_err();
            assert_eq!(error.code(), "INVALID_PARAMS");
            let text = error.to_string();
            assert!(text.contains(root) && text.contains("\"design\""), "{text}");
        }
    }
}

#[test]
fn a_theme_with_a_twin_is_refused() {
    let fs = project();
    fs.write("design/themes/dark.akdesign", b"");
    let with = theme("design/themes/dark.akd");
    let error = capture(&fs, PAGE, with).unwrap_err();
    assert_eq!(error.code(), "VALIDATION_ERROR");
    assert!(error.to_string().contains("name the same source"));
    fs.remove("design/themes/dark.akd");
    assert_eq!(capture(&fs, PAGE, with).unwrap_err().code(), "NOT_FOUND");
}

#[test]
fn bad_paths_are_refused_before_the_workspace_is_touched() {
    for (path, code) in [
        ("../a.akd", "PATH_OUTSIDE_ROOT"),
        ("/a.akd", "PATH_OUTSIDE_ROOT"),
        ("x/../a.akd", "PATH_OUTSIDE_ROOT"),
        ("a\0.akd", "PATH_OUTSIDE_ROOT"),
        ("x\\a.akd", "PATH_OUTSIDE_ROOT"),
        ("c:a.akd", "PATH_OUTSIDE_ROOT"),
        ("a.txt", "INVALID_PARAMS"),
        (".akd", "INVALID_PARAMS"),
    ] {
        let fs = project();
        assert_eq!(alone(&fs, path).unwrap_err().code(), code, "{path:?}");
        capture(&fs, PAGE, theme(path)).unwrap_err();
        capture(&fs, PAGE, compare(path)).unwrap_err();
        if path != ".akd" {
            assert_eq!(*fs.operations.lock(), 0, "{path:?}");
        }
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
fn a_file_that_changes_while_it_is_read_has_one_version_everywhere() {
    let mut fs = project();
    fs.is_torn = true;
    let captured = capture(&fs, PAGE, compare(PAGE)).unwrap();
    for (path, stamp) in &captured.witness.files {
        let data = &captured.bundle.files()[path.strip_prefix("design/").unwrap()];
        assert_eq!(stamp.sha256, sha256_hex(data), "{path}");
        assert_eq!(fs.count(&format!("read {path}")), 1, "{path}");
    }
    captured.witness.verify(&fs).unwrap_err();
}

#[test]
fn verify_hashes_last_and_stays_within_its_announced_operations() {
    let fs = project();
    let witness = alone(&fs, PAGE).unwrap().witness;
    fs.log.lock().clear();
    *fs.operations.lock() = 0;
    witness.verify(&fs).unwrap();
    assert!(*fs.operations.lock() <= witness.max_operations());
    let order = ["probe", "list", "size", "hash"];
    let steps: Vec<_> = fs
        .log
        .lock()
        .iter()
        .map(|line| {
            order
                .iter()
                .position(|step| line.starts_with(step))
                .unwrap()
        })
        .collect();
    assert!(steps.is_sorted(), "{steps:?}");

    for index in 0..100_000 {
        fs.write(&format!("design/assets/{index}"), b"");
    }
    *fs.operations.lock() = 0;
    let error = witness.verify(&fs).unwrap_err();
    assert_eq!(error.path, "design/assets");
    assert!(*fs.operations.lock() <= witness.max_operations());
}
