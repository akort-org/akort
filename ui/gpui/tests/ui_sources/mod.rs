//! Source files of every UI crate, for tests that ban a text in all of them.

use std::path::{Path, PathBuf};

mod tokens;

use tokens::{strip_cfg_test, tokenize_rust};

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

/// The code of `root` and of each module it declares outside `#[cfg(test)]`, without comments and test-only items.
pub fn production_code(root: &Path) -> Vec<(PathBuf, String)> {
    let mut open = vec![root.to_path_buf()];
    let mut read = Vec::new();
    while let Some(path) = open.pop() {
        let source = std::fs::read_to_string(&path).expect("read module");
        let code = strip_cfg_test(&tokenize_rust(&source));
        assert!(
            !code.windows(3).any(|t| t == ["#", "[", "path"]),
            "{}: a production module with #[path] is not followed",
            path.display()
        );
        let declared = code.windows(3).filter(|t| t[0] == "mod" && t[2] == ";");
        open.extend(declared.map(|t| module_file(&path, t[1])));
        read.push((path, code.concat()));
    }
    read
}

/// The file of `mod name;` as declared in `parent`.
fn module_file(parent: &Path, name: &str) -> PathBuf {
    let dir = if parent.ends_with("mod.rs") {
        parent.with_file_name("")
    } else {
        parent.with_extension("")
    };
    let files = [
        dir.join(format!("{name}.rs")),
        dir.join(name).join("mod.rs"),
    ];
    let found = files.into_iter().find(|file| file.is_file());
    found.unwrap_or_else(|| panic!("{}: no file for `mod {name};`", parent.display()))
}
