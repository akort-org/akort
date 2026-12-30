// SPDX-License-Identifier: AGPL-3.0-only
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use akort_design::DesignError;
use akort_design::fs::WorkspaceFs;

use super::super::{RootedFs, SourceError, Step};
use super::support::{TempDir, assert_refused, once_at, open, refusal, write};

fn names(fs: &RootedFs, folder: &str) -> Vec<(String, bool)> {
    fs.list_dir(folder)
        .expect("list folder")
        .into_iter()
        .map(|entry| (entry.rel_path, entry.is_dir))
        .collect()
}

#[test]
fn entries_are_direct_children_with_their_kind_in_path_order() {
    let root = TempDir::new("list");
    write(root.path(), "assets/z.png", b"z");
    write(root.path(), "assets/a.png", b"a");
    write(root.path(), "assets/icons/deep/x.png", b"x");
    write(root.path(), "main.akd", b"{}");
    let fs = open(root.path());
    let top = [("assets".to_owned(), true), ("main.akd".to_owned(), false)];
    assert_eq!(names(&fs, ""), top);
    assert_eq!(names(&fs, "."), top);
    assert_eq!(
        names(&fs, "assets"),
        [
            ("assets/a.png".to_owned(), false),
            ("assets/icons".to_owned(), true),
            ("assets/z.png".to_owned(), false),
        ]
    );
    assert_eq!(
        names(&fs, "assets/icons"),
        [("assets/icons/deep".to_owned(), true)]
    );
    assert_eq!(names(&fs, "assets"), names(&fs, "assets"));
}

#[test]
fn a_listing_stops_at_its_limit_instead_of_collecting_first() {
    let root = TempDir::new("list-limit");
    for index in 0..50 {
        write(root.path(), &format!("assets/{index}.png"), b"x");
    }
    let fetched = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&fetched);
    let fs = RootedFs::open_with_hook(root.path(), move |step| {
        if step == Step::Name {
            seen.fetch_add(1, Ordering::SeqCst);
        }
    })
    .expect("open root");
    let error = refusal(fs.list_dir_with_limit("assets", 3));
    assert!(
        matches!(
            error,
            DesignError::LimitExceeded {
                limit: "MAX_PROJECT_FILES",
                actual: 4,
                max: 3
            }
        ),
        "{error}"
    );
    assert_eq!(fetched.load(Ordering::SeqCst), 4);
    assert_eq!(fs.list_dir_with_limit("assets", 50).unwrap().len(), 50);
    refusal(fs.list_dir_with_limit("assets", 49));
}

#[test]
fn an_empty_folder_fits_a_limit_of_zero() {
    let root = TempDir::new("list-empty");
    std::fs::create_dir(root.path().join("assets")).expect("mkdir");
    let fs = open(root.path());
    assert!(fs.list_dir_with_limit("assets", 0).unwrap().is_empty());
}

#[test]
fn a_limit_of_zero_tells_a_folder_from_a_file() {
    let root = TempDir::new("list-kind");
    write(root.path(), "assets/a.png", b"a");
    let fs = open(root.path());
    let folder = refusal(fs.list_dir_with_limit("assets", 0));
    assert!(matches!(folder, DesignError::LimitExceeded { .. }));
    let file = fs.list_dir_with_limit("assets/a.png", 0);
    assert_refused(file, &SourceError::NotDirectory, "assets/a.png");
    let read = fs.stat_digest_with_limit("assets", 0);
    assert_refused(read, &SourceError::NotFile, "assets");
}

#[test]
fn missing_folders_and_files_cannot_be_listed() {
    let root = TempDir::new("list-missing");
    write(root.path(), "x.akd", b"{}");
    let fs = open(root.path());
    assert_refused(fs.list_dir("assets"), &SourceError::NotFound, "assets");
    assert_refused(fs.list_dir("x.akd"), &SourceError::NotDirectory, "x.akd");
}

#[test]
fn an_entry_deleted_during_the_listing_refuses_it() {
    let root = TempDir::new("list-vanish");
    write(root.path(), "assets/a.png", b"a");
    let path = root.path().join("assets/a.png");
    let (hook, ran) = once_at(Step::Entry(1), move || {
        std::fs::remove_file(&path).expect("rm entry");
    });
    let fs = RootedFs::open_with_hook(root.path(), hook).expect("open root");
    let listed = fs.list_dir("assets");
    assert!(ran.get(), "delete hook must run");
    assert_refused(listed, &SourceError::Vanished, "assets/a.png");
}

#[cfg(unix)]
#[test]
fn a_link_in_a_folder_refuses_the_listing() {
    use std::os::unix::fs::symlink;

    let root = TempDir::new("list-link");
    let outside = TempDir::new("list-link-outside");
    write(outside.path(), "secret.png", b"secret");
    write(root.path(), "files/a.png", b"a");
    symlink(
        outside.path().join("secret.png"),
        root.path().join("files/link.png"),
    )
    .expect("file link");
    std::fs::create_dir(root.path().join("dirs")).expect("mkdir");
    symlink(outside.path(), root.path().join("dirs/link")).expect("folder link");
    std::fs::create_dir(root.path().join("dangling")).expect("mkdir");
    symlink("nowhere", root.path().join("dangling/link")).expect("dangling link");
    symlink(outside.path(), root.path().join("alias")).expect("linked folder");

    let fs = open(root.path());
    for (folder, refused) in [
        ("files", "files/link.png"),
        ("dirs", "dirs/link"),
        ("dangling", "dangling/link"),
        ("alias", "alias"),
        ("", "alias"),
    ] {
        assert_refused(fs.list_dir(folder), &SourceError::Symlink, refused);
    }
}

#[cfg(unix)]
#[test]
fn an_entry_swapped_for_a_link_during_the_listing_is_refused() {
    let root = TempDir::new("list-swap");
    write(root.path(), "assets/a.png", b"a");
    let path = root.path().join("assets/a.png");
    let (hook, ran) = once_at(Step::Entry(1), move || {
        std::fs::remove_file(&path).expect("rm entry");
        std::os::unix::fs::symlink("/etc", &path).expect("swap entry");
    });
    let fs = RootedFs::open_with_hook(root.path(), hook).expect("open root");
    let listed = fs.list_dir("assets");
    assert!(ran.get(), "swap hook must run");
    assert_refused(listed, &SourceError::Symlink, "assets/a.png");
}

#[cfg(target_os = "linux")]
#[test]
fn special_files_and_names_that_are_not_utf8_refuse_the_listing() {
    use std::os::unix::ffi::OsStrExt;

    let root = TempDir::new("list-special");
    std::fs::create_dir(root.path().join("fifo")).expect("mkdir");
    super::unix::fifo(&root.path().join("fifo/pipe"));
    std::fs::create_dir(root.path().join("bytes")).expect("mkdir");
    let name = std::ffi::OsStr::from_bytes(b"bad\xff.png");
    std::fs::write(root.path().join("bytes").join(name), b"x").expect("write");

    let fs = open(root.path());
    assert_refused(fs.list_dir("fifo"), &SourceError::Special, "fifo/pipe");
    assert_refused(
        fs.list_dir("bytes"),
        &SourceError::NameNotUtf8,
        "bytes/bad\u{fffd}.png",
    );
}
