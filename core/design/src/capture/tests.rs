use std::collections::BTreeSet;

use akort_design::error::DesignResult;
use akort_design::fs::{DirEntryMeta, FileDigest};
use akort_design::linker::sha256_hex;
use parking_lot::Mutex;

use super::*;

mod companions;
mod limits;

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

#[test]
fn a_thumbnail_that_only_the_envelope_names_is_part_of_the_design() {
    let [image, thumbnail, unused] = ["a", "b", "c"].map(|hex| hex.repeat(64));
    let asset = |hash: &str| format!("design/assets/{hash}.png");
    let envelope = format!(r#"{{"image_thumbnails":{{"{image}":"{thumbnail}"}}}}"#);
    let sidecar = "design/preservation/fig-envelope.json";
    let fs = project();
    fs.write(PAGE, page([format!("assets/{image}.png")]).as_bytes());
    fs.write(sidecar, envelope.as_bytes());
    let absent = alone(&fs, PAGE).unwrap().witness;
    fs.write(&asset(&thumbnail), b"pixels");
    assert_eq!(absent.verify(&fs).unwrap_err().path, "design/assets");
    fs.write(&asset(&image), b"pixels");
    fs.write(&asset(&unused), b"pixels");

    let captured = alone(&fs, PAGE).unwrap();
    let recorded: Vec<_> = captured.witness.files.keys().cloned().collect();
    let used = [
        "design/akdesign.toml",
        &asset(&image),
        &asset(&thumbnail),
        PAGE,
        sidecar,
    ];
    assert_eq!(recorded, used);
    assert_eq!(captured.bundle.files().len(), used.len());
    captured.witness.verify(&fs).unwrap();
    fs.write(&asset(&thumbnail), b"PIXELS");
    let error = captured.witness.verify(&fs).unwrap_err();
    assert_eq!(error.path, asset(&thumbnail));
}
