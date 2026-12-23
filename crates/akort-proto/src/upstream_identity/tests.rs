// SPDX-License-Identifier: AGPL-3.0-only

use base64::engine::general_purpose::URL_SAFE;

use super::*;
use IdentityStrength::{Account, ApiKey, Token};

const UUID: &str = "0F6C1A52-93D1-4C7B-8E55-1B2C3D4E5F60";
const OTHER_UUID: &str = "aaaaaaaa-93d1-4c7b-8e55-1b2c3d4e5f60";

fn found(
    provider: &str,
    credentials: &str,
    account_file: Option<&str>,
) -> (String, IdentityStrength) {
    let identity = upstream_identity(
        provider,
        credentials.as_bytes(),
        account_file.map(str::as_bytes),
    )
    .expect("an identity");
    (identity.key, identity.strength)
}

fn none(provider: &str, credentials: &str) -> bool {
    upstream_identity(provider, credentials.as_bytes(), None).is_none()
}

fn hashed(prefix: &str, provider: &str, value: &str) -> String {
    format!("{prefix}:{}", hash(provider, value))
}

fn jwt(payload: &str) -> String {
    format!("e30.{}.sig", URL_SAFE_NO_PAD.encode(payload))
}

#[test]
fn the_hash_is_the_documented_one() {
    let digest = Sha256::digest(b"claude\0value");
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(hash("claude", "value"), hex[..32]);
    assert_ne!(hash("claude", "value"), hash("codex", "value"));
}

#[test]
fn claude_takes_the_first_of_uuid_email_key_and_token() {
    let uuid_key = format!("claude-acct:{}", UUID.to_lowercase());
    let all = format!(
        r#"{{"claudeAiOauth":{{"accountUuid":" {UUID} ","emailAddress":"a@x.test","apiKey":"k","refreshToken":"r","accessToken":"t"}}}}"#
    );
    assert_eq!(found("claude", &all, None), (uuid_key, Account));
    let cases = [
        (
            r#"{"claudeAiOauth":{"emailAddress":" A@X.test ","apiKey":"k","refreshToken":"r"}}"#,
            hashed("claude-email", "claude", "a@x.test"),
            Account,
        ),
        (
            r#"{"claudeAiOauth":{"refreshToken":"r"},"apiKey":" k "}"#,
            hashed("claude-key", "claude", "k"),
            ApiKey,
        ),
        (
            r#"{"claudeAiOauth":{"apiKey":"k","refreshToken":"r"}}"#,
            hashed("claude-key", "claude", "k"),
            ApiKey,
        ),
        (
            r#"{"claudeAiOauth":{"accessToken":"t","refreshToken":"r"}}"#,
            hashed("claude-token", "claude", "r"),
            Token,
        ),
        (
            r#"{"claudeAiOauth":{"accessToken":"t","refreshToken":" "}}"#,
            hashed("claude-token", "claude", "t"),
            Token,
        ),
        (
            r#"{"accessToken":"t"}"#,
            hashed("claude-token", "claude", "t"),
            Token,
        ),
    ];
    for (credentials, key, strength) in cases {
        assert_eq!(found("claude", credentials, None), (key, strength));
    }
}

#[test]
fn the_claude_account_file_is_the_fallback_and_credentials_win() {
    let tokens = r#"{"claudeAiOauth":{"accessToken":"t","refreshToken":"r"}}"#;
    let file = format!(
        r#"{{"projects":{{"/x":{{}}}},"oauthAccount":{{"accountUuid":"{UUID}","emailAddress":"a@x.test","organizationUuid":"o"}}}}"#
    );
    let from_file = (format!("claude-acct:{}", UUID.to_lowercase()), Account);
    assert_eq!(found("claude", tokens, Some(&file)), from_file);

    let nested =
        format!(r#"{{"claudeAiOauth":{{"accountUuid":"{OTHER_UUID}","accessToken":"t"}}}}"#);
    let from_credentials = (format!("claude-acct:{OTHER_UUID}"), Account);
    assert_eq!(found("claude", &nested, Some(&file)), from_credentials);

    let email_only = r#"{"claudeAiOauth":{"emailAddress":"b@x.test"}}"#;
    assert_eq!(found("claude", email_only, Some(&file)), from_file);

    let file_email = r#"{"oauthAccount":{"emailAddress":"A@x.test"}}"#;
    let by_email = (hashed("claude-email", "claude", "a@x.test"), Account);
    assert_eq!(found("claude", tokens, Some(file_email)), by_email);

    let by_token = (hashed("claude-token", "claude", "r"), Token);
    for broken in [
        "",
        "{",
        "[]",
        r#"{"oauthAccount":null}"#,
        r#"{"oauthAccount":7}"#,
    ] {
        assert_eq!(found("claude", tokens, Some(broken)), by_token, "{broken}");
    }
}

#[test]
fn a_field_of_another_type_or_a_bad_uuid_falls_through() {
    let by_token = (hashed("claude-token", "claude", "r"), Token);
    for credentials in [
        r#"{"claudeAiOauth":{"accountUuid":7,"emailAddress":null,"apiKey":{},"refreshToken":"r"}}"#,
        r#"{"claudeAiOauth":{"accountUuid":"not-a-uuid","refreshToken":"r"}}"#,
        r#"{"claudeAiOauth":{"accountUuid":"","refreshToken":"r","scopes":["a"],"expiresAt":1}}"#,
    ] {
        assert_eq!(found("claude", credentials, None), by_token);
    }
    let by_key = (hashed("codex-key", "codex", "k"), ApiKey);
    for tokens in ["null", "7", "[]", r#"{"account_id":"a b"}"#] {
        let auth = format!(r#"{{"tokens":{tokens},"OPENAI_API_KEY":"k"}}"#);
        assert_eq!(found("codex", &auth, None), by_key, "{tokens}");
    }
}

#[test]
fn codex_takes_the_first_of_email_sub_workspace_key_and_token() {
    let auth =
        |id_token: &str, rest: &str| format!(r#"{{"tokens":{{"id_token":"{id_token}"{rest}}}"#);
    let rest =
        r#","account_id":"WS-1","refresh_token":"r","access_token":"t"},"OPENAI_API_KEY":"k""#;
    let person = jwt(r#"{"email":" Me@X.test","sub":"s1","exp":1}"#);
    let by_email = (hashed("codex-email", "codex", "me@x.test"), Account);
    assert_eq!(found("codex", &auth(&person, rest), None), by_email);

    let sub = jwt(r#"{"email":"","sub":"s1"}"#);
    let by_sub = (hashed("codex-sub", "codex", "s1"), Account);
    assert_eq!(found("codex", &auth(&sub, rest), None), by_sub);

    let by_workspace = ("codex-acct:ws-1".to_owned(), Account);
    let unreadable = [
        "a.b".to_owned(),
        "a.b.c.d".to_owned(),
        "a.!!.c".to_owned(),
        "a..c".to_owned(),
        jwt("{"),
        jwt("[]"),
        jwt("{}"),
        String::new(),
    ];
    for id_token in unreadable {
        let auth = auth(&id_token, rest);
        assert_eq!(found("codex", &auth, None), by_workspace, "{id_token}");
    }

    let by_key = (hashed("codex-key", "codex", "k"), ApiKey);
    let key = auth("", r#","refresh_token":"r"},"OPENAI_API_KEY":" k ""#);
    assert_eq!(found("codex", &key, None), by_key);
    assert_eq!(found("codex", r#"{"OPENAI_API_KEY":"k"}"#, None), by_key);

    let refresh = auth(
        "",
        r#","refresh_token":"r","access_token":"t"},"OPENAI_API_KEY":null"#,
    );
    let by_refresh = (hashed("codex-token", "codex", "r"), Token);
    assert_eq!(found("codex", &refresh, None), by_refresh);
    let access = r#"{"tokens":{"access_token":"t"}}"#;
    let by_access = (hashed("codex-token", "codex", "t"), Token);
    assert_eq!(found("codex", access, None), by_access);
}

#[test]
fn a_jwt_payload_reads_with_and_without_padding() {
    for email in [
        "a@x.test",
        "ab@x.test",
        "abc@x.test",
        "\u{fb}\u{ff}?>@x.test",
    ] {
        let payload = format!(r#"{{"email":"{email}"}}"#);
        let expected = (hashed("codex-email", "codex", email), Account);
        for encoded in [URL_SAFE.encode(&payload), URL_SAFE_NO_PAD.encode(&payload)] {
            let auth = format!(r#"{{"tokens":{{"id_token":"h.{encoded}.s"}}}}"#);
            assert_eq!(found("codex", &auth, None), expected);
        }
    }
}

#[test]
fn antigravity_has_an_identity_only_with_an_email() {
    let expected = (
        hashed("antigravity-email", "antigravity", "a@x.test"),
        Account,
    );
    for credentials in [
        r#"{"id_token_email":"A@x.test ","token":{"access_token":"t"}}"#,
        r#"{"token":{"access_token":"t","id_token_email":"a@x.test"}}"#,
        r#"{"id_token_email":"a@x.test","token":{"id_token_email":"b@x.test"}}"#,
    ] {
        assert_eq!(found("antigravity", credentials, None), expected);
    }
    assert!(none("antigravity", r#"{"token":{"access_token":"t"}}"#));
    assert!(none("antigravity", r#"{"token":"t"}"#));
}

#[test]
fn malformed_empty_and_unknown_logins_have_no_identity() {
    for provider in ["claude", "codex", "antigravity"] {
        for credentials in ["", "{", "{}", "7", r#""text""#, "\u{0}"] {
            assert!(none(provider, credentials), "{provider} {credentials:?}");
        }
        assert!(upstream_identity(provider, b"\xff\xfe", None).is_none());
    }
    assert!(none("opencode", r#"{"OPENAI_API_KEY":"k","apiKey":"k"}"#));
    let file = format!(r#"{{"oauthAccount":{{"accountUuid":"{UUID}"}}}}"#);
    assert!(upstream_identity("claude", b"{", Some(file.as_bytes())).is_none());
}

#[test]
fn only_the_default_claude_folder_looks_next_to_itself() {
    let files = |dir: &str| claude_account_files(Path::new(dir));
    assert_eq!(
        files("/home/me/.claude"),
        [
            PathBuf::from("/home/me/.claude/.claude.json"),
            PathBuf::from("/home/me/.claude.json"),
        ]
    );
    for dir in [
        "/home/me/.claude-work",
        "/home/me/claude",
        "/srv/.claude/work",
    ] {
        assert_eq!(files(dir), [Path::new(dir).join(".claude.json")]);
    }
}

#[test]
fn placeholders_are_the_local_keys_only() {
    for key in ["local:claude:work", "local:codex:account-9f26ee51"] {
        assert!(is_placeholder_identity(key), "{key}");
    }
    for key in [
        "",
        "local:",
        "local:claude",
        "local::x",
        "claude-acct:local:x:y",
        "org-1",
    ] {
        assert!(!is_placeholder_identity(key), "{key}");
    }
}
