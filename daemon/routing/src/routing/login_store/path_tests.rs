use std::os::unix::fs::symlink;

use super::test_port::{Fixture, TestPort, uid};
use super::tests::{SECRET, refusal, stage, write};
use super::*;

#[test]
fn login_paths_must_be_plain_and_absolute() {
    let fix = Fixture::new();
    fix.put(".two/first", "ok");
    let port = TestPort::plain();
    let login = stage(&fix, &port, ".two").unwrap();
    std::fs::create_dir(fix.home.join("sub")).unwrap();
    for (tail, reason) in [
        (Some("../"), "must not contain"),
        (None, "must be an absolute path"),
    ] {
        let dotted = |folder: &Path| match tail {
            Some(up) => folder.join(up).join(folder.file_name().unwrap()),
            None => PathBuf::from("src"),
        };
        let source = dotted(&fix.user.join(".two"));
        let home = dotted(&fix.home);
        assert!(source.is_dir() && home.is_dir());
        for user in [None, Some(fix.user.as_path())] {
            let staged = stage_login(&port, &fix.state, "two", &source, user, uid());
            assert!(refusal(staged).contains(reason));
        }
        assert!(refusal(read_home_login(&port, "two", &home, uid())).contains(reason));
        assert!(refusal(write_login(&fix.state, &home, uid(), &login)).contains(reason));
        let rule = FolderRule::OwnedByUser;
        let below = open_dir_below(&home, &["sub"], uid(), rule).unwrap_err();
        assert!(below.to_string().contains(reason), "{below}");
        let exact = CheckedDir::open_exact(&home, uid(), rule).unwrap_err();
        assert!(exact.to_string().contains(reason), "{exact}");
    }
    let empty = stage_login(&port, &fix.state, "two", Path::new(""), None, uid());
    assert!(refusal(empty).contains("must be non-empty"));
}

#[test]
fn login_folder_that_is_a_link_is_refused_however_it_is_written() {
    let fix = Fixture::new();
    fix.put(".two/first", SECRET);
    fix.put("sub/link-target/file", "x");
    let port = TestPort::plain();
    let login = stage(&fix, &port, ".two").unwrap();
    let written = write(&fix, &login).unwrap();
    assert!(
        read_home_login(&port, "two", &fix.home.join(""), uid())
            .unwrap()
            .is_some()
    );
    let home_link = fix.home.with_file_name("linked");
    symlink(&fix.home, &home_link).unwrap();
    let source_link = fix.user.join("linked");
    symlink(fix.user.join(".two"), &source_link).unwrap();
    let rule = FolderRule::OwnedByUser;
    let is_link = "must not be a symlink";
    for tail in ["", "/", "//", "/."] {
        let ending = |path: &Path| PathBuf::from(format!("{}{tail}", path.display()));
        let (source, home) = (ending(&source_link), ending(&home_link));
        for user in [None, Some(fix.user.as_path())] {
            let staged = stage_login(&port, &fix.state, "two", &source, user, uid());
            assert!(refusal(staged).contains(is_link), "stage {tail:?}");
        }
        let read = read_home_login(&port, "two", &home, uid());
        assert!(refusal(read).contains(is_link), "read {tail:?}");
        let copied = write_login(&fix.state, &home, uid(), &login);
        assert!(refusal(copied).contains("real directory"), "write {tail:?}");
        let exact = CheckedDir::open_exact(&home, uid(), rule).unwrap_err();
        assert_eq!(exact.problem, Problem::Link, "{tail:?}");

        // Only the base may be a link; a component never is, and never carries a slash.
        let base = CheckedDir::open_base(&home, uid(), rule).unwrap();
        assert_eq!(base.path(), home_link);
        assert!(
            open_dir_below(&home, &["kept"], uid(), rule)
                .unwrap()
                .is_some()
        );
        let part = format!("linked{tail}");
        let below = open_dir_below(&fix.user, &[part.as_str()], uid(), rule).unwrap_err();
        let expected = if tail.is_empty() {
            Problem::Link
        } else {
            Problem::BadName
        };
        assert_eq!(below.problem, expected, "{tail:?}");
    }
    written.rollback();
}
