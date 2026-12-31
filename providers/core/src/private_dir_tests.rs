use std::os::unix::fs::{PermissionsExt, symlink};

use akort_daemon_kernel::test_support::TempDir;

use super::*;

fn private_root(label: &str) -> TempDir {
    let root = TempDir::new(label);
    chmod(&root.0, 0o700);
    root
}

fn chmod(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn mode(path: &Path) -> u32 {
    std::fs::symlink_metadata(path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777
}

fn names(dir: &Path) -> Vec<std::ffi::OsString> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect()
}

fn refused<T>(result: Result<T, PoolError>) -> bool {
    matches!(result, Err(PoolError::LaunchRefused(_)))
}

#[test]
fn a_pinned_dir_is_created_private_and_never_opened_through_a_link() {
    let root = private_root("private-dir-open");
    let missing = open_pinned_private_dir(&root.0, &["a", "b"], false).unwrap();
    assert!(missing.is_none());
    assert!(names(&root.0).is_empty());

    let created = open_pinned_private_dir(&root.0, &["a", "b"], true).unwrap();
    assert!(created.is_some());
    assert_eq!(
        (mode(&root.0.join("a")), mode(&root.0.join("a/b"))),
        (0o700, 0o700)
    );

    symlink(root.0.join("a"), root.0.join("link")).unwrap();
    for create in [false, true] {
        assert!(refused(open_pinned_private_dir(
            &root.0,
            &["link", "b"],
            create
        )));
        assert!(refused(open_pinned_private_dir(
            &root.0,
            &["a", ".."],
            create
        )));
    }
    assert!(refused(open_pinned_private_dir(
        Path::new("relative"),
        &[],
        false
    )));
}

#[test]
fn only_the_leaf_may_be_readable_and_none_may_be_writable_by_others() {
    let root = private_root("private-dir-leaf");
    open_pinned_private_dir(&root.0, &["a", "b"], true).unwrap();
    let open = |perm| open_pinned_dir_with_leaf(&root.0, &["a", "b"], false, perm);
    chmod(&root.0.join("a/b"), 0o755);
    assert!(refused(open(LeafPerm::StrictPrivate)));
    assert!(open(LeafPerm::ClosedToOthers).unwrap().is_some());
    chmod(&root.0.join("a/b"), 0o775);
    assert!(refused(open(LeafPerm::ClosedToOthers)));
    chmod(&root.0.join("a/b"), 0o700);
    chmod(&root.0.join("a"), 0o755);
    assert!(refused(open(LeafPerm::ClosedToOthers)));
}

#[test]
fn files_are_staged_published_read_and_removed_in_place() {
    let root = private_root("private-dir-files");
    let dir = open_pinned_private_dir(&root.0, &[], false)
        .unwrap()
        .unwrap();
    let dir = dir.as_fd();
    let staged = stage_private_file_at(dir, "f", b"one").unwrap();
    assert_eq!(read_private_file_at(dir, "f", 10).unwrap(), None);
    assert_eq!(list_names_at(dir).unwrap(), names(&root.0));
    staged.publish().unwrap();
    assert_eq!(
        read_private_file_at(dir, "f", 3).unwrap().as_deref(),
        Some(&b"one"[..])
    );
    assert_eq!(mode(&root.0.join("f")), 0o600);
    assert_eq!(
        read_private_file_at(dir, "f", u64::MAX).unwrap().as_deref(),
        Some(&b"one"[..]),
        "the largest bound does not overflow"
    );

    drop(stage_private_file_at(dir, "f", b"dropped").unwrap());
    assert_eq!(
        list_names_at(dir).unwrap(),
        ["f"],
        "a dropped stage is gone"
    );
    assert_eq!(
        read_private_file_at(dir, "f", 3).unwrap().as_deref(),
        Some(&b"one"[..])
    );

    write_private_file_at(dir, "f", b"two!").unwrap();
    assert!(refused(read_private_file_at(dir, "f", 3)), "over the bound");
    assert_eq!(names(&root.0), ["f"], "no temp file stays");

    std::fs::create_dir(root.0.join("folder")).unwrap();
    assert!(write_private_file_at(dir, "folder", b"x").is_err());
    assert!(refused(remove_file_at(dir, "folder")));
    std::fs::remove_dir(root.0.join("folder")).unwrap();
    assert_eq!(
        names(&root.0),
        ["f"],
        "a failed publish leaves no temp file"
    );

    remove_file_at(dir, "f").unwrap();
    remove_file_at(dir, "f").unwrap();
    assert!(names(&root.0).is_empty());
    for name in ["", ".", "..", "a/b", "a\0"] {
        assert!(refused(stage_private_file_at(dir, name, b"x")), "{name:?}");
        assert!(refused(read_private_file_at(dir, name, 1)), "{name:?}");
        assert!(refused(remove_file_at(dir, name)), "{name:?}");
    }
}

#[test]
fn a_link_or_a_file_others_can_write_is_not_read() {
    let root = private_root("private-dir-read");
    let dir = open_pinned_private_dir(&root.0, &[], false)
        .unwrap()
        .unwrap();
    let dir = dir.as_fd();
    write_private_file_at(dir, "f", b"x").unwrap();
    symlink(root.0.join("f"), root.0.join("link")).unwrap();
    assert!(refused(read_private_file_at(dir, "link", 10)));
    remove_file_at(dir, "link").unwrap();
    assert!(read_private_file_at(dir, "f", 10).unwrap().is_some());
    chmod(&root.0.join("f"), 0o602);
    assert!(refused(read_private_file_at(dir, "f", 10)));
}

#[test]
fn a_staged_file_stays_in_its_folder_when_the_path_is_swapped() {
    let root = private_root("private-dir-swap");
    let dir = open_pinned_private_dir(&root.0, &["a"], true)
        .unwrap()
        .unwrap();
    let staged = stage_private_file_at(dir.as_fd(), "f", b"x").unwrap();
    std::fs::rename(root.0.join("a"), root.0.join("moved")).unwrap();
    std::fs::create_dir(root.0.join("a")).unwrap();
    staged.publish().unwrap();
    assert_eq!(names(&root.0.join("moved")), ["f"]);
    assert!(names(&root.0.join("a")).is_empty());
}

#[test]
fn an_exact_path_admits_only_mode_0700_at_every_level() {
    let root = private_root("private-dir-exact");
    let open = || open_pinned_dir_with_leaf(&root.0, &["a", "b"], true, LeafPerm::Exact);
    assert!(open().unwrap().is_some(), "created exact");
    for level in ["", "a", "a/b"] {
        let folder = root.0.join(level);
        for other in [0o500, 0o600, 0o750, 0o1700] {
            chmod(&folder, other);
            assert!(open().is_err(), "{level:?} with {other:o}");
        }
        chmod(&folder, 0o700);
        assert!(open().unwrap().is_some());
    }
    chmod(&root.0.join("a/b"), 0o500);
    let strict = open_pinned_private_dir(&root.0, &["a", "b"], false);
    assert!(strict.unwrap().is_some(), "the strict check takes 0500");
    chmod(&root.0.join("a/b"), 0o700);
}

#[test]
fn a_tree_is_measured_and_removed_without_following_a_link() {
    let root = private_root("private-dir-tree");
    let dir = open_pinned_private_dir(&root.0, &[], false)
        .unwrap()
        .unwrap();
    let dir = dir.as_fd();
    let tree = open_pinned_private_dir(&root.0, &["tree", "inner"], true)
        .unwrap()
        .unwrap();
    std::fs::create_dir(root.0.join("outside")).unwrap();
    std::fs::write(root.0.join("outside/kept"), b"kept").unwrap();
    write_private_file_at(tree.as_fd(), "f", b"four").unwrap();
    symlink(root.0.join("outside/kept"), root.0.join("tree/inner/file")).unwrap();
    symlink(root.0.join("outside"), root.0.join("tree/inner/folder")).unwrap();
    assert_eq!(files_len_at(tree.as_fd()).unwrap(), 4);

    symlink(root.0.join("tree"), root.0.join("link")).unwrap();
    assert!(refused(remove_tree_at(dir, "link")));
    assert!(refused(open_private_dir_at(dir, "link", LeafPerm::Exact)));
    assert!(root.0.join("tree/inner/f").exists());

    remove_tree_at(dir, "tree").unwrap();
    remove_tree_at(dir, "tree").unwrap();
    assert!(!root.0.join("tree").exists());
    assert_eq!(std::fs::read(root.0.join("outside/kept")).unwrap(), b"kept");
    let missing = open_private_dir_at(dir, "tree", LeafPerm::Exact).unwrap();
    assert!(missing.is_none());
}
