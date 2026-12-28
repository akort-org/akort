use std::os::unix::fs::symlink;

use super::folder::writable_by_others;
use super::test_port::{Fixture, MAX, TestPort, chmod, key, mode, snapshot, uid};
use super::*;

pub(super) const SECRET: &str = "sekret-token";

pub(super) fn stage(
    fix: &Fixture,
    port: &TestPort,
    folder: &str,
) -> Result<FoundLogin, AccountError> {
    let source = fix.user.join(folder);
    stage_login(port, &fix.state, "two", &source, Some(&fix.user), uid())
}

pub(super) fn refusal<T: std::fmt::Debug>(result: Result<T, AccountError>) -> String {
    let error = result.unwrap_err();
    let text = format!("{error} {error:?}");
    assert!(!text.contains(SECRET), "{text}");
    text
}

pub(super) fn write(fix: &Fixture, login: &FoundLogin) -> Result<WrittenLogin, AccountError> {
    write_login(&fix.state, &fix.home, uid(), login)
}

fn two_files(fix: &Fixture) -> FoundLogin {
    fix.put(".two/first", SECRET);
    fix.put(".two/second", "other");
    stage(fix, &TestPort::plain(), ".two").unwrap()
}

#[test]
fn login_copy_is_private_and_leaves_the_originals_alone() {
    let fix = Fixture::new();
    fix.put(".two/unrelated", "stays");
    two_files(&fix);
    let before = snapshot(&fix.user);
    let port = TestPort::plain();
    let login = stage(&fix, &port, ".two").unwrap();
    assert!(!format!("{login:?}").contains(SECRET));
    let _written = write(&fix, &login).unwrap();
    assert_eq!(snapshot(&fix.user), before);

    let kept = fix.home.join("kept");
    assert_eq!(mode(&kept), 0o700);
    let names: Vec<_> = snapshot(&fix.home)
        .into_iter()
        .map(|(path, ..)| path)
        .collect();
    assert_eq!(
        names,
        [
            fix.home.clone(),
            kept.clone(),
            kept.join("first"),
            kept.join("second")
        ]
    );
    for file in ["first", "second"] {
        assert_eq!(mode(&kept.join(file)), 0o600);
    }
    let read = read_home_login(&port, "two", &fix.home, uid())
        .unwrap()
        .unwrap();
    assert_eq!(read.files().get("first"), Some(SECRET.as_bytes()));
    assert_eq!(read.files().get("second"), Some(&b"other"[..]));
}

#[test]
fn login_copy_without_a_folder_goes_into_the_home_itself() {
    let fix = Fixture::new();
    fix.put(".two/second", "alone");
    let mut port = TestPort::plain();
    port.layout.folder = &[];
    let login = stage(&fix, &port, ".two").unwrap();
    let written = write(&fix, &login).unwrap();
    assert_eq!(mode(&fix.home.join("second")), 0o600);
    assert!(!fix.home.join("first").exists());
    written.rollback();
    assert_eq!(std::fs::read_dir(&fix.home).unwrap().count(), 0);
}

#[test]
fn login_source_is_refused_through_a_link_at_every_level() {
    let fix = Fixture::new();
    fix.put("real/b/c/first", SECRET);
    let port = TestPort::plain();
    assert!(stage(&fix, &port, "real/b/c").is_ok());

    symlink(fix.user.join("real"), fix.user.join("top")).unwrap();
    symlink(fix.user.join("real/b"), fix.user.join("real/mid")).unwrap();
    symlink(fix.user.join("real/b/c"), fix.user.join("real/b/last")).unwrap();
    for (folder, link) in [
        ("top/b/c", "top"),
        ("real/mid/c", "mid"),
        ("real/b/last", "last"),
        ("real/b/last/", "last"),
    ] {
        let text = refusal(stage(&fix, &port, folder));
        assert!(
            text.contains(&format!("{link} must not be a symlink")),
            "{text}"
        );
    }
    std::fs::create_dir(fix.user.join("linked")).unwrap();
    symlink(
        fix.user.join("real/b/c/first"),
        fix.user.join("linked/first"),
    )
    .unwrap();
    let text = refusal(stage(&fix, &port, "linked"));
    assert!(text.contains("first must not be a symlink"), "{text}");
}

#[test]
fn login_source_below_a_linked_home_is_accepted_under_both_names() {
    let fix = Fixture::new();
    fix.put(".two/first", "ok");
    let linked = fix.user.with_file_name("linked-user");
    symlink(&fix.user, &linked).unwrap();
    let port = TestPort::plain();
    for source in [linked.join(".two"), fix.user.join(".two")] {
        stage_login(&port, &fix.state, "two", &source, Some(&linked), uid()).unwrap();
    }
    fix.put("real/x/first", "ok");
    symlink(fix.user.join("real"), fix.user.join("mid")).unwrap();
    let source = fix.user.join("mid/x");
    let text = refusal(stage_login(
        &port,
        &fix.state,
        "two",
        &source,
        Some(&linked),
        uid(),
    ));
    assert!(text.contains("mid must not be a symlink"), "{text}");
}

#[test]
fn login_source_outside_the_home_checks_its_last_folder() {
    let fix = Fixture::new();
    let outside = fix.user.with_file_name("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("first"), "ok").unwrap();
    let link = fix.user.with_file_name("outside-link");
    symlink(&outside, &link).unwrap();
    let port = TestPort::plain();
    for home in [None, Some(fix.user.as_path())] {
        let from = |source: &Path| stage_login(&port, &fix.state, "two", source, home, uid());
        assert!(from(&outside).is_ok());
        assert!(refusal(from(&link)).contains("must not be a symlink"));
        assert!(refusal(from(&link.join(""))).contains("must not be a symlink"));
    }
}

#[test]
fn login_files_of_the_wrong_kind_size_or_owner_are_refused() {
    let fix = Fixture::new();
    let port = TestPort::plain();
    let file = fix.put(".two/first", vec![b'x'; MAX]);
    assert!(stage(&fix, &port, ".two").is_ok(), "exactly the limit");
    std::fs::write(&file, vec![b'x'; MAX + 1]).unwrap();
    let text = refusal(stage(&fix, &port, ".two"));
    assert!(text.contains("first exceeds 1024 bytes"), "{text}");

    std::fs::remove_file(&file).unwrap();
    rustix::fs::mknodat(
        rustix::fs::CWD,
        &file,
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::RUSR,
        0,
    )
    .unwrap();
    let text = refusal(stage(&fix, &port, ".two"));
    assert!(text.contains("first must be a regular file"), "{text}");

    std::fs::remove_file(&file).unwrap();
    let text = refusal(stage(&fix, &port, ".two"));
    assert!(text.contains("no usable credentials"), "{text}");
    std::fs::write(&file, format!("bad {SECRET}")).unwrap();
    let text = refusal(stage(&fix, &port, ".two"));
    assert!(text.contains("no usable token"), "{text}");

    std::fs::write(&file, SECRET).unwrap();
    let source = fix.user.join(".two");
    for home in [None, Some(fix.user.as_path())] {
        let other = uid() + 1;
        let text = refusal(stage_login(&port, &fix.state, "two", &source, home, other));
        assert!(text.contains("belongs to another user"), "{text}");
    }
    let held = stage_login(&port, &fix.state, "held", &source, Some(&fix.user), uid());
    assert!(refusal(held).contains("does not yet support"));
}

#[test]
fn login_source_never_overlaps_the_state_dir() {
    let fix = Fixture::new();
    let root = fix.state.parent().unwrap().to_path_buf();
    let port = TestPort::plain();
    std::fs::write(fix.home.join("first"), "ok").unwrap();
    symlink(&fix.state, root.join("alias")).unwrap();
    for source in [
        fix.home.clone(),
        fix.state.clone(),
        root.clone(),
        root.join("alias/accounts/two/one"),
    ] {
        let staged = stage_login(&port, &fix.state, "two", &source, Some(&fix.user), uid());
        assert!(refusal(staged).contains("disjoint"), "{source:?}");
    }
}

#[test]
fn login_source_is_accepted_without_an_existing_home_only() {
    let fix = Fixture::new();
    let outside = fix.user.with_file_name("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("first"), "ok").unwrap();
    let port = TestPort::plain();
    let from = |source: &Path, home: &Path| {
        stage_login(&port, &fix.state, "two", source, Some(home), uid())
    };
    let missing = fix.user.join("missing");
    assert!(from(&outside, &missing).is_ok());
    let link = fix.user.with_file_name("outside-link");
    symlink(&outside, &link).unwrap();
    for source in [link.clone(), link.join("")] {
        assert!(refusal(from(&source, &missing)).contains("must not be a symlink"));
    }
    let round = fix.user.join("loop");
    symlink(&round, &round).unwrap();
    let under_file = outside.join("first/home");
    for home in [&round, &under_file] {
        assert!(refusal(from(&outside, home)).contains("home folder does not resolve"));
    }
}

#[test]
fn login_children_of_an_unknown_type_are_examined() {
    use rustix::fs::FileType;
    let fix = Fixture::new();
    fix.put("folder/file", "x");
    fix.put("file", "x");
    symlink(fix.user.join("file"), fix.user.join("link")).unwrap();
    let dir = CheckedDir::open_base(&fix.user, uid(), FolderRule::OwnedByUser).unwrap();
    let unknown = |name| dir.may_be_folder(name, FileType::Unknown);
    assert!(unknown(c"folder") && unknown(c"link") && unknown(c"missing"));
    assert!(!unknown(c"file"));
    assert_eq!(dir.children(9).unwrap().names, ["folder", "link"]);
}

#[test]
fn login_write_that_fails_on_the_first_file_removes_its_folder() {
    let fix = Fixture::new();
    let mut login = two_files(&fix);
    let too_long: &'static str = "x".repeat(250).leak();
    for (name, reason) in [("no/such", "not a single file"), (too_long, "cannot stage")] {
        login.files = LoginFiles::new(vec![(name, b"x".to_vec().into())]);
        assert!(refusal(write(&fix, &login)).contains(reason));
        assert_eq!(std::fs::read_dir(&fix.home).unwrap().count(), 0);
    }
}

#[test]
fn login_write_that_fails_on_the_second_file_removes_the_first() {
    let fix = Fixture::new();
    let mut login = two_files(&fix);
    // Its temp name is longer than a file name may be, so only the write itself fails.
    let long: &'static str = "x".repeat(250).leak();
    let secret = || SECRET.as_bytes().to_vec().into();
    login.files = LoginFiles::new(vec![("first", secret()), (long, secret())]);
    assert!(refusal(write(&fix, &login)).contains("cannot stage"));
    assert_eq!(std::fs::read_dir(&fix.home).unwrap().count(), 0);

    let kept = fix.home.join("kept");
    std::fs::create_dir(&kept).unwrap();
    chmod(&kept, 0o700);
    std::fs::write(kept.join("mine"), "stays").unwrap();
    refusal(write(&fix, &login));
    let left: Vec<_> = std::fs::read_dir(&kept)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(left, ["mine"]);
}

#[test]
fn login_write_never_replaces_a_file_or_uses_an_open_or_linked_folder() {
    let fix = Fixture::new();
    let login = two_files(&fix);
    let kept = fix.home.join("kept");
    std::fs::create_dir(&kept).unwrap();
    chmod(&kept, 0o700);
    std::fs::write(kept.join("second"), "old").unwrap();
    let before = snapshot(&fix.home);
    assert!(refusal(write(&fix, &login)).contains("already contains credentials"));
    assert_eq!(snapshot(&fix.home), before);
    std::fs::remove_file(kept.join("second")).unwrap();

    chmod(&kept, 0o750);
    assert!(refusal(write(&fix, &login)).contains("must be private"));
    assert_eq!(mode(&kept), 0o750);
    std::fs::remove_dir(&kept).unwrap();

    let elsewhere = fix.put("elsewhere/file", "x");
    symlink(elsewhere.parent().unwrap(), &kept).unwrap();
    assert!(refusal(write(&fix, &login)).contains("must not be a symlink"));
    assert!(kept.is_symlink());
    std::fs::remove_file(&kept).unwrap();

    chmod(&fix.home, 0o755);
    assert!(refusal(write(&fix, &login)).contains("0700"));
    chmod(&fix.home, 0o700);
    let outside = write_login(&fix.state, &fix.user, uid(), &login);
    refusal(outside);
    let _written = write(&fix, &login).unwrap();
    assert!(refusal(write(&fix, &login)).contains("already contains credentials"));
}

#[test]
fn login_rollback_removes_only_what_the_call_created() {
    let fix = Fixture::new();
    let login = two_files(&fix);
    let kept = fix.home.join("kept");
    write(&fix, &login).unwrap().rollback();
    assert!(!kept.exists());
    assert!(fix.home.exists());

    std::fs::create_dir(&kept).unwrap();
    chmod(&kept, 0o700);
    write(&fix, &login).unwrap().rollback();
    assert_eq!(std::fs::read_dir(&kept).unwrap().count(), 0);
    std::fs::remove_dir(&kept).unwrap();

    let written = write(&fix, &login).unwrap();
    std::fs::write(kept.join("replacement"), "newer").unwrap();
    std::fs::rename(kept.join("replacement"), kept.join("first")).unwrap();
    written.rollback();
    assert_eq!(std::fs::read(kept.join("first")).unwrap(), b"newer");
    assert!(!kept.join("second").exists());
}

#[test]
fn login_home_without_its_folder_or_files_holds_no_login() {
    let fix = Fixture::new();
    let port = TestPort::plain();
    let read = || read_home_login(&port, "two", &fix.home, uid());
    // The files of a home lie below the layout folder, unlike those of a source.
    std::fs::write(fix.home.join("first"), "stray").unwrap();
    assert!(read().unwrap().is_none());
    let kept = fix.home.join("kept");
    std::fs::create_dir(&kept).unwrap();
    assert!(read().unwrap().is_none());
    std::fs::write(kept.join("second"), "ok").unwrap();
    assert!(read().unwrap().is_some());
    std::fs::rename(&kept, fix.home.join("moved")).unwrap();
    symlink(fix.home.join("moved"), &kept).unwrap();
    assert!(refusal(read()).contains("kept must not be a symlink"));
    let missing = fix.home.join("missing");
    assert!(read_home_login(&port, "two", &missing, uid()).is_err());
}

#[test]
fn login_side_file_is_read_beside_a_folder_of_that_name_only() {
    let fix = Fixture::new();
    let port = TestPort::new(Vec::new(), vec![TestPort::beside()], Vec::new());
    let keys = |folder| {
        let found = stage(&fix, &port, folder).unwrap().identify(&port);
        found.map(|keys| keys.into_iter().map(|id| id.key).collect::<Vec<_>>())
    };
    fix.put(".two/first", format!("key={}", key(1)));
    fix.put("copy/first", format!("key={}", key(1)));
    assert_eq!(keys(".two").unwrap(), [key(1)]);
    let side = fix.put(".two.side", format!("key={}", key(2)));
    assert_eq!(keys(".two").unwrap(), [key(2), key(1)]);
    assert_eq!(keys("copy").unwrap(), [key(1)]);
    std::fs::write(&side, "conflict").unwrap();
    assert!(keys(".two").is_err());
    std::fs::remove_file(&side).unwrap();
    symlink(fix.user.join(".two/first"), &side).unwrap();
    assert_eq!(keys(".two").unwrap(), [key(1)]);
}

#[test]
fn login_folder_rule_decides_who_else_may_write() {
    let fix = Fixture::new();
    std::fs::create_dir_all(fix.user.join("a/b")).unwrap();
    chmod(&fix.user, 0o700);
    chmod(&fix.user.join("a"), 0o755);
    let open = |parts: &[&str], rule| open_dir_below(&fix.user, parts, uid(), rule);
    let strict = FolderRule::ClosedToOthers;
    assert!(open(&["a", "b"], strict).unwrap().is_some());
    assert!(open(&["a", "none", "b"], strict).unwrap().is_none());
    chmod(&fix.user.join("a"), 0o757);
    let refused = open(&["a", "b"], strict).unwrap_err();
    assert_eq!(refused, Refused::new("a", Problem::WritableByOthers));
    assert!(
        open(&["a", "b"], FolderRule::OwnedByUser)
            .unwrap()
            .is_some()
    );
    for bad in ["..", ".", "", "a/b", "/"] {
        let refused = open(&[bad], strict).unwrap_err();
        assert_eq!(refused.problem, Problem::BadName, "{bad}");
    }

    let (own, primary, other) = (1000, 1000, 100);
    assert!(!writable_by_others(0o775, primary, own, primary));
    assert!(writable_by_others(0o777, primary, own, primary));
    assert!(writable_by_others(0o775, other, own, primary));
    assert!(writable_by_others(0o775, other, own, other));
    assert!(writable_by_others(0o775, own, own, other));
    assert!(!writable_by_others(0o755, other, own, primary));
}

fn nested_port() -> TestPort {
    let mut port = TestPort::plain();
    port.layout.folder = &[".xdg", "data", "opencode"];
    port
}

#[test]
fn nested_login_folder_roundtrips_read_and_snapshot() {
    let fix = Fixture::new();
    fix.put(".src/first", SECRET);
    fix.put(".src/second", "other");
    let port = nested_port();
    let login = stage(&fix, &port, ".src").unwrap();
    let _written = write(&fix, &login).unwrap();

    let xdg = fix.home.join(".xdg");
    let data = xdg.join("data");
    let opencode = data.join("opencode");
    for dir in [&xdg, &data, &opencode] {
        assert_eq!(mode(dir), 0o700, "{}", dir.display());
    }
    for file in ["first", "second"] {
        assert_eq!(mode(&opencode.join(file)), 0o600);
    }

    let read = read_home_login(&port, "two", &fix.home, uid())
        .unwrap()
        .unwrap();
    assert_eq!(read.files().get("first"), Some(SECRET.as_bytes()));
    assert_eq!(read.files().get("second"), Some(&b"other"[..]));

    let seen = snapshot_home_login(&port, "two", &fix.home, uid()).unwrap();
    assert!(read.written_since(&seen).is_empty());
    std::fs::write(opencode.join("first"), "rotated").unwrap();
    let after = read_home_login(&port, "two", &fix.home, uid())
        .unwrap()
        .unwrap();
    let changed: Vec<_> = after
        .written_since(&seen)
        .iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(changed, ["first"]);
}

#[test]
fn nested_login_folder_rollback_cleans_only_newly_created_dirs() {
    let fix = Fixture::new();
    fix.put(".src/first", SECRET);
    fix.put(".src/second", "other");
    let port = nested_port();
    let login = stage(&fix, &port, ".src").unwrap();

    write(&fix, &login).unwrap().rollback();
    assert_eq!(std::fs::read_dir(&fix.home).unwrap().count(), 0);

    let mut failing = stage(&fix, &port, ".src").unwrap();
    let long: &'static str = "x".repeat(250).leak();
    failing.files = LoginFiles::new(vec![
        ("first", SECRET.as_bytes().to_vec().into()),
        (long, SECRET.as_bytes().to_vec().into()),
    ]);
    assert!(refusal(write(&fix, &failing)).contains("cannot stage"));
    assert_eq!(std::fs::read_dir(&fix.home).unwrap().count(), 0);

    let xdg = fix.home.join(".xdg");
    std::fs::create_dir(&xdg).unwrap();
    chmod(&xdg, 0o700);
    write(&fix, &login).unwrap().rollback();
    assert!(xdg.is_dir());
    assert_eq!(std::fs::read_dir(&xdg).unwrap().count(), 0);
    assert!(!xdg.join("data").exists());
    assert!(!xdg.join("data/opencode").exists());

    let written = write(&fix, &login).unwrap();
    let opencode = xdg.join("data/opencode");
    std::fs::rename(&opencode, xdg.join("data/moved")).unwrap();
    std::fs::create_dir(&opencode).unwrap();
    written.rollback();
    assert!(opencode.is_dir());
    assert!(xdg.join("data").is_dir());
}

#[test]
fn nested_login_folder_refuses_open_or_linked_intermediate_dir() {
    let fix = Fixture::new();
    fix.put(".src/first", SECRET);
    let port = nested_port();
    let login = stage(&fix, &port, ".src").unwrap();

    let xdg = fix.home.join(".xdg");
    let data = xdg.join("data");
    std::fs::create_dir_all(&data).unwrap();
    chmod(&xdg, 0o700);
    chmod(&data, 0o755);
    assert!(refusal(write(&fix, &login)).contains("data must be private"));
    assert_eq!(mode(&data), 0o755);
    assert!(!data.join("opencode").exists());

    std::fs::remove_dir(&data).unwrap();
    let elsewhere = fix.put("elsewhere/file", "x");
    symlink(elsewhere.parent().unwrap(), &data).unwrap();
    assert!(refusal(write(&fix, &login)).contains("data must not be a symlink"));
    assert!(data.is_symlink());
}

#[test]
fn rollback_verifies_created_folder_identity_and_leaves_swapped_or_unverified_dirs() {
    let fix = Fixture::new();
    fix.put(".src/first", SECRET);
    fix.put(".src/second", "other");
    let port = nested_port();
    let login = stage(&fix, &port, ".src").unwrap();

    write(&fix, &login).unwrap().rollback();
    assert_eq!(std::fs::read_dir(&fix.home).unwrap().count(), 0);

    let written = write(&fix, &login).unwrap();
    let xdg = fix.home.join(".xdg");
    let data = xdg.join("data");
    let opencode = data.join("opencode");
    let moved_aside = fix.user.join("moved-opencode");
    std::fs::rename(&opencode, &moved_aside).unwrap();
    std::fs::create_dir(&opencode).unwrap();
    chmod(&opencode, 0o700);
    written.rollback();
    assert!(opencode.is_dir(), "replaced directory must not be unlinked");
    assert!(data.is_dir());
    assert!(xdg.is_dir());

    std::fs::remove_dir_all(&xdg).unwrap();
    let unverified = fix.home.join("unverified");
    std::fs::create_dir(&unverified).unwrap();
    let home = CheckedDir::open_exact(&fix.home, uid(), FolderRule::OwnedByUser).unwrap();
    WrittenLogin::with_unverified_created_folder(home, "unverified").rollback();
    assert!(
        unverified.is_dir(),
        "unverified directory without EntryId must not be unlinked"
    );
}
