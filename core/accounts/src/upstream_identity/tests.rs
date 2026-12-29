// SPDX-License-Identifier: AGPL-3.0-only

use base64::engine::general_purpose::URL_SAFE;

use super::*;

const UUID: &str = "0F6C1A52-93D1-4C7B-8E55-1B2C3D4E5F60";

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
fn a_jwt_payload_reads_with_and_without_padding() {
    for email in [
        "a@x.test",
        "ab@x.test",
        "abc@x.test",
        "\u{fb}\u{ff}?>@x.test",
    ] {
        let payload = format!(r#"{{"email":"{email}"}}"#);
        for encoded in [URL_SAFE.encode(&payload), URL_SAFE_NO_PAD.encode(&payload)] {
            let claims = jwt_claims(&format!("h.{encoded}.s")).unwrap();
            assert_eq!(claims.email.as_deref(), Some(email));
        }
    }
}

#[test]
fn claims_are_trimmed_and_one_of_another_type_counts_as_missing() {
    for (payload, email, sub) in [
        (
            r#"{"email":" Me@X.test","sub":" s ","exp":1}"#,
            Some("Me@X.test"),
            Some("s"),
        ),
        (r#"{"email":" ","sub":"s"}"#, None, Some("s")),
        (r#"{"email":7,"sub":null}"#, None, None),
        ("{}", None, None),
    ] {
        let claims = jwt_claims(&jwt(payload)).unwrap();
        assert_eq!(claims.email.as_deref(), email, "{payload}");
        assert_eq!(claims.sub.as_deref(), sub, "{payload}");
    }
}

#[test]
fn an_unreadable_jwt_has_no_claims() {
    let unreadable = ["", "a.b", "a.b.c.d", "a.!!.c", "a..c"].map(str::to_owned);
    for token in unreadable.into_iter().chain([jwt("{")]) {
        assert!(jwt_claims(&token).is_none(), "{token}");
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
        format!("unknown-token:{hash}"),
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
    for kind in ["acct", "key", "token"] {
        assert!(is_derived_identity(&format!("opencode-{kind}:{hash}")));
    }
}

#[test]
fn opencode_login_keys_are_derived_with_expected_strengths() {
    let mut keys = LoginKeys::new("opencode");
    keys.add("acct", Some("account-id"));
    keys.add("key", Some("api-key"));
    keys.add("token", Some("refresh-token"));
    let keys = keys.into_vec();
    assert_eq!(keys.len(), 3);
    assert!(keys[0].key.starts_with("opencode-acct:"));
    assert_eq!(keys[0].strength, IdentityStrength::Account);
    assert!(keys[1].key.starts_with("opencode-key:"));
    assert_eq!(keys[1].strength, IdentityStrength::ApiKey);
    assert!(keys[2].key.starts_with("opencode-token:"));
    assert_eq!(keys[2].strength, IdentityStrength::Token);
    for identity in &keys {
        assert!(is_derived_identity(&identity.key), "{}", identity.key);
    }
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
        (
            "opencode",
            "acct",
            "a",
            "opencode-acct:275e55201fb6f07f386cffcdebbfc749",
        ),
        (
            "opencode",
            "key",
            "k",
            "opencode-key:215062f246aab9a2a751c4606254e430",
        ),
        (
            "opencode",
            "token",
            "r",
            "opencode-token:237c8667f544320434ab837097683ea8",
        ),
    ];
    assert_eq!(stored.len(), KINDS.len());
    for (provider, kind, value, expected) in stored {
        let mut keys = LoginKeys::new(provider);
        keys.add(kind, Some(value));
        let keys: Vec<_> = keys.into_vec().into_iter().map(|key| key.key).collect();
        assert_eq!(keys, [expected]);
        assert!(is_derived_identity(expected) && !is_placeholder_identity(expected));
    }
}
