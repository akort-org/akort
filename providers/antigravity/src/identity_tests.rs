use akort_accounts::upstream_identity::IdentityStrength::{self, Account, Token};
use akort_accounts::upstream_identity::{is_derived_identity, is_placeholder_identity};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use zeroize::Zeroizing;

use super::*;

type Key = (&'static str, IdentityStrength);

// Stored in databases: these bytes must never change.
const EMAIL_A: Key = (
    "antigravity-email:70ca2b7c06d895e31dc04a3b308817c6",
    Account,
);
const EMAIL_B: Key = (
    "antigravity-email:80043a37f6c9a6b32eef29da07b0e143",
    Account,
);
const SUB: Key = ("antigravity-sub:8414dc083cd750198651697572ad6299", Account);
const REFRESH: Key = ("antigravity-token:ff19746eb002e83b5d4306feb99862ea", Token);
const REFRESH_2: Key = ("antigravity-token:39cf06a55510ef7d8556165663c758bd", Token);
const ACCESS_A: Key = ("antigravity-token:e80851224df71e5be797148bd0d18150", Token);
const ACCESS: Key = ("antigravity-token:adaec757253f2a7af1334a3b5d698ce1", Token);

fn files(bodies: &[&str]) -> LoginFiles {
    let names = ["antigravity-oauth-token", "acp_token.json"];
    let named = names.into_iter().zip(bodies);
    LoginFiles::new(
        named
            .map(|(name, body)| (name, Zeroizing::new(body.as_bytes().to_vec())))
            .collect(),
    )
}

fn jwt(claims: &str) -> String {
    format!("e30.{}.sig", URL_SAFE_NO_PAD.encode(claims))
}

fn keys(bodies: &[&str]) -> Vec<String> {
    let keys = login_keys(&files(bodies)).unwrap();
    keys.into_iter().map(|identity| identity.key).collect()
}

fn kinds(keys: &[String]) -> Vec<&str> {
    keys.iter()
        .map(|key| key.split_once(':').unwrap().0)
        .collect()
}

#[test]
fn both_shapes_give_the_same_four_keys_strongest_first() {
    let id_token = jwt(r#"{"email":"Me@x.test","sub":"s1"}"#);
    let fields = format!(r#""access_token":"a","refresh_token":"r","id_token":"{id_token}""#);
    let top = keys(&[&format!("{{{fields}}}")]);
    let nested = keys(&[&format!(r#"{{"token":{{{fields}}}}}"#)]);
    assert_eq!(top, nested);
    assert_eq!(
        kinds(&top),
        [
            "antigravity-email",
            "antigravity-sub",
            "antigravity-token",
            "antigravity-token"
        ]
    );
    assert_eq!(top[2], keys(&[r#"{"refresh_token":"r"}"#])[0]);
    assert_eq!(top[3], keys(&[r#"{"access_token":"a"}"#])[0]);
}

#[test]
fn every_single_file_keeps_its_stored_keys() {
    let id_token = jwt(r#"{"email":"a@x.test","sub":"s"}"#);
    let spaced = jwt(r#"{"email":" A@x.test","sub":" s "}"#);
    let fields = format!(r#""id_token":"{spaced}","access_token":"t","refresh_token":"r""#);
    let cases: Vec<(String, &[Key])> = vec![
        (
            format!(r#"{{"id_token_email":"B@x.test","token":{{"id_token":"{id_token}"}}}}"#),
            &[EMAIL_B, SUB],
        ),
        (
            format!(r#"{{"id_token":"{id_token}","token":{{"refresh_token":"r"}}}}"#),
            &[EMAIL_A, SUB, REFRESH],
        ),
        (format!("{{{fields}}}"), &[EMAIL_A, SUB, REFRESH, ACCESS]),
        (
            format!(r#"{{"token":{{{fields}}}}}"#),
            &[EMAIL_A, SUB, REFRESH, ACCESS],
        ),
        (
            format!(r#"{{"token":{{{fields}}},"refresh_token":7,"id_token":null}}"#),
            &[EMAIL_A, SUB, REFRESH, ACCESS],
        ),
        (
            format!(r#"{{"id_token_email":"b@x.test","token":{{{fields}}}}}"#),
            &[EMAIL_B, SUB, REFRESH, ACCESS],
        ),
        (
            r#"{"refresh_token":"r","token":{"refresh_token":"r2","access_token":"a"}}"#.into(),
            &[REFRESH, REFRESH_2, ACCESS_A],
        ),
        (
            r#"{"id_token_email":"A@x.test ","token":{"access_token":"t"}}"#.into(),
            &[EMAIL_A, ACCESS],
        ),
        (
            r#"{"token":{"id_token_email":" a@x.test ","access_token":" "}}"#.into(),
            &[EMAIL_A],
        ),
        (
            r#"{"id_token_email":"a@x.test","token":{"id_token_email":"b@x.test"}}"#.into(),
            &[EMAIL_A],
        ),
        (r#"{"token":{"access_token":"t"}}"#.into(), &[ACCESS]),
        (
            r#"{"token":"text","access_token":7,"refresh_token":"r"}"#.into(),
            &[REFRESH],
        ),
        (
            r#"{"id_token":"not.a","refresh_token":"r"}"#.into(),
            &[REFRESH],
        ),
        (r#"{"token":"t"}"#.into(), &[]),
        (r#"{"refresh_token":"r"} trailing"#.into(), &[]),
        ("{}".into(), &[]),
        ("[]".into(), &[]),
        ("null".into(), &[]),
        ("7".into(), &[]),
        (r#""text""#.into(), &[]),
        ("{".into(), &[]),
        ("\0".into(), &[]),
        (String::new(), &[]),
    ];
    let bodies = cases.iter().map(|(body, keys)| (body.as_bytes(), *keys));
    for (body, expected) in bodies.chain([(&b"\xff\xfe"[..], &[][..])]) {
        let files = LoginFiles::new(vec![("antigravity-oauth-token", body.to_vec().into())]);
        let found = login_keys(&files).unwrap();
        let keys: Vec<_> = found
            .iter()
            .map(|id| (id.key.as_str(), id.strength))
            .collect();
        assert_eq!(keys, expected, "{}", String::from_utf8_lossy(body));
        for (key, _) in keys {
            assert!(
                is_derived_identity(key) && !is_placeholder_identity(key),
                "{key}"
            );
        }
    }
}

#[test]
fn a_junk_top_level_id_token_does_not_hide_the_nested_one() {
    let valid = jwt(r#"{"email":"me@x.test","sub":"s"}"#);
    let expected = keys(&[&format!(r#"{{"token":{{"id_token":"{valid}"}}}}"#)]);
    assert_eq!(kinds(&expected), ["antigravity-email", "antigravity-sub"]);
    for junk in ["junk", "a.b.c", "a.!!.c", &jwt("{}")] {
        let body = format!(r#"{{"id_token":"{junk}","token":{{"id_token":"{valid}"}}}}"#);
        assert_eq!(keys(&[&body]), expected, "{junk}");
    }
}

#[test]
fn two_files_of_one_account_are_merged() {
    let first = r#"{"id_token_email":"Me@x.test","refresh_token":"r1","access_token":"a1"}"#;
    let claims = jwt(r#"{"email":"me@X.test","sub":"s"}"#);
    let second = format!(r#"{{"token":{{"id_token":"{claims}","refresh_token":"r2"}}}}"#);
    let merged = keys(&[first, &second]);
    assert_eq!(
        kinds(&merged),
        [
            "antigravity-email",
            "antigravity-sub",
            "antigravity-token",
            "antigravity-token",
            "antigravity-token"
        ]
    );
    let last = keys(&[r#"{"access_token":"a1"}"#]);
    assert_eq!(merged.last(), last.last(), "access tokens come last");
    assert_eq!(keys(&["garbage", first]), keys(&[first]));
}

#[test]
fn files_that_name_two_accounts_conflict_without_quoting_them() {
    let sub = |sub: &str| {
        let claims = jwt(&format!(r#"{{"sub":"{sub}"}}"#));
        format!(r#"{{"id_token":"{claims}","refresh_token":"sekret"}}"#)
    };
    let email = |email: &str| format!(r#"{{"id_token_email":"{email}"}}"#);
    for (first, second) in [
        (email("one@x.test"), email("two@x.test")),
        (sub("one"), sub("two")),
    ] {
        let LoginConflict(reason) = login_keys(&files(&[&first, &second])).unwrap_err();
        for secret in ["one", "sekret", "@"] {
            assert!(!reason.contains(secret), "{reason}");
        }
    }
    assert!(login_keys(&files(&[&email("one@x.test"), &sub("two")])).is_ok());
}
