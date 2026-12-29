use akort_accounts::upstream_identity::IdentityStrength::{self, Account, ApiKey, Token};
use akort_accounts::upstream_identity::{is_derived_identity, is_placeholder_identity};
use base64::Engine as _;
use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};

use super::*;

type Key = (&'static str, IdentityStrength);

// Stored in databases: these bytes must never change.
const EMAIL_ME: Key = ("codex-email:b0bc9d3eb081394672f65263b0fb71f2", Account);
const EMAIL_A: Key = ("codex-email:2011610b8883fe32e04466be9cc03f91", Account);
const EMAIL_AB: Key = ("codex-email:f9ba0a3c0dcd42503120ae7874569c7d", Account);
const EMAIL_ABC: Key = ("codex-email:61b64a1d33215cc7b0b05595b9274c5b", Account);
const EMAIL_WIDE: Key = ("codex-email:fe265e369b6de07fe313d917955e4dc6", Account);
const SUB_1: Key = ("codex-sub:263d46071863a4a329515f6390d47b01", Account);
const SUB: Key = ("codex-sub:349ac6e450a31c326d560d1e89d7f173", Account);
const WORKSPACE: Key = ("codex-acct:ws-1", Account);
const KEY: Key = ("codex-key:d233492a669ef60e0bc159508f88b956", ApiKey);
const REFRESH: Key = ("codex-token:1ac839d120c789f5ebd0bd356d9b0157", Token);
const ACCESS: Key = ("codex-token:92932aeed27b9b8a3f6210b17fa3cfe3", Token);
const REFRESH_LIVE: Key = ("codex-token:5d9b9466a2ab932b280da6ee07ace215", Token);
const ACCESS_LIVE: Key = ("codex-token:7e4a3773c65b7c7a44458d4dc309cddb", Token);

const FIXED: &[(&[u8], &[Key])] = &[
    (br#"{"OPENAI_API_KEY":"k"}"#, &[KEY]),
    (br#"{"OPENAI_API_KEY":""}"#, &[]),
    (br#"{"OPENAI_API_KEY":7,"tokens":{"refresh_token":"r"}}"#, &[REFRESH]),
    (br#"{"tokens":null,"OPENAI_API_KEY":"k"}"#, &[KEY]),
    (br#"{"tokens":7,"OPENAI_API_KEY":"k"}"#, &[KEY]),
    (br#"{"tokens":[],"OPENAI_API_KEY":"k"}"#, &[KEY]),
    (br#"{"tokens":{"account_id":"a b"},"OPENAI_API_KEY":"k"}"#, &[KEY]),
    (br#"{"tokens":{"access_token":"t"}}"#, &[ACCESS]),
    (br#"{"tokens":{"access_token":"   "}}"#, &[]),
    (br#"{"tokens":{"refresh_token":"rt-live"}}"#, &[REFRESH_LIVE]),
    (br#"{"tokens":{"id_token":"id-live"}}"#, &[]),
    (br#"{"tokens":{"id_token":"id-live","access_token":"eyJ-live"}}"#, &[ACCESS_LIVE]),
    (
        br#"{"OPENAI_API_KEY":null,"tokens":{"id_token":"id-live","access_token":"eyJ-live","refresh_token":"rt-live"}}"#,
        &[REFRESH_LIVE, ACCESS_LIVE],
    ),
    (
        br#"{"tokens":{"id_token":"id-live","access_token":"eyJ-live","refresh_token":"rt-live","access_token":""}}"#,
        &[],
    ),
    (br#"{"OPENAI_API_KEY":"k"} trailing"#, &[]),
    (b"", &[]),
    (b"{", &[]),
    (b"{}", &[]),
    (b"[]", &[]),
    (b"7", &[]),
    (b"null", &[]),
    (br#""text""#, &[]),
    (b"\0", &[]),
    (b"\xff\xfe", &[]),
];

fn jwt(payload: &str) -> String {
    format!("e30.{}.sig", URL_SAFE_NO_PAD.encode(payload))
}

fn login(id_token: &str) -> Vec<u8> {
    format!(
        r#"{{"tokens":{{"id_token":"{id_token}","account_id":"WS-1","refresh_token":"r","access_token":"t"}},"OPENAI_API_KEY":" k "}}"#
    )
    .into_bytes()
}

/// ID tokens and all the keys of [`login`] with them.
fn by_id_token() -> Vec<(String, &'static [Key])> {
    const NOBODY: &[Key] = &[WORKSPACE, KEY, REFRESH, ACCESS];
    let mut cases: Vec<_> = ["", "a.b", "a.b.c.d", "a.!!.c", "a..c"]
        .map(|id_token| (id_token.to_owned(), NOBODY))
        .into();
    let claims: [(&str, &[Key]); 9] = [
        (
            r#"{"email":" Me@X.test","sub":"s1","exp":1}"#,
            &[EMAIL_ME, SUB_1, KEY, REFRESH, ACCESS],
        ),
        (r#"{"email":"","sub":"s1"}"#, &[SUB_1, KEY, REFRESH, ACCESS]),
        (r#"{"email":"a@x.test"}"#, &[EMAIL_A, KEY, REFRESH, ACCESS]),
        (r#"{"email":7,"sub":null}"#, NOBODY),
        ("{", NOBODY),
        ("[]", NOBODY),
        ("{}", NOBODY),
        (
            r#"{"email":"A@x.test","sub":"s"}"#,
            &[EMAIL_A, SUB, KEY, REFRESH, ACCESS],
        ),
        (r#"{"sub":"s"}"#, &[SUB, KEY, REFRESH, ACCESS]),
    ];
    cases.extend(claims.map(|(payload, keys)| (jwt(payload), keys)));
    let emails: [(&str, &[Key]); 4] = [
        ("a@x.test", &[EMAIL_A, KEY, REFRESH, ACCESS]),
        ("ab@x.test", &[EMAIL_AB, KEY, REFRESH, ACCESS]),
        ("abc@x.test", &[EMAIL_ABC, KEY, REFRESH, ACCESS]),
        ("\u{fb}\u{ff}?>@x.test", &[EMAIL_WIDE, KEY, REFRESH, ACCESS]),
    ];
    for (email, keys) in emails {
        let payload = format!(r#"{{"email":"{email}"}}"#);
        for encoded in [URL_SAFE.encode(&payload), URL_SAFE_NO_PAD.encode(&payload)] {
            cases.push((format!("h.{encoded}.s"), keys));
        }
    }
    cases
}

fn cases() -> impl Iterator<Item = (Vec<u8>, &'static [Key])> {
    let fixed = FIXED.iter().map(|(login, keys)| (login.to_vec(), *keys));
    let by_id_token = by_id_token().into_iter();
    fixed.chain(by_id_token.map(|(id_token, keys)| (login(&id_token), keys)))
}

pub fn logins() -> impl Iterator<Item = Vec<u8>> {
    cases().map(|(login, _)| login)
}

#[test]
fn every_login_keeps_its_stored_keys() {
    for (login, expected) in cases() {
        let found = login_keys(&login)
            .map(LoginKeys::into_vec)
            .unwrap_or_default();
        let keys: Vec<_> = found
            .iter()
            .map(|id| (id.key.as_str(), id.strength))
            .collect();
        assert_eq!(keys, expected, "{}", String::from_utf8_lossy(&login));
        for (key, _) in keys {
            assert!(
                is_derived_identity(key) && !is_placeholder_identity(key),
                "{key}"
            );
        }
    }
}
