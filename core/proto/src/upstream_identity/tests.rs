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

    let email_only = r#"{"claudeAiOauth":{"emailAddress":"A@x.test"}}"#;
    assert_eq!(found("claude", email_only, Some(&file)), from_file);

    let someone_else = r#"{"claudeAiOauth":{"emailAddress":"b@x.test"}}"#;
    let by_own_email = (hashed("claude-email", "claude", "b@x.test"), Account);
    assert_eq!(
        found("claude", someone_else, Some(&file)),
        by_own_email,
        "a file left by another account does not name this login"
    );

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
fn antigravity_takes_the_first_of_email_sub_and_token() {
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
    let by_token = (hashed("antigravity-token", "antigravity", "t"), Token);
    assert_eq!(
        found("antigravity", r#"{"token":{"access_token":"t"}}"#, None),
        by_token
    );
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

fn keys(provider: &str, credentials: &str, account_file: Option<&str>) -> Vec<String> {
    let file = account_file.map(str::as_bytes);
    let keys = upstream_identity_keys(provider, credentials.as_bytes(), file);
    let first = upstream_identity(provider, credentials.as_bytes(), file);
    assert_eq!(keys.first(), first.as_ref());
    for identity in &keys {
        assert!(is_derived_identity(&identity.key), "{identity:?}");
        assert!(!is_placeholder_identity(&identity.key), "{identity:?}");
    }
    keys.into_iter().map(|identity| identity.key).collect()
}

#[test]
fn a_claude_login_yields_every_key_strongest_first() {
    let uuid = format!("claude-acct:{}", UUID.to_lowercase());
    let email = hashed("claude-email", "claude", "a@x.test");
    let token = |value| hashed("claude-token", "claude", value);
    let key = |value| hashed("claude-key", "claude", value);
    let file =
        format!(r#"{{"oauthAccount":{{"accountUuid":"{UUID}","emailAddress":"A@x.test"}}}}"#);
    let inline = format!(
        r#"{{"claudeAiOauth":{{"accountUuid":"{UUID}","refreshToken":"r","accessToken":"t"}},"apiKey":"k"}}"#
    );
    let all = [
        uuid.clone(),
        email.clone(),
        key("k"),
        token("r"),
        token("t"),
    ];
    assert_eq!(keys("claude", &inline, Some(&file)), all);

    let bare = r#"{"claudeAiOauth":{"refreshToken":"r","accessToken":"r"},"accessToken":"t"}"#;
    assert_eq!(keys("claude", bare, None), [token("r"), token("t")]);
    let with_file = [uuid.clone(), email, token("r"), token("t")];
    assert_eq!(keys("claude", bare, Some(&file)), with_file);

    let stale =
        format!(r#"{{"oauthAccount":{{"accountUuid":"{OTHER_UUID}","emailAddress":"b@x.test"}}}}"#);
    let own = [uuid, key("k"), token("r"), token("t")];
    assert_eq!(keys("claude", &inline, Some(&stale)), own);
}

#[test]
fn a_codex_login_leaves_the_shared_workspace_out_when_it_names_a_person() {
    let auth = |claims: &str| {
        let id_token = jwt(claims);
        format!(
            r#"{{"tokens":{{"id_token":"{id_token}","account_id":"ws","refresh_token":"r","access_token":"t"}},"OPENAI_API_KEY":"k"}}"#
        )
    };
    let hashed = |kind, value| hashed(&format!("codex-{kind}"), "codex", value);
    let rest = [
        hashed("key", "k"),
        hashed("token", "r"),
        hashed("token", "t"),
    ];
    let (email, sub) = (hashed("email", "a@x.test"), hashed("sub", "s"));
    for (claims, person) in [
        (
            r#"{"email":"a@x.test","sub":"s"}"#,
            vec![email.clone(), sub.clone()],
        ),
        (r#"{"email":"a@x.test"}"#, vec![email]),
        (r#"{"sub":"s"}"#, vec![sub]),
        ("{}", vec!["codex-acct:ws".to_owned()]),
    ] {
        let expected = [person, rest.to_vec()].concat();
        assert_eq!(keys("codex", &auth(claims), None), expected, "{claims}");
    }
    assert!(keys("codex", "{}", None).is_empty());
}

#[test]
fn every_listed_kind_is_produced_and_recognised() {
    let claude = format!(
        r#"{{"claudeAiOauth":{{"accountUuid":"{UUID}","emailAddress":"a@x.test","apiKey":"k","refreshToken":"r"}}}}"#
    );
    let person = jwt(r#"{"email":"a@x.test","sub":"s"}"#);
    let codex = |id_token: &str| {
        format!(
            r#"{{"tokens":{{"id_token":"{id_token}","account_id":"WS","refresh_token":"r"}},"OPENAI_API_KEY":"k"}}"#
        )
    };
    let antigravity = format!(r#"{{"id_token":"{person}","refresh_token":"r"}}"#);
    let produced = [
        keys("claude", &claude, None),
        keys("codex", &codex(&person), None),
        keys("codex", &codex(""), None),
        keys("antigravity", &antigravity, None),
    ]
    .concat();
    for kind in &KINDS {
        let prefix = format!("{}-{}:", kind.provider, kind.name);
        assert!(
            produced.iter().any(|key| key.starts_with(&prefix)),
            "{prefix}"
        );
    }
}

#[test]
fn only_keys_in_their_exact_form_are_derived() {
    let hash = hash("claude", "x");
    let uuid = UUID.to_lowercase();
    for typed in [
        String::new(),
        "work".into(),
        "me@x.test".into(),
        "local:claude:work".into(),
        format!("local:claude-token:{hash}"),
        "claude-acct:".into(),
        "claude-acct:work".into(),
        format!("claude-acct:{UUID}"),
        format!("claude-acct:{}", uuid.replace('-', "")),
        format!("claude-sub:{hash}"),
        format!("antigravity-key:{hash}"),
        format!("opencode-token:{hash}"),
        format!("claude-token:{}", hash.to_uppercase()),
        format!("claude-token:{}", &hash[1..]),
        format!("claude-token:{hash}0"),
        format!(" claude-token:{hash}"),
        "codex-email:me@x.test".into(),
        "codex-acct:my work".into(),
        "codex-acct:WS".into(),
        format!("codex-acct:{}", "w".repeat(MAX_WORKSPACE_ID_BYTES + 1)),
    ] {
        assert!(!is_derived_identity(&typed), "{typed}");
    }
    assert!(is_derived_identity(&format!("claude-acct:{uuid}")));
    for kind in ["email", "sub", "token"] {
        assert!(is_derived_identity(&format!("antigravity-{kind}:{hash}")));
    }
}

#[test]
fn an_antigravity_login_yields_every_key_strongest_first() {
    let id_token = jwt(r#"{"email":" A@x.test","sub":" s "}"#);
    let fields = format!(r#""id_token":"{id_token}","access_token":"t","refresh_token":"r""#);
    let key = |kind, value| hashed(&format!("antigravity-{kind}"), "antigravity", value);
    let all = [
        key("email", "a@x.test"),
        key("sub", "s"),
        key("token", "r"),
        key("token", "t"),
    ];
    for login in [
        format!("{{{fields}}}"),
        format!(r#"{{"token":{{{fields}}}}}"#),
        format!(r#"{{"token":{{{fields}}},"refresh_token":7,"id_token":null}}"#),
    ] {
        assert_eq!(keys("antigravity", &login, None), all, "{login}");
    }

    let named = format!(r#"{{"id_token_email":"b@x.test","token":{{{fields}}}}}"#);
    assert_eq!(
        keys("antigravity", &named, None)[..2],
        [key("email", "b@x.test"), key("sub", "s")]
    );
    let unreadable = r#"{"id_token":"a.b","refresh_token":"r"}"#;
    assert_eq!(keys("antigravity", unreadable, None), [key("token", "r")]);
}

#[test]
fn stored_keys_keep_their_bytes() {
    let stored = [
        (
            "claude",
            "acct",
            UUID,
            "claude-acct:0f6c1a52-93d1-4c7b-8e55-1b2c3d4e5f60",
        ),
        (
            "claude",
            "email",
            "A@x.test",
            "claude-email:454140808fad909f6d41d7ed78d5a67c",
        ),
        (
            "claude",
            "key",
            "k",
            "claude-key:ec6379a347ccc01d579b26ed0288d605",
        ),
        (
            "claude",
            "token",
            "r",
            "claude-token:7d676127d1d3f88409ca521abeb56a52",
        ),
        (
            "codex",
            "email",
            "A@x.test",
            "codex-email:2011610b8883fe32e04466be9cc03f91",
        ),
        (
            "codex",
            "sub",
            "s",
            "codex-sub:349ac6e450a31c326d560d1e89d7f173",
        ),
        ("codex", "acct", "WS-1", "codex-acct:ws-1"),
        (
            "codex",
            "key",
            "k",
            "codex-key:d233492a669ef60e0bc159508f88b956",
        ),
        (
            "codex",
            "token",
            "r",
            "codex-token:1ac839d120c789f5ebd0bd356d9b0157",
        ),
        (
            "antigravity",
            "email",
            "A@x.test",
            "antigravity-email:70ca2b7c06d895e31dc04a3b308817c6",
        ),
        (
            "antigravity",
            "sub",
            "s",
            "antigravity-sub:8414dc083cd750198651697572ad6299",
        ),
        (
            "antigravity",
            "token",
            "r",
            "antigravity-token:ff19746eb002e83b5d4306feb99862ea",
        ),
    ];
    assert_eq!(stored.len(), KINDS.len());
    for (provider, kind, value, expected) in stored {
        let mut keys = LoginKeys::new(provider);
        keys.add(kind, Some(value));
        let keys: Vec<_> = keys.into_vec().into_iter().map(|key| key.key).collect();
        assert_eq!(keys, [expected]);
    }
}
