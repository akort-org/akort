use akort_accounts::upstream_identity::IdentityStrength::{self, Account, ApiKey, Token};
use akort_accounts::upstream_identity::{is_derived_identity, is_placeholder_identity};

use super::*;

type Key = (&'static str, IdentityStrength);

// Stored in databases: these bytes must never change.
const ACCT_A: Key = ("claude-acct:0f6c1a52-93d1-4c7b-8e55-1b2c3d4e5f60", Account);
const ACCT_B: Key = ("claude-acct:aaaaaaaa-93d1-4c7b-8e55-1b2c3d4e5f60", Account);
const EMAIL_A: Key = ("claude-email:454140808fad909f6d41d7ed78d5a67c", Account);
const EMAIL_B: Key = ("claude-email:60374599aef1e0f057f351a925859e90", Account);
const KEY: Key = ("claude-key:ec6379a347ccc01d579b26ed0288d605", ApiKey);
const KEY_2: Key = ("claude-key:345fbeeb173ba2ed7fc8a85fddc5426c", ApiKey);
const KEY_LIVE: Key = ("claude-key:ce7845e9f569ba0faa1813083ecd8722", ApiKey);
const REFRESH: Key = ("claude-token:7d676127d1d3f88409ca521abeb56a52", Token);
const ACCESS: Key = ("claude-token:6943c317957f6b12c0a288023a534d0a", Token);
const ACCESS_LIVE: Key = ("claude-token:909f4ddc3de2e1553c0c8e19eeb85e91", Token);
const REFRESH_LIVE: Key = ("claude-token:41eaa2520b2f5c48ffb77252c83a0eca", Token);
const ACCESS_TOP: Key = ("claude-token:aad4b74fd54df89d8a0af1df4fce07f7", Token);

/// They name account A, account B, and only A's email.
const ACCOUNT_FILES: [&[u8]; 3] = [
    br#"{"projects":{"/x":{}},"oauthAccount":{"accountUuid":"0F6C1A52-93D1-4C7B-8E55-1B2C3D4E5F60","emailAddress":"A@x.test","organizationUuid":"o"}}"#,
    br#"{"oauthAccount":{"accountUuid":"aaaaaaaa-93d1-4c7b-8e55-1b2c3d4e5f60","emailAddress":"b@x.test"}}"#,
    br#"{"oauthAccount":{"emailAddress":"A@x.test"}}"#,
];

const UNUSABLE_ACCOUNT_FILES: [&[u8]; 7] = [
    br#"{"oauthAccount":{"accountUuid":"not-a-uuid","emailAddress":7}}"#,
    br#"{"oauthAccount":null}"#,
    br#"{"oauthAccount":7}"#,
    b"",
    b"{",
    b"[]",
    b"\xff\xfe",
];

/// The keys without a usable account file, then with each of [`ACCOUNT_FILES`].
const CASES: &[(&[u8], [&[Key]; 4])] = &[
    (br#"{"claudeAiOauth":{"accountUuid":" 0F6C1A52-93D1-4C7B-8E55-1B2C3D4E5F60 ","emailAddress":"a@x.test","apiKey":"k","refreshToken":"r","accessToken":"t"}}"#, [&[ACCT_A, EMAIL_A, KEY, REFRESH, ACCESS], &[ACCT_A, EMAIL_A, KEY, REFRESH, ACCESS], &[ACCT_A, EMAIL_A, KEY, REFRESH, ACCESS], &[ACCT_A, EMAIL_A, KEY, REFRESH, ACCESS]]),
    (br#"{"claudeAiOauth":{"accountUuid":"0F6C1A52-93D1-4C7B-8E55-1B2C3D4E5F60","refreshToken":"r","accessToken":"t"},"apiKey":"k"}"#, [&[ACCT_A, KEY, REFRESH, ACCESS], &[ACCT_A, EMAIL_A, KEY, REFRESH, ACCESS], &[ACCT_A, KEY, REFRESH, ACCESS], &[ACCT_A, EMAIL_A, KEY, REFRESH, ACCESS]]),
    (br#"{"claudeAiOauth":{"accountUuid":"aaaaaaaa-93d1-4c7b-8e55-1b2c3d4e5f60","accessToken":"t"}}"#, [&[ACCT_B, ACCESS], &[ACCT_B, ACCESS], &[ACCT_B, EMAIL_B, ACCESS], &[ACCT_B, EMAIL_A, ACCESS]]),
    (br#"{"claudeAiOauth":{"emailAddress":" A@X.test ","apiKey":"k","refreshToken":"r"}}"#, [&[EMAIL_A, KEY, REFRESH], &[ACCT_A, EMAIL_A, KEY, REFRESH], &[EMAIL_A, KEY, REFRESH], &[EMAIL_A, KEY, REFRESH]]),
    (br#"{"claudeAiOauth":{"emailAddress":"b@x.test"}}"#, [&[EMAIL_B], &[EMAIL_B], &[ACCT_B, EMAIL_B], &[EMAIL_B]]),
    (br#"{"claudeAiOauth":{"refreshToken":"r"},"apiKey":" k "}"#, [&[KEY, REFRESH], &[ACCT_A, EMAIL_A, KEY, REFRESH], &[ACCT_B, EMAIL_B, KEY, REFRESH], &[EMAIL_A, KEY, REFRESH]]),
    (br#"{"claudeAiOauth":{"apiKey":"k","refreshToken":"r"},"apiKey":"k2"}"#, [&[KEY, KEY_2, REFRESH], &[ACCT_A, EMAIL_A, KEY, KEY_2, REFRESH], &[ACCT_B, EMAIL_B, KEY, KEY_2, REFRESH], &[EMAIL_A, KEY, KEY_2, REFRESH]]),
    (br#"{"claudeAiOauth":{"accessToken":"t","refreshToken":"r"}}"#, [&[REFRESH, ACCESS], &[ACCT_A, EMAIL_A, REFRESH, ACCESS], &[ACCT_B, EMAIL_B, REFRESH, ACCESS], &[EMAIL_A, REFRESH, ACCESS]]),
    (br#"{"claudeAiOauth":{"accessToken":"t","refreshToken":" "}}"#, [&[ACCESS], &[ACCT_A, EMAIL_A, ACCESS], &[ACCT_B, EMAIL_B, ACCESS], &[EMAIL_A, ACCESS]]),
    (br#"{"claudeAiOauth":{"refreshToken":"r","accessToken":"r"},"accessToken":"t"}"#, [&[REFRESH, ACCESS], &[ACCT_A, EMAIL_A, REFRESH, ACCESS], &[ACCT_B, EMAIL_B, REFRESH, ACCESS], &[EMAIL_A, REFRESH, ACCESS]]),
    (br#"{"claudeAiOauth":{"accountUuid":7,"emailAddress":null,"apiKey":{},"refreshToken":"r"}}"#, [&[REFRESH], &[ACCT_A, EMAIL_A, REFRESH], &[ACCT_B, EMAIL_B, REFRESH], &[EMAIL_A, REFRESH]]),
    (br#"{"claudeAiOauth":{"accountUuid":"not-a-uuid","refreshToken":"r"}}"#, [&[REFRESH], &[ACCT_A, EMAIL_A, REFRESH], &[ACCT_B, EMAIL_B, REFRESH], &[EMAIL_A, REFRESH]]),
    (br#"{"claudeAiOauth":{"accountUuid":"","refreshToken":"r","scopes":["a"],"expiresAt":1}}"#, [&[REFRESH], &[ACCT_A, EMAIL_A, REFRESH], &[ACCT_B, EMAIL_B, REFRESH], &[EMAIL_A, REFRESH]]),
    (br#"{"claudeAiOauth":{"emailAddress":"\u0041@x.test","refreshToken":"r\n"}}"#, [&[EMAIL_A, REFRESH], &[ACCT_A, EMAIL_A, REFRESH], &[EMAIL_A, REFRESH], &[EMAIL_A, REFRESH]]),
    (br#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-live"}}"#, [&[ACCESS_LIVE], &[ACCT_A, EMAIL_A, ACCESS_LIVE], &[ACCT_B, EMAIL_B, ACCESS_LIVE], &[EMAIL_A, ACCESS_LIVE]]),
    (br#"{"claudeAiOauth":{"accessToken":null,"refreshToken":"rt-live"}}"#, [&[REFRESH_LIVE], &[ACCT_A, EMAIL_A, REFRESH_LIVE], &[ACCT_B, EMAIL_B, REFRESH_LIVE], &[EMAIL_A, REFRESH_LIVE]]),
    (br#"{"claudeAiOauth":{"accessToken":"   "}}"#, [&[], &[ACCT_A, EMAIL_A], &[ACCT_B, EMAIL_B], &[EMAIL_A]]),
    (br#"{"claudeAiOauth":{}}"#, [&[], &[ACCT_A, EMAIL_A], &[ACCT_B, EMAIL_B], &[EMAIL_A]]),
    (br#"{"claudeAiOauth":null,"apiKey":"k"}"#, [&[KEY], &[ACCT_A, EMAIL_A, KEY], &[ACCT_B, EMAIL_B, KEY], &[EMAIL_A, KEY]]),
    (br#"{"claudeAiOauth":"text"}"#, [&[], &[ACCT_A, EMAIL_A], &[ACCT_B, EMAIL_B], &[EMAIL_A]]),
    (br#"{"accessToken":"tok-top"}"#, [&[ACCESS_TOP], &[ACCT_A, EMAIL_A, ACCESS_TOP], &[ACCT_B, EMAIL_B, ACCESS_TOP], &[EMAIL_A, ACCESS_TOP]]),
    (br#"{"apiKey":"sk-ant-api03-live"}"#, [&[KEY_LIVE], &[ACCT_A, EMAIL_A, KEY_LIVE], &[ACCT_B, EMAIL_B, KEY_LIVE], &[EMAIL_A, KEY_LIVE]]),
    (br#"{"apiKey":"k","apiKey":""}"#, [&[], &[], &[], &[]]),
    (br#"{"apiKey":"sk-1"} trailing"#, [&[], &[], &[], &[]]),
    (br#"{"hello":"world"}"#, [&[], &[ACCT_A, EMAIL_A], &[ACCT_B, EMAIL_B], &[EMAIL_A]]),
    (b"", [&[], &[], &[], &[]]),
    (b"{", [&[], &[], &[], &[]]),
    (b"{}", [&[], &[ACCT_A, EMAIL_A], &[ACCT_B, EMAIL_B], &[EMAIL_A]]),
    (b"[]", [&[], &[], &[], &[]]),
    (b"7", [&[], &[], &[], &[]]),
    (b"null", [&[], &[], &[], &[]]),
    (br#""text""#, [&[], &[], &[], &[]]),
    (b"\0", [&[], &[], &[], &[]]),
    (b"\xff\xfe", [&[], &[], &[], &[]]),
    (br#"{"claudeAiOauth":{"emailAddress":"A@x.test"}}"#, [&[EMAIL_A], &[ACCT_A, EMAIL_A], &[EMAIL_A], &[EMAIL_A]]),
];

pub fn logins() -> impl Iterator<Item = &'static [u8]> {
    CASES.iter().map(|(login, _)| *login)
}

#[test]
fn every_login_keeps_its_stored_keys_with_every_account_file() {
    for (login, [alone, with_files @ ..]) in CASES {
        let unusable = UNUSABLE_ACCOUNT_FILES.map(Some).into_iter().chain([None]);
        let usable = ACCOUNT_FILES.map(Some).into_iter().zip(with_files);
        for (file, expected) in unusable.map(|file| (file, alone)).chain(usable) {
            let found = login_keys(login, file)
                .map(LoginKeys::into_vec)
                .unwrap_or_default();
            let keys: Vec<_> = found
                .iter()
                .map(|id| (id.key.as_str(), id.strength))
                .collect();
            assert_eq!(
                keys,
                *expected,
                "{} {:?}",
                String::from_utf8_lossy(login),
                file.map(String::from_utf8_lossy)
            );
            for (key, _) in keys {
                assert!(
                    is_derived_identity(key) && !is_placeholder_identity(key),
                    "{key}"
                );
            }
        }
    }
}
