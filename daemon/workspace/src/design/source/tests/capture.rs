// SPDX-License-Identifier: AGPL-3.0-only
use std::path::Path;

use akort_design_host::{CapturedDesign, Companions, DesignHostError, capture};

use super::super::RootedFs;
use super::support::{TempDir, open, write};

const PAGE: &str = "design/pages/home.akd";

fn project(name: &str) -> TempDir {
    let root = TempDir::new(name);
    let page = "use \"tokens/base.akd\" as tok\n\
                frame \"Home\" id=\"home\" w=100 h=100 {\n  \
                image \"logo\" id=\"i0\" w=10 h=10\n}\n";
    let tokens = "tokens \"Base\" modes=[light] {\n  color bg = #ffffff\n}\n";
    write(root.path(), "design/akdesign.toml", b"name = \"demo\"\n");
    write(root.path(), PAGE, page.as_bytes());
    write(root.path(), "design/tokens/base.akd", tokens.as_bytes());
    write(root.path(), "design/assets/logo.png", b"logo");
    write(root.path(), "README.md", b"text");
    root
}

fn capture_page(fs: &RootedFs) -> Result<CapturedDesign, DesignHostError> {
    capture(fs, PAGE, Companions::default())
}

#[test]
fn an_unchanged_design_is_captured_and_verified() {
    let root = project("capture");
    let captured = capture_page(&open(root.path())).expect("capture");
    let files: Vec<_> = captured.bundle.files().keys().map(String::as_str).collect();
    assert_eq!(
        files,
        [
            "akdesign.toml",
            "assets/logo.png",
            "pages/home.akd",
            "tokens/base.akd"
        ]
    );
    captured
        .witness
        .verify(&open(root.path()))
        .expect("unchanged");
    assert_eq!(capture_page(&open(root.path())).unwrap(), captured);
    for folder in ["", "design"] {
        assert!(!root.path().join(folder).join(".akort").exists());
    }
}

#[test]
fn every_change_that_can_reach_the_design_is_reported() {
    type Change = fn(&Path);
    let changes: [(&str, Change); 4] = [
        ("design/assets/logo.png", |root| {
            write(root, "design/assets/logo.png", b"LOGO");
        }),
        ("design/tokens/base.akd", |root| {
            write(root, "design/tokens/base.akd", b"");
        }),
        ("design/assets", |root| {
            write(root, "design/assets/logo.svg", b"<svg/>");
        }),
        ("design/pages/akdesign.toml", |root| {
            write(root, "design/pages/akdesign.toml", b"name = \"near\"\n");
        }),
    ];
    for (path, change) in changes {
        let root = project("capture-change");
        let witness = capture_page(&open(root.path())).expect("capture").witness;
        change(root.path());
        let mismatch = witness.verify(&open(root.path())).expect_err(path);
        assert_eq!(mismatch.path, path, "{mismatch}");
    }
}

#[cfg(unix)]
#[test]
fn a_symlinked_use_target_is_refused_by_capture_and_verify() {
    let root = project("capture-link");
    let outside = TempDir::new("capture-link-outside");
    let witness = capture_page(&open(root.path())).expect("capture").witness;
    let target = root.path().join("design/tokens/base.akd");
    let same_bytes = outside.path().join("base.akd");
    std::fs::rename(&target, &same_bytes).expect("move target out");
    std::os::unix::fs::symlink(&same_bytes, &target).expect("link target");

    let fs = open(root.path());
    let error = capture_page(&fs).expect_err("symlinked use target");
    assert_eq!(error.code(), "PATH_OUTSIDE_ROOT", "{error}");
    let mismatch = witness.verify(&fs).expect_err("symlinked use target");
    assert_eq!(mismatch.path, "design/tokens/base.akd");
}
