// SPDX-License-Identifier: AGPL-3.0-only
use std::path::Path;

use akort_design::fs::WorkspaceFs;
use akort_design::{DesignError, DesignResult};

use super::{RootedFs, SourceError, Step, validate_folder, validate_relative};
use support::{TempDir, assert_refused, once_at, open, refusal, write};

mod capture;
mod listing;
mod support;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

const MAX: usize = 1024;

#[test]
fn hostile_relative_paths_are_refused_by_every_operation() {
    let root = TempDir::new("hostile");
    write(root.path(), "ok.akd", b"{}");
    let fs = open(root.path());
    let too_long = format!("{}.akd", "a".repeat(2000));
    let absolute_on_windows = if cfg!(windows) {
        SourceError::Absolute
    } else {
        SourceError::BadSegment
    };
    for (relative, expected) in [
        ("/etc/passwd.akd", SourceError::Absolute),
        ("..", SourceError::Traversal),
        ("../x.akd", SourceError::Traversal),
        ("a/../ok.akd", SourceError::Traversal),
        ("a\\b.akd", SourceError::Backslash),
        ("a\0b.akd", SourceError::Nul),
        ("a//b.akd", SourceError::BadSegment),
        ("a/", SourceError::BadSegment),
        ("./ok.akd", SourceError::BadSegment),
        ("a/./ok.akd", SourceError::BadSegment),
        ("C:foo.akd", SourceError::BadSegment),
        ("c:login.akd", SourceError::BadSegment),
        ("a.akd:stream", SourceError::BadSegment),
        ("a.akd::$DATA", SourceError::BadSegment),
        ("dir:ads/login.akd", SourceError::BadSegment),
        ("a/b:c/login.akd", SourceError::BadSegment),
        (":.akd", SourceError::BadSegment),
        ("C:/login.akd", absolute_on_windows),
        (too_long.as_str(), SourceError::TooLong),
    ] {
        assert_refused(fs.read_bytes(relative, MAX), &expected, relative);
        assert_refused(fs.read_bytes_fixed_cap(relative, MAX), &expected, relative);
        assert_refused(fs.read_to_string(relative, MAX), &expected, relative);
        assert_refused(fs.stat_digest(relative), &expected, relative);
        assert_refused(fs.open_stream(relative), &expected, relative);
        assert_refused(fs.exists(relative), &expected, relative);
        assert_refused(fs.list_dir(relative), &expected, relative);
        assert!(matches!(
            refusal(fs.exists(relative)),
            DesignError::PathOutsideRoot { .. }
        ));
    }
    assert_refused(fs.read_bytes("", MAX), &SourceError::Empty, "");
    assert_refused(fs.exists(""), &SourceError::Empty, "");
    assert_refused(fs.exists("."), &SourceError::BadSegment, ".");
}

#[test]
fn clean_paths_split_into_segments_and_only_folders_may_be_the_root() {
    assert_eq!(
        validate_relative("a/b/login.akd"),
        Ok(vec!["a", "b", "login.akd"])
    );
    assert_eq!(validate_folder(""), Ok(vec![]));
    assert_eq!(validate_folder("."), Ok(vec![]));
    assert_eq!(validate_folder("a/b"), Ok(vec!["a", "b"]));
}

#[test]
fn every_read_operation_returns_the_same_bytes() {
    let root = TempDir::new("read");
    write(root.path(), "login.akd", b"top");
    write(root.path(), "a/b/login.akd", b"nested");
    write(root.path(), "empty.akd", b"");
    let fs = open(root.path());
    let fs: &dyn WorkspaceFs = &fs;
    assert_eq!(fs.root_display(), root.path().display().to_string());
    for (path, bytes) in [
        ("login.akd", b"top".as_slice()),
        ("a/b/login.akd", b"nested"),
        ("empty.akd", b""),
    ] {
        assert_eq!(fs.read_bytes(path, MAX).unwrap(), bytes);
        assert_eq!(fs.read_bytes_fixed_cap(path, MAX).unwrap(), bytes);
        assert_eq!(fs.read_to_string(path, MAX).unwrap().as_bytes(), bytes);
        let digest = fs.stat_digest(path).unwrap();
        assert_eq!(digest.len, bytes.len() as u64);
        assert_eq!(
            digest.sha256,
            hex::encode(<sha2::Sha256 as sha2::Digest>::digest(bytes))
        );
        let section = fs.open_stream(path).unwrap().expect("streams");
        assert_eq!(section.digest().unwrap(), digest);
    }
}

#[test]
fn text_that_is_not_utf8_is_an_error() {
    let root = TempDir::new("utf8");
    write(root.path(), "bad.akd", b"\xff\xfe");
    let error = refusal(open(root.path()).read_to_string("bad.akd", MAX));
    assert!(matches!(error, DesignError::Io(e) if e.kind() == std::io::ErrorKind::InvalidData));
}

#[test]
fn missing_paths_and_non_files_are_told_apart() {
    let root = TempDir::new("missing");
    std::fs::create_dir_all(root.path().join("dir.akd")).expect("mkdir");
    write(root.path(), "file/x.akd", b"{}");
    let fs = open(root.path());
    let read = |path| fs.read_bytes(path, MAX);
    assert_refused(read("nope.akd"), &SourceError::NotFound, "nope.akd");
    assert_refused(read("no/pe.akd"), &SourceError::NotFound, "no/pe.akd");
    assert_refused(read("dir.akd"), &SourceError::NotFile, "dir.akd");
    let below_a_file = "file/x.akd/y.akd";
    assert_refused(read(below_a_file), &SourceError::NotFound, below_a_file);
    assert!(matches!(
        refusal(read("nope.akd")),
        DesignError::NotFound(_)
    ));
}

#[test]
fn probes_see_files_folders_and_absence() {
    let root = TempDir::new("probe");
    write(root.path(), "a/x.akd", b"{}");
    let fs = open(root.path());
    for (path, expected) in [
        ("a", true),
        ("a/x.akd", true),
        ("b", false),
        ("b/x.akd", false),
        ("a/x.akd/y.akd", false),
    ] {
        assert_eq!(fs.exists(path).unwrap(), expected, "{path}");
    }
}

#[test]
fn size_limits_hold_at_the_exact_byte() {
    let root = TempDir::new("cap");
    write(root.path(), "big.akd", &[b' '; 100]);
    let fs = open(root.path());
    assert_eq!(fs.read_bytes("big.akd", 100).unwrap().len(), 100);
    assert_eq!(fs.stat_digest_with_limit("big.akd", 100).unwrap().len, 100);
    for cap in [100, 101, MAX] {
        let bytes = fs.read_bytes_fixed_cap("big.akd", cap).unwrap();
        assert_eq!(bytes.len(), 100);
        assert!(bytes.capacity() <= cap);
    }
    for error in [
        refusal(fs.read_bytes("big.akd", 99)),
        refusal(fs.read_bytes_fixed_cap("big.akd", 99)),
        refusal(fs.read_to_string("big.akd", 99)),
        refusal(fs.stat_digest_with_limit("big.akd", 99)),
    ] {
        assert!(
            matches!(
                error,
                DesignError::LimitExceeded {
                    actual: 100,
                    max: 99,
                    ..
                }
            ),
            "{error}"
        );
    }
}

#[test]
fn a_digest_limit_of_zero_reports_the_size_without_reading() {
    let root = TempDir::new("size-only");
    write(root.path(), "x.akd", &[b'x'; 100]);
    write(root.path(), "empty.akd", b"");
    let path = root.path().join("x.akd");
    // Any read after this change would fail with `Merge` instead.
    let (hook, ran) = once_at(Step::FileOpened, move || {
        std::fs::write(&path, b"short").expect("rewrite");
    });
    let fs = RootedFs::open_with_hook(root.path(), hook).expect("open root");
    let error = refusal(fs.stat_digest_with_limit("x.akd", 0));
    assert!(ran.get(), "rewrite hook must run");
    assert!(
        matches!(
            error,
            DesignError::LimitExceeded {
                actual: 100,
                max: 0,
                ..
            }
        ),
        "{error}"
    );
    assert_eq!(fs.stat_digest_with_limit("empty.akd", 0).unwrap().len, 0);
}

#[test]
fn a_file_that_changes_after_it_was_opened_is_refused() {
    type Operation = fn(&RootedFs) -> DesignResult<()>;
    let operations: [Operation; 2] = [
        |fs| fs.read_bytes("x.akd", MAX).map(drop),
        |fs| fs.stat_digest("x.akd").map(drop),
    ];
    for operation in operations {
        for new_len in [5_u64, 5000] {
            let root = TempDir::new("grow");
            write(root.path(), "x.akd", &[b'x'; 100]);
            let path = root.path().join("x.akd");
            let (hook, ran) = once_at(Step::FileOpened, move || {
                let file = std::fs::OpenOptions::new().write(true).open(&path);
                file.and_then(|file| file.set_len(new_len)).expect("resize");
            });
            let fs = RootedFs::open_with_hook(root.path(), hook).expect("open root");
            let error = refusal(operation(&fs));
            assert!(ran.get(), "resize hook must run");
            assert!(matches!(error, DesignError::Merge(_)), "{error}");
        }
    }
}

#[test]
fn writes_are_refused_and_leave_the_workspace_alone() {
    let root = TempDir::new("read-only");
    write(root.path(), "x.akd", b"old");
    let fs = open(root.path());
    for path in ["x.akd", "new.akd", "new/dir.akd"] {
        let error = refusal(fs.write_atomic(path, b"new"));
        assert!(matches!(error, DesignError::ReadOnlyViolation(_)));
    }
    assert_eq!(std::fs::read(root.path().join("x.akd")).unwrap(), b"old");
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
}

#[test]
fn unusable_roots_are_refused() {
    let temp = TempDir::new("roots");
    write(temp.path(), "file", b"x");
    std::fs::create_dir(temp.path().join("sub")).expect("mkdir");
    for (root, expected) in [
        (Path::new("").to_path_buf(), SourceError::Empty),
        (temp.path().join("nope"), SourceError::NotFound),
        (temp.path().join("file"), SourceError::NotDirectory),
        (temp.path().join("sub/../sub"), SourceError::Traversal),
    ] {
        let display = root.display().to_string();
        assert_refused(RootedFs::open(&root), &expected, &display);
    }
    let missing = format!("missing-{}.akd", uuid::Uuid::now_v7());
    let relative = open(Path::new("."));
    assert_refused(
        relative.read_bytes(&missing, MAX),
        &SourceError::NotFound,
        &missing,
    );
}
