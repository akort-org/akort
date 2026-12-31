use std::os::fd::OwnedFd;

use super::real::rmdir_if_empty;
use super::*;

fn open(dir: &std::path::Path) -> OwnedFd {
    std::fs::File::open(dir).expect("open leases").into()
}

#[test]
fn only_an_empty_scope_is_removed_and_a_missing_one_counts_as_gone() {
    let leases = std::env::temp_dir().join(format!("akort-rmdir-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(leases.join("empty")).expect("empty scope");
    std::fs::create_dir_all(leases.join("busy/inner")).expect("busy scope");
    std::fs::write(leases.join("file"), b"").expect("not a scope");
    let fd = open(&leases);

    assert_eq!(rmdir_if_empty(&fd, "empty"), Removal::Gone);
    assert!(!leases.join("empty").exists());
    assert_eq!(rmdir_if_empty(&fd, "empty"), Removal::Gone, "already gone");
    assert_eq!(rmdir_if_empty(&fd, "busy"), Removal::Busy);
    assert!(leases.join("busy/inner").is_dir(), "nothing was touched");
    assert!(matches!(rmdir_if_empty(&fd, "file"), Removal::Failed(_)));
    std::fs::remove_dir_all(&leases).expect("clean up");
}

#[test]
fn a_folder_outside_the_recorded_parent_is_foreign_and_untouched() {
    let root = std::env::temp_dir().join(format!("akort-foreign-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(root.join(LEASES_DIR).join("scope")).expect("scope");
    let parent = ScopeParent { dev: 0, ino: 0 };
    let removal = CgroupFs::new(&root).remove_if_empty(&parent, "scope");
    assert_eq!(removal, Removal::ForeignParent);
    assert!(root.join(LEASES_DIR).join("scope").is_dir());
    std::fs::remove_dir_all(&root).expect("clean up");
}

/// An authority that does not implement it never counts as empty.
#[test]
fn the_default_answer_is_failed() {
    struct Bare;
    impl ScopeFs for Bare {
        fn create(&self, _scope_id: &str) -> Result<Created, String> {
            Err("bare".to_owned())
        }
        fn remove<'a>(&'a self, _: &'a ScopeParent, _: &'a str) -> RemovalFuture<'a> {
            Box::pin(async { Removal::Gone })
        }
        fn open_procs(&self, _: &ScopeParent, _: &str) -> std::io::Result<ProcsFd> {
            Err(std::io::ErrorKind::Unsupported.into())
        }
    }
    let parent = ScopeParent { dev: 0, ino: 0 };
    assert!(matches!(
        Bare.remove_if_empty(&parent, "scope"),
        Removal::Failed(_)
    ));
}
