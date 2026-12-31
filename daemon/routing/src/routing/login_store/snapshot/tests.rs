use std::os::unix::fs::symlink;
use std::path::PathBuf;

use super::super::read_home_login;
use super::super::test_port::{Fixture, MAX, TestPort, chmod, uid};
use super::*;

/// The files of `before` on disk, then `change`; names what counts as written.
fn written(before: &[(&str, &str)], change: impl FnOnce(&PathBuf)) -> Vec<&'static str> {
    let (fix, port) = (Fixture::new(), TestPort::plain());
    let kept = fix.home.join("kept");
    std::fs::create_dir_all(&kept).unwrap();
    chmod(&kept, 0o700);
    for (name, body) in before {
        std::fs::write(kept.join(name), body).unwrap();
    }
    let seen = snapshot_home_login(&port, "two", &fix.home, uid()).unwrap();
    change(&kept);
    let login = read_home_login(&port, "two", &fix.home, uid()).unwrap();
    let written = login.unwrap().written_since(&seen);
    written.iter().map(|(name, _)| name).collect()
}

#[test]
fn only_another_file_or_other_content_counts_as_written() {
    let old = [("first", "one"), ("second", "two")];
    let put = |name: &'static str, body: &'static str| {
        move |kept: &PathBuf| std::fs::write(kept.join(name), body).unwrap()
    };
    assert!(written(&old, |_| {}).is_empty());
    assert!(
        written(&old, put("first", "one")).is_empty(),
        "same file, same bytes"
    );
    let touched = |kept: &PathBuf| {
        let file = std::fs::File::options()
            .append(true)
            .open(kept.join("first"))
            .unwrap();
        file.set_modified(std::time::UNIX_EPOCH).unwrap();
    };
    assert!(
        written(&old, touched).is_empty(),
        "a time alone is no proof"
    );
    assert_eq!(written(&old, put("first", "new")), ["first"]);
    let replaced = |kept: &PathBuf| {
        std::fs::write(kept.join("tmp"), "two").unwrap();
        std::fs::rename(kept.join("tmp"), kept.join("second")).unwrap();
    };
    assert_eq!(
        written(&old, replaced),
        ["second"],
        "same bytes in another file"
    );
    assert_eq!(written(&old[..1], put("second", "two")), ["second"]);
    assert_eq!(written(&[], put("first", "one")), ["first"]);
}

#[test]
fn what_no_login_was_readable_from_counts_as_written_once_it_is() {
    let link = |kept: &PathBuf| symlink("/etc/hostname", kept.join("first")).unwrap();
    let large = |kept: &PathBuf| std::fs::write(kept.join("first"), vec![b'x'; MAX + 1]).unwrap();
    let before: [&dyn Fn(&PathBuf); 2] = [&link, &large];
    for before in before {
        let (fix, port) = (Fixture::new(), TestPort::plain());
        let kept = fix.home.join("kept");
        std::fs::create_dir_all(&kept).unwrap();
        before(&kept);
        let seen = snapshot_home_login(&port, "two", &fix.home, uid()).unwrap();
        std::fs::remove_file(kept.join("first")).unwrap();
        std::fs::write(kept.join("first"), "one").unwrap();
        let login = read_home_login(&port, "two", &fix.home, uid()).unwrap();
        assert_eq!(login.unwrap().written_since(&seen).iter().count(), 1);
    }
}

#[test]
fn a_file_that_failed_to_read_does_not_block_a_sign_in_that_replaces_it() {
    if uid() == 0 {
        return;
    }
    let (fix, port) = (Fixture::new(), TestPort::plain());
    let kept = fix.home.join("kept");
    std::fs::create_dir_all(&kept).unwrap();
    std::fs::write(kept.join("first"), "one").unwrap();
    std::fs::write(kept.join("second"), "two").unwrap();
    chmod(&kept.join("first"), 0o000);
    let seen = snapshot_home_login(&port, "two", &fix.home, uid()).unwrap();
    assert!(
        read_home_login(&port, "two", &fix.home, uid()).is_err(),
        "still unreadable after the sign-in is a failure"
    );
    std::fs::remove_file(kept.join("first")).unwrap();
    let only_old = read_home_login(&port, "two", &fix.home, uid()).unwrap();
    assert!(
        only_old.unwrap().written_since(&seen).is_empty(),
        "the readable old file is still known"
    );
    std::fs::write(kept.join("first"), "one").unwrap();
    let login = read_home_login(&port, "two", &fix.home, uid()).unwrap();
    let written = login.unwrap().written_since(&seen);
    let names: Vec<_> = written.iter().map(|(name, _)| name).collect();
    assert_eq!(names, ["first"]);
}

#[test]
fn a_file_replaced_after_the_read_does_not_lend_its_identity() {
    let (fix, port) = (Fixture::new(), TestPort::plain());
    let kept = fix.home.join("kept");
    std::fs::create_dir_all(&kept).unwrap();
    std::fs::write(kept.join("first"), "one").unwrap();
    let seen = snapshot_home_login(&port, "two", &fix.home, uid()).unwrap();
    let read = read_home_login(&port, "two", &fix.home, uid()).unwrap();
    std::fs::write(kept.join("tmp"), "new").unwrap();
    std::fs::rename(kept.join("tmp"), kept.join("first")).unwrap();
    let read = read.unwrap();
    assert!(
        read.written_since(&seen).is_empty(),
        "what was read is the old file"
    );
    let read = read_home_login(&port, "two", &fix.home, uid()).unwrap();
    assert!(!read.unwrap().written_since(&seen).is_empty());
}
