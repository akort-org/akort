use super::test_port::{Fixture, MAX, TestPort, key, uid};
use super::tests::{refusal, stage, write};
use super::*;
use crate::routing::login_scan::scan_logins;
use akort_daemon_kernel::login_files::CandidateFolder;

const TWO: &[CandidateFolder] = &[CandidateFolder::Fixed(&[".two"])];

fn fixture() -> (Fixture, TestPort) {
    let port = TestPort::new(TWO.to_vec(), Vec::new(), Vec::new());
    (Fixture::new(), port)
}

/// Puts `body` into the account home the way a login lies there.
fn put_home(fix: &Fixture, body: &str) {
    let kept = fix.home.join("kept");
    std::fs::create_dir_all(&kept).unwrap();
    std::fs::write(kept.join("first"), body).unwrap();
}

fn home_login(fix: &Fixture, port: &TestPort) -> Result<Option<FoundLogin>, AccountError> {
    read_home_login(port, "two", &fix.home, uid())
}

fn seen(fix: &Fixture, port: &TestPort) -> LoginSnapshot {
    snapshot_home_login(port, "two", &fix.home, uid()).unwrap()
}

fn written(fix: &Fixture, port: &TestPort, before: &LoginSnapshot) -> usize {
    let login = home_login(fix, port).unwrap().unwrap();
    login.written_since(before).iter().count()
}

#[test]
fn t16_a_derived_login_is_scanned_imported_and_copied_in_place_of_the_files() {
    let (fix, port) = fixture();
    fix.put(".two/first", format!("key={}", key(1)));
    let derived = format!("key={}", key(2));
    port.derive(Ok((&derived, 1)));
    let scan = scan_logins(&port, Some(&fix.user), uid());
    assert_eq!(scan.issues, []);
    assert_eq!(scan.logins[0].keys[0].key, key(2));
    let login = stage(&fix, &port, ".two").unwrap();
    let _written = write(&fix, &login).unwrap();
    let copied = std::fs::read_to_string(fix.home.join("kept/first")).unwrap();
    assert_eq!(copied, derived);
}

#[test]
fn t50_a_provider_that_says_signed_out_beats_an_old_file() {
    let (fix, port) = fixture();
    fix.put(".two/first", format!("key={}", key(1)));
    put_home(&fix, "old");
    port.derive(Ok(("", 1)));
    let scan = scan_logins(&port, Some(&fix.user), uid());
    assert!(scan.logins.is_empty() && scan.issues.is_empty(), "{scan:?}");
    assert!(home_login(&fix, &port).unwrap().is_none());
    assert!(refusal(stage(&fix, &port, ".two")).contains("no usable credentials"));
}

#[test]
fn t18_a_login_the_provider_cannot_read_is_reported_everywhere() {
    let (fix, port) = fixture();
    fix.put(".two/first", "fine");
    put_home(&fix, "fine");
    port.derive(Err("its database is busy"));
    let scan = scan_logins(&port, Some(&fix.user), uid());
    assert!(scan.logins.is_empty());
    assert!(
        scan.issues[0].reason.contains("its database is busy"),
        "{scan:?}"
    );
    assert!(refusal(stage(&fix, &port, ".two")).contains("its database is busy"));
    assert!(refusal(home_login(&fix, &port)).contains("its database is busy"));
}

#[test]
fn f62_an_unreadable_old_database_does_not_block_the_sign_in_that_repairs_it() {
    let (fix, port) = fixture();
    put_home(&fix, "same key");
    port.derive(Err("its database cannot be read"));
    let before = seen(&fix, &port);
    assert!(
        refusal(home_login(&fix, &port)).contains("cannot be read"),
        "still unreadable after the sign-in is a failure"
    );
    port.derive(Ok(("same key", 1)));
    assert_eq!(
        written(&fix, &port, &before),
        1,
        "signing in with the key of the old file repairs it too"
    );
    port.derive(Ok(("", 1)));
    assert!(
        home_login(&fix, &port).unwrap().is_none(),
        "readable but signed out is no login"
    );
}

#[test]
fn f62_files_that_were_readable_beside_a_broken_database_stay_old() {
    let (fix, port) = fixture();
    put_home(&fix, "old");
    port.derive(Err("its database cannot be read"));
    let before = seen(&fix, &port);
    let plain = TestPort::new(TWO.to_vec(), Vec::new(), Vec::new());
    assert_eq!(
        written(&fix, &plain, &before),
        0,
        "removing the database alone is no sign-in"
    );
    put_home(&fix, "new");
    assert_eq!(written(&fix, &plain, &before), 1);
}

#[test]
fn t51_only_a_new_mark_counts_as_a_sign_in() {
    let (fix, port) = fixture();
    put_home(&fix, "old file");
    port.derive(Ok(("same key", 1)));
    let before = seen(&fix, &port);
    assert_eq!(written(&fix, &port, &before), 0);
    port.derive(Ok(("rotated token", 1)));
    assert_eq!(written(&fix, &port, &before), 0, "a refresh is no sign-in");
    port.derive(Ok(("same key", 2)));
    assert_eq!(written(&fix, &port, &before), 1);

    port.derive(Ok(("", 3)));
    let signed_out = seen(&fix, &port);
    port.derive(Ok(("old file", 4)));
    assert_eq!(written(&fix, &port, &signed_out), 1);
}

#[test]
fn files_that_only_moved_into_a_database_are_no_sign_in() {
    let (fix, port) = fixture();
    put_home(&fix, "old");
    let before = seen(&fix, &port);
    port.derive(Ok(("old", 1)));
    assert_eq!(written(&fix, &port, &before), 0);
    port.derive(Ok(("new", 1)));
    assert_eq!(written(&fix, &port, &before), 1);
}

#[test]
fn a_derived_login_obeys_the_limit_of_its_file() {
    let (fix, port) = fixture();
    put_home(&fix, "small");
    port.derive(Ok((&"x".repeat(MAX), 1)));
    assert!(home_login(&fix, &port).unwrap().is_some());
    port.derive(Ok((&"x".repeat(MAX + 1), 1)));
    assert!(refusal(home_login(&fix, &port)).contains("exceeds"));
}
