// SPDX-License-Identifier: AGPL-3.0-only
use std::os::unix::fs::symlink;
use std::path::Path;

use akort_design::fs::WorkspaceFs;
use akort_design::{DesignResult, JailedFs};

use super::super::{RootedFs, SourceError, Step};
use super::MAX;
use super::support::{Ran, TempDir, assert_refused, once_at, open, write};

fn hooked(root: &Path, at: Step, action: impl FnOnce() + Send + 'static) -> (RootedFs, Ran) {
    let (hook, ran) = once_at(at, action);
    let fs = RootedFs::open_with_hook(root, hook).expect("open root");
    (fs, ran)
}

#[cfg(target_os = "linux")]
pub(super) fn fifo(path: &Path) {
    use rustix::fs::{CWD, Mode, mkfifoat};

    mkfifoat(CWD, path, Mode::RWXU).expect("mkfifo");
}

/// Fails instead of hanging when `run` blocks on a FIFO.
#[cfg(target_os = "linux")]
fn with_deadline<T: Send + 'static>(run: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(run());
    });
    rx.recv_timeout(std::time::Duration::from_secs(5))
        .expect("the read blocked instead of returning")
}

#[test]
fn symlinked_roots_and_ancestors_are_refused() {
    let temp = TempDir::new("root");
    let real = TempDir::new("real");
    write(real.path(), "login.akd", b"{}");
    std::fs::create_dir(real.path().join("sub")).expect("sub dir");
    let link = temp.path().join("link");
    symlink(real.path(), &link).expect("root link");

    for root in [
        link.clone(),
        Path::new(&format!("{}/", link.display())).to_path_buf(),
        link.join("sub"),
    ] {
        let display = root.display().to_string();
        assert_refused(RootedFs::open(&root), &SourceError::Symlink, &display);
    }
    open(real.path())
        .read_bytes("login.akd", MAX)
        .expect("plain root still reads");
}

#[test]
fn a_root_replaced_during_open_is_refused() {
    type Replace = fn(&Path, &Path, &Path);
    let cases: [(&str, Replace); 4] = [
        ("another folder", |_, root, moved| {
            std::fs::rename(root, moved).expect("move root");
            std::fs::create_dir(root).expect("new root");
        }),
        ("a link to the same folder", |_, root, moved| {
            std::fs::rename(root, moved).expect("move root");
            symlink(moved, root).expect("link root");
        }),
        (
            "an ancestor linked to the same folder",
            |parent, _, moved| {
                std::fs::rename(parent, moved).expect("move ancestor");
                symlink(moved, parent).expect("link ancestor");
            },
        ),
        ("nothing", |_, root, _| {
            std::fs::remove_dir_all(root).expect("rm root");
        }),
    ];
    for (name, replace) in cases {
        let temp = TempDir::new("root-replaced");
        let parent = temp.path().join("parent");
        let root = parent.join("root");
        let moved = temp.path().join("moved");
        write(&root, "login.akd", b"{}");
        let display = root.display().to_string();
        let target = root.clone();
        let (hook, ran) = once_at(Step::RootOpened, move || {
            replace(&parent, &target, &moved);
        });
        let opened = RootedFs::open_with_hook(&root, hook);
        assert!(ran.get(), "{name}: hook must run");
        assert_refused(opened, &SourceError::RootChanged, &display);
    }
}

#[test]
fn the_root_opened_first_serves_the_whole_capture() {
    let temp = TempDir::new("root-held");
    let root = temp.path().join("root");
    write(&root, "a/login.akd", b"original");
    let fs = open(&root);
    std::fs::rename(&root, temp.path().join("moved")).expect("move root");
    write(&root, "a/login.akd", b"replacement");
    write(&root, "a/new.akd", b"replacement");
    assert_eq!(fs.read_bytes("a/login.akd", MAX).unwrap(), b"original");
    assert!(!fs.exists("a/new.akd").unwrap());
    assert_eq!(fs.list_dir("a").unwrap().len(), 1);
}

#[test]
fn a_link_anywhere_below_the_root_is_refused() {
    let root = TempDir::new("links");
    let outside = TempDir::new("links-outside");
    write(outside.path(), "secret.akd", b"secret");
    write(root.path(), "real/inside.akd", b"{}");
    symlink(outside.path(), root.path().join("escape")).expect("dir link");
    symlink(
        outside.path().join("secret.akd"),
        root.path().join("leaf.akd"),
    )
    .expect("file link");
    symlink(root.path().join("real"), root.path().join("alias")).expect("inner link");
    symlink("nowhere", root.path().join("dangling.akd")).expect("dangling link");

    let fs = open(root.path());
    for path in [
        "escape/secret.akd",
        "escape/missing.akd",
        "leaf.akd",
        "alias/inside.akd",
        "dangling.akd",
    ] {
        assert_refused(fs.read_bytes(path, MAX), &SourceError::Symlink, path);
        assert_refused(fs.stat_digest(path), &SourceError::Symlink, path);
        assert_refused(fs.open_stream(path), &SourceError::Symlink, path);
        assert_refused(fs.exists(path), &SourceError::Symlink, path);
    }
    fs.read_bytes("real/inside.akd", MAX)
        .expect("plain path still reads");
}

#[test]
fn a_folder_swapped_for_a_link_before_it_is_opened_is_refused() {
    type Operation = fn(&RootedFs) -> DesignResult<()>;
    let operations: [(&str, Operation); 3] = [
        ("a/b/login.akd", |fs| {
            fs.read_bytes("a/b/login.akd", MAX).map(drop)
        }),
        ("a/b/login.akd", |fs| fs.exists("a/b/login.akd").map(drop)),
        ("a/b", |fs| fs.list_dir("a/b").map(drop)),
    ];
    for (path, operation) in operations {
        for (swapped, at) in [("a", Step::RootOpened), ("a/b", Step::Folder(1))] {
            let root = TempDir::new("swap-dir");
            let outside = TempDir::new("swap-dir-outside");
            write(root.path(), "a/b/login.akd", b"inside");
            write(outside.path(), "login.akd", b"secret");
            write(outside.path(), "b/login.akd", b"secret");
            let dir = root.path().join(swapped);
            let target = outside.path().to_path_buf();
            let (fs, ran) = hooked(root.path(), at, move || {
                std::fs::remove_dir_all(&dir).expect("rm dir");
                symlink(&target, &dir).expect("swap dir for symlink");
            });
            let result = operation(&fs);
            assert!(ran.get(), "swap hook must run");
            assert_refused(result, &SourceError::Symlink, path);
        }
    }
}

#[test]
fn a_file_swapped_for_a_link_before_it_is_opened_is_refused() {
    let root = TempDir::new("swap-leaf");
    let outside = TempDir::new("swap-leaf-outside");
    write(root.path(), "a/login.akd", b"inside");
    write(outside.path(), "login.akd", b"secret");
    let leaf = root.path().join("a/login.akd");
    let target = outside.path().join("login.akd");
    let (fs, ran) = hooked(root.path(), Step::Folder(1), move || {
        std::fs::remove_file(&leaf).expect("rm leaf");
        symlink(&target, &leaf).expect("swap leaf for symlink");
    });
    let result = fs.read_bytes("a/login.akd", MAX);
    assert!(ran.get(), "swap hook must run");
    assert_refused(result, &SourceError::Symlink, "a/login.akd");
}

#[test]
fn an_opened_folder_stays_pinned_to_its_original_inode() {
    for path in ["a/b/login.akd", "a/login.akd"] {
        let root = TempDir::new("pinned");
        let outside = TempDir::new("pinned-outside");
        write(root.path(), path, b"original");
        write(outside.path(), "login.akd", b"secret");
        write(outside.path(), "b/login.akd", b"secret");
        let a = root.path().join("a");
        let renamed = root.path().join("a-moved");
        let target = outside.path().to_path_buf();
        let (fs, ran) = hooked(root.path(), Step::Folder(1), move || {
            std::fs::rename(&a, &renamed).expect("move opened dir");
            symlink(&target, &a).expect("swap a for symlink");
        });
        let bytes = fs.read_bytes(path, MAX).expect("read stays pinned");
        assert!(ran.get(), "swap hook must run");
        assert_eq!(bytes, b"original", "{path}");
    }
}

#[test]
fn a_file_replaced_after_it_was_opened_is_still_the_opened_one() {
    let root = TempDir::new("replaced-leaf");
    write(root.path(), "x.akd", b"original");
    let path = root.path().join("x.akd");
    let (fs, ran) = hooked(root.path(), Step::FileOpened, move || {
        std::fs::remove_file(&path).expect("rm leaf");
        std::fs::write(&path, b"replacement").expect("new leaf");
    });
    let bytes = fs.read_bytes("x.akd", MAX).expect("read the opened file");
    assert!(ran.get(), "swap hook must run");
    assert_eq!(bytes, b"original");
}

#[cfg(target_os = "linux")]
#[test]
fn a_fifo_is_refused_without_blocking() {
    let root = TempDir::new("fifo");
    fifo(&root.path().join("pipe.akd"));
    write(root.path(), "a/swapped.akd", b"{}");
    let swapped = root.path().join("a/swapped.akd");
    let (fs, ran) = hooked(root.path(), Step::Folder(1), move || {
        std::fs::remove_file(&swapped).expect("rm file");
        fifo(&swapped);
    });
    let (direct, probed, raced) = with_deadline(move || {
        (
            fs.read_bytes("pipe.akd", MAX),
            fs.exists("pipe.akd"),
            fs.read_bytes("a/swapped.akd", MAX),
        )
    });
    assert!(ran.get(), "swap hook must run");
    assert_refused(direct, &SourceError::NotFile, "pipe.akd");
    assert_refused(probed, &SourceError::Special, "pipe.akd");
    assert_refused(raced, &SourceError::NotFile, "a/swapped.akd");
}

#[cfg(target_os = "linux")]
struct RestoreMode<'a>(&'a Path, std::fs::Permissions);

#[cfg(target_os = "linux")]
impl Drop for RestoreMode<'_> {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(self.0, self.1.clone());
    }
}

#[cfg(target_os = "linux")]
fn search_only(dir: &Path) -> RestoreMode<'_> {
    use std::os::unix::fs::PermissionsExt;

    let original = std::fs::metadata(dir).expect("stat dir").permissions();
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o111)).expect("chmod 0111");
    RestoreMode(dir, original)
}

#[cfg(target_os = "linux")]
#[test]
fn search_only_folders_are_walked_and_their_links_refused() {
    if rustix::process::geteuid().is_root() {
        eprintln!("skipping: root ignores folder permissions");
        return;
    }
    let temp = TempDir::new("search-only");
    let outside = TempDir::new("search-only-outside");
    write(outside.path(), "secret.akd", b"secret");
    let ancestor = temp.path().join("0111");
    let root = ancestor.join("root");
    write(&root, "sub/login.akd", b"payload");
    symlink(outside.path().join("secret.akd"), root.join("sub/link.akd")).expect("file symlink");
    symlink(outside.path(), root.join("linkdir")).expect("dir symlink");
    symlink(outside.path(), ancestor.join("rootlink")).expect("ancestor symlink");
    let sub = root.join("sub");
    let _sub = search_only(&sub);
    let _ancestor = search_only(&ancestor);

    let fs = open(&root);
    assert_eq!(fs.read_bytes("sub/login.akd", MAX).unwrap(), b"payload");
    assert!(fs.exists("sub/login.akd").unwrap());
    for path in ["sub/link.akd", "linkdir/secret.akd"] {
        assert_refused(fs.read_bytes(path, MAX), &SourceError::Symlink, path);
    }
    let rootlink = ancestor.join("rootlink");
    let display = rootlink.display().to_string();
    assert_refused(RootedFs::open(&rootlink), &SourceError::Symlink, &display);
    let error = super::support::refusal(fs.list_dir("sub"));
    assert!(
        matches!(&error, akort_design::DesignError::Io(e)
            if e.kind() == std::io::ErrorKind::PermissionDenied),
        "an unreadable folder must not look empty: {error}"
    );
}

#[test]
fn a_plain_tree_reads_the_same_as_through_the_engine_jail() {
    let root = TempDir::new("jail");
    write(root.path(), "assets/a.png", b"a");
    write(root.path(), "assets/icons/b.png", b"b");
    let ours = open(root.path());
    let jail = JailedFs::new(root.path()).expect("jail");
    assert_eq!(ours.root_display(), jail.root_display());
    for folder in ["", "assets", "assets/icons"] {
        assert_eq!(
            ours.list_dir(folder).unwrap(),
            jail.list_dir(folder).unwrap()
        );
    }
    assert_eq!(
        ours.stat_digest("assets/a.png").unwrap(),
        jail.stat_digest("assets/a.png").unwrap()
    );
}
