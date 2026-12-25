use super::super::model::tests::{found_two, login};
use super::*;

fn at(provider: &str, folder: &str, key: &str) -> DetectedLogin {
    DetectedLogin {
        folder: folder.to_owned(),
        ..login(provider, key)
    }
}

fn ids(found: &[FoundLogin]) -> Vec<&str> {
    found.iter().map(|row| row.row_id.as_str()).collect()
}

#[test]
fn a_new_search_keeps_what_was_chosen_for_logins_still_there() {
    let mut found = found_two();
    found[0].ticked = false;
    found[0].name = AccountName::new("claude", "Work");
    found[0].keeps_name = true;
    let codex = found[1].clone();
    let logins = vec![login("claude", "claude-acct:1")];
    let gone = merge_logins(&mut found, logins);
    assert_eq!(gone, ["found-codex"]);
    assert!(!found[0].ticked && found[0].name.text == "Work");

    let gone = merge_logins(
        &mut found,
        vec![login("claude", "claude-acct:other"), codex.login.clone()],
    );
    assert_eq!(
        gone,
        ["found-claude"],
        "another person's login is a new row"
    );
    assert!(found[0].ticked && found[0].name.text == "Personal");
    assert_eq!(found[1], codex);

    found[0].login = login("claude", "claude-token:1");
    found[0].ticked = false;
    let refreshed = vec![login("claude", "claude-token:2")];
    merge_logins(&mut found, refreshed);
    assert!(!found[0].ticked, "a refreshed token is the same login");
}

#[test]
fn a_second_profile_joins_without_touching_the_first() {
    let mut found = Vec::new();
    merge_logins(&mut found, vec![at("claude", "/a", "claude-acct:1")]);
    found[0].ticked = false;
    found[0].name = AccountName::new("claude", "Work");
    found[0].draft = Some(AccountName::new("claude", "Work 2"));
    let first = found[0].clone();

    let both = vec![
        at("claude", "/b", "claude-acct:2"),
        at("claude", "/a", "claude-acct:1"),
    ];
    assert!(merge_logins(&mut found, both.clone()).is_empty());
    let second = path_row_id("claude", "/b", 0);
    assert_eq!(second.len(), "found-claude-".len() + 8);
    assert_eq!(ids(&found), ["found-claude", &second]);
    assert_eq!(found[0], first, "tick, name and open name stay");

    found[1].ticked = false;
    merge_logins(&mut found, both);
    assert_eq!(ids(&found), ["found-claude", &second]);
    assert!(!found[1].ticked);

    let gone = merge_logins(&mut found, vec![at("claude", "/b", "claude-acct:2")]);
    assert_eq!(gone, ["found-claude"]);
    assert_eq!(ids(&found), [&second], "the other keeps its own id");
}

#[test]
fn a_login_that_moved_is_known_by_its_key() {
    let mut found = Vec::new();
    let logins = vec![
        at("claude", "/a", "claude-acct:1"),
        at("claude", "/b", "claude-acct:2"),
    ];
    merge_logins(&mut found, logins);
    let second = path_row_id("claude", "/b", 0);
    found[1].ticked = false;
    let moved = vec![
        at("claude", "/a", "claude-acct:1"),
        at("claude", "/c", "claude-acct:2"),
        at("claude", "/b", "claude-acct:3"),
    ];
    assert!(merge_logins(&mut found, moved).is_empty());
    let third = path_row_id("claude", "/b", 1);
    assert_eq!(ids(&found), ["found-claude", &second, &third]);
    assert_eq!(found[1].login.folder, "/c");
    assert!(!found[1].ticked && found[2].ticked);
}

#[test]
fn a_key_never_joins_two_providers() {
    let mut found = Vec::new();
    merge_logins(&mut found, vec![at("claude", "/a", "same")]);
    let gone = merge_logins(&mut found, vec![at("codex", "/a", "same")]);
    assert_eq!(gone, ["found-claude"]);
    assert_eq!(ids(&found), ["found-codex"]);
}

#[test]
fn the_hosts_keys_keep_their_order_and_an_unknown_strength_does_not_last() {
    let key = |key: &str, strength| v1::DetectedLoginKey {
        key: key.to_owned(),
        strength,
    };
    let wire = v1::DetectedLogin {
        provider_key: "local-v1".to_owned(),
        source_path: "/a".to_owned(),
        keys: vec![
            key("a", Some(v1::LoginKeyStrength::Account as i32)),
            key("b", Some(v1::LoginKeyStrength::ApiKey as i32)),
            key("c", Some(v1::LoginKeyStrength::Token as i32)),
            key("d", None),
            key("e", Some(99)),
        ],
    };
    let login = DetectedLogin::from(wire);
    assert_eq!(
        (&*login.provider, login.folder.as_str()),
        ("local_v1", "/a")
    );
    let keys = login
        .identities
        .iter()
        .map(|k| (k.key.as_str(), k.strength));
    use IdentityStrength::{Account, ApiKey, Token};
    assert_eq!(
        keys.collect::<Vec<_>>(),
        [
            ("a", Account),
            ("b", ApiKey),
            ("c", Token),
            ("d", Token),
            ("e", Token)
        ]
    );
}

#[test]
fn two_accounts_that_share_a_token_are_two_logins() {
    let with_token = |folder: &str, account: &str| {
        let mut login = at("claude", folder, account);
        login
            .identities
            .extend(at("claude", "", "claude-token:1").identities);
        login
    };
    for folder in ["/a", "/b"] {
        let mut found = Vec::new();
        merge_logins(&mut found, vec![with_token("/a", "claude-acct:1")]);
        found[0].ticked = false;
        let gone = merge_logins(&mut found, vec![with_token(folder, "claude-acct:2")]);
        assert_eq!(gone, ["found-claude"], "{folder}");
        assert!(found[0].ticked);
    }

    let mut found = Vec::new();
    merge_logins(&mut found, vec![at("claude", "/a", "claude-token:1")]);
    let gone = merge_logins(&mut found, vec![with_token("/b", "claude-acct:1")]);
    assert!(
        gone.is_empty(),
        "a token is enough while nothing better is known"
    );
}

#[test]
fn one_login_in_two_folders_keeps_the_row_of_its_folder() {
    let mut found = Vec::new();
    merge_logins(&mut found, vec![at("claude", "/a", "claude-acct:1")]);
    found[0].ticked = false;
    let both = vec![
        at("claude", "/b", "claude-acct:1"),
        at("claude", "/a", "claude-acct:1"),
    ];
    assert!(merge_logins(&mut found, both).is_empty());
    let second = path_row_id("claude", "/b", 0);
    assert_eq!(ids(&found), ["found-claude", &second]);
    assert_eq!(found[0].login.folder, "/a");
    assert!(!found[0].ticked && found[1].ticked);
}
