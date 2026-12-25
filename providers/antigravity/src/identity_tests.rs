use akort_proto::upstream_identity::upstream_identity_keys;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use zeroize::Zeroizing;

use super::*;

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
fn keys_equal_the_shared_parser_for_every_single_file() {
    let id_token = jwt(r#"{"email":"a@x.test","sub":"s"}"#);
    let bodies = [
        format!(r#"{{"id_token_email":"B@x.test","token":{{"id_token":"{id_token}"}}}}"#),
        format!(r#"{{"id_token":"{id_token}","token":{{"refresh_token":"r"}}}}"#),
        r#"{"refresh_token":"r","token":{"refresh_token":"r2","access_token":"a"}}"#.into(),
        r#"{"token":{"id_token_email":" a@x.test ","access_token":" "}}"#.into(),
        r#"{"token":"text","access_token":7,"refresh_token":"r"}"#.into(),
        r#"{"id_token":"not.a","refresh_token":"r"}"#.into(),
        r#"{"refresh_token":"r"} trailing"#.into(),
        "{}".into(),
        "[]".into(),
        "null".into(),
        "{".into(),
        String::new(),
    ];
    for body in &bodies {
        assert_eq!(
            login_keys(&files(&[body])).unwrap(),
            upstream_identity_keys("antigravity", body.as_bytes(), None),
            "{body}"
        );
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
