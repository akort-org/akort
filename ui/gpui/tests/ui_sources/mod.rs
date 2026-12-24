//! Source files of every UI crate, for tests that ban a text in all of them.

use std::path::{Path, PathBuf};

/// Folders of `ui/` whose crate holds more than its `lib.rs`; each crate cut from this one adds its own.
const CRATES_WITH_CODE: [&str; 10] = [
    "chat",
    "design",
    "docs",
    "gpui",
    "kit",
    "onboarding",
    "plan",
    "session",
    "settings",
    "work",
];

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read source dir") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            out.push(path);
        }
    }
}

/// Reads every `ui/*/src`, and fails when the crates found there are not the expected ones.
pub fn ui_sources() -> Vec<PathBuf> {
    let ui = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    let mut with_code = Vec::new();
    for entry in std::fs::read_dir(&ui).expect("read ui folder") {
        let entry = entry.expect("dir entry");
        let src = entry.path().join("src");
        if !src.is_dir() {
            continue;
        }
        let before = files.len();
        collect_rs_files(&src, &mut files);
        if files[before..]
            .iter()
            .any(|file| *file != src.join("lib.rs"))
        {
            with_code.push(entry.file_name().into_string().expect("folder name"));
        }
    }
    with_code.sort();
    assert_eq!(with_code, CRATES_WITH_CODE, "UI crates that hold code");
    files
}
