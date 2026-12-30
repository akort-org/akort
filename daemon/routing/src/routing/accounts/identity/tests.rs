// SPDX-License-Identifier: AGPL-3.0-only

use super::UnreadLogin::{ByStoredKey, Refused};
use super::*;
use crate::routing::login_store::stage_login;
use crate::routing::login_store::test_port::{Fixture, TestPort, key, uid};

fn put_in_home(fix: &Fixture, body: &str) {
    let kept = fix.home.join("kept");
    std::fs::create_dir_all(&kept).unwrap();
    std::fs::write(kept.join("first"), body).unwrap();
}

fn keys(login: Option<LoginIdentity>) -> Vec<String> {
    let keys = login.map(|login| login.0).unwrap_or_default();
    keys.into_iter().map(|identity| identity.key).collect()
}

fn active(id: &str, stored_key: &str, home: &Path) -> ActiveAccount {
    ActiveAccount {
        account_id: id.into(),
        stored_key: stored_key.into(),
        home: home.to_path_buf(),
    }
}

fn is_conflict<T>(result: Result<T, AccountError>) -> bool {
    matches!(result, Err(AccountError::LoginConflict { provider, .. }) if provider == "two")
}

#[test]
fn a_login_that_names_two_accounts_is_refused_from_a_source_and_from_a_home() {
    let (fix, port) = (Fixture::new(), TestPort::plain());
    let source = fix.put(".two/first", "conflict");
    let source = source.parent().unwrap();
    let login = stage_login(&port, &fix.state, "two", source, Some(&fix.user), uid()).unwrap();
    assert!(is_conflict(identify(&port, &login)));

    put_in_home(&fix, "conflict");
    assert!(is_conflict(identify_home(
        &port,
        "two",
        &fix.home,
        uid(),
        ByStoredKey
    )));
}

#[test]
fn a_home_that_cannot_be_read_or_names_nobody_is_an_unknown_login() {
    let (fix, port) = (Fixture::new(), TestPort::plain());
    let read = || keys(identify_home(&port, "two", &fix.home, uid(), ByStoredKey).unwrap());
    assert!(read().is_empty(), "no login folder");
    put_in_home(&fix, "token");
    assert!(read().is_empty(), "no key");
    put_in_home(&fix, &format!("key={} key={}", key(1), key(2)));
    assert_eq!(read(), [key(1), key(2)]);
    let first = fix.home.join("kept/first");
    std::fs::remove_file(&first).unwrap();
    std::os::unix::fs::symlink(fix.put("elsewhere", "key=x"), &first).unwrap();
    assert!(read().is_empty(), "a linked login file");
}

#[test]
fn the_same_login_is_found_by_any_key_and_a_bad_home_by_its_stored_key_only() {
    let (fix, port) = (Fixture::new(), TestPort::plain());
    put_in_home(&fix, &format!("key={} key={}", key(1), key(2)));
    let login = identify_home(&port, "two", &fix.home, uid(), ByStoredKey)
        .unwrap()
        .unwrap();
    let find = |accounts| {
        find_same_login(&port, "two", &login, accounts, uid(), ByStoredKey).expect("lenient")
    };
    let missing = fix.state.join("accounts/two/missing");
    assert_eq!(
        find(vec![
            active("gone", &key(9), &missing),
            active("held", &key(9), &fix.home)
        ]),
        Some("held".into())
    );

    put_in_home(&fix, &format!("conflict key={}", key(1)));
    assert_eq!(find(vec![active("odd", &key(9), &fix.home)]), None);
    assert_eq!(
        find(vec![active("odd", &key(2), &fix.home)]),
        Some("odd".into())
    );
}

#[test]
fn a_strict_check_refuses_when_another_home_could_hold_the_login_unseen() {
    let (fix, port) = (Fixture::new(), TestPort::plain());
    put_in_home(&fix, &format!("key={}", key(1)));
    let login = identify_home(&port, "two", &fix.home, uid(), Refused)
        .unwrap()
        .unwrap();
    let find = |accounts| find_same_login(&port, "two", &login, accounts, uid(), Refused);
    let gone = || active("gone", &key(9), &fix.state.join("accounts/two/missing"));
    assert_eq!(find(vec![gone()]).unwrap(), None, "a home that is gone");

    let first = fix.home.join("kept/first");
    std::fs::remove_file(&first).unwrap();
    std::os::unix::fs::symlink(fix.put("elsewhere", "key=x"), &first).unwrap();
    assert!(identify_home(&port, "two", &fix.home, uid(), Refused).is_err());
    let unread = || active("unread", &key(9), &fix.home);
    assert!(find(vec![unread()]).is_err());
    let known = active("known", &key(1), &fix.home);
    assert_eq!(find(vec![unread(), known]).unwrap(), Some("known".into()));
}
