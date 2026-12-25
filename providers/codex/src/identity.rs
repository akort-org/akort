//! Which person, workspace or key a Codex login belongs to.

use std::borrow::Cow;

use akort_proto::upstream_identity::{LoginKeys, jwt_claims};
use serde::Deserialize;
use serde::de::IgnoredAny;

/// A value of another JSON type counts as missing instead of hiding every other field.
#[derive(Deserialize)]
#[serde(untagged)]
enum Lenient<T> {
    Value(T),
    Other(IgnoredAny),
}

impl<T> Default for Lenient<T> {
    fn default() -> Self {
        Self::Other(IgnoredAny)
    }
}

impl<T> Lenient<T> {
    fn get(&self) -> Option<&T> {
        match self {
            Self::Value(value) => Some(value),
            Self::Other(_) => None,
        }
    }
}

#[derive(Deserialize)]
struct Text<'a>(#[serde(borrow)] Cow<'a, str>);

type Field<'a> = Lenient<Text<'a>>;

fn text<'f>(field: &'f Field<'_>) -> Option<&'f str> {
    let trimmed = field.get()?.0.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CodexTokens<'a> {
    #[serde(borrow)]
    id_token: Field<'a>,
    #[serde(borrow)]
    account_id: Field<'a>,
    #[serde(borrow)]
    refresh_token: Field<'a>,
    #[serde(borrow)]
    access_token: Field<'a>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CodexAuth<'a> {
    #[serde(borrow)]
    tokens: Lenient<CodexTokens<'a>>,
    #[serde(borrow, rename = "OPENAI_API_KEY")]
    api_key: Field<'a>,
}

/// Every key of the login, strongest first; `None` when `credentials` is not such a JSON object.
pub(super) fn login_keys(credentials: &[u8]) -> Option<LoginKeys> {
    let auth: CodexAuth = serde_json::from_slice(credentials).ok()?;
    let tokens = auth.tokens.get();
    let claims = tokens
        .and_then(|tokens| text(&tokens.id_token))
        .and_then(jwt_claims)
        .unwrap_or_default();

    let mut keys = LoginKeys::new("codex");
    keys.add("email", claims.email.as_deref());
    keys.add("sub", claims.sub.as_deref());
    // Several people share a workspace, so it only counts when nothing names the person.
    if keys.is_empty() {
        keys.add("acct", tokens.and_then(|tokens| text(&tokens.account_id)));
    }
    keys.add("key", text(&auth.api_key));
    keys.add(
        "token",
        tokens.and_then(|tokens| text(&tokens.refresh_token)),
    );
    keys.add(
        "token",
        tokens.and_then(|tokens| text(&tokens.access_token)),
    );
    Some(keys)
}

#[cfg(test)]
pub(super) mod tests {
    use akort_proto::upstream_identity::upstream_identity_keys;
    use base64::Engine as _;
    use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};

    use super::*;

    const FIXED: &[&[u8]] = &[
        br#"{"OPENAI_API_KEY":"k"}"#,
        br#"{"OPENAI_API_KEY":""}"#,
        br#"{"OPENAI_API_KEY":7,"tokens":{"refresh_token":"r"}}"#,
        br#"{"tokens":null,"OPENAI_API_KEY":"k"}"#,
        br#"{"tokens":7,"OPENAI_API_KEY":"k"}"#,
        br#"{"tokens":[],"OPENAI_API_KEY":"k"}"#,
        br#"{"tokens":{"account_id":"a b"},"OPENAI_API_KEY":"k"}"#,
        br#"{"tokens":{"access_token":"t"}}"#,
        br#"{"tokens":{"access_token":"   "}}"#,
        br#"{"tokens":{"refresh_token":"rt-live"}}"#,
        br#"{"tokens":{"id_token":"id-live"}}"#,
        br#"{"tokens":{"id_token":"id-live","access_token":"eyJ-live"}}"#,
        br#"{"OPENAI_API_KEY":null,"tokens":{"id_token":"id-live","access_token":"eyJ-live","refresh_token":"rt-live"}}"#,
        br#"{"tokens":{"id_token":"id-live","access_token":"eyJ-live","refresh_token":"rt-live","access_token":""}}"#,
        br#"{"OPENAI_API_KEY":"k"} trailing"#,
        b"",
        b"{",
        b"{}",
        b"[]",
        b"7",
        b"null",
        br#""text""#,
        b"\0",
        b"\xff\xfe",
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

    pub fn logins() -> Vec<Vec<u8>> {
        let mut id_tokens = ["", "a.b", "a.b.c.d", "a.!!.c", "a..c"]
            .map(str::to_owned)
            .to_vec();
        for payload in [
            r#"{"email":" Me@X.test","sub":"s1","exp":1}"#,
            r#"{"email":"","sub":"s1"}"#,
            r#"{"email":"a@x.test"}"#,
            r#"{"email":7,"sub":null}"#,
            "{",
            "[]",
            "{}",
        ] {
            id_tokens.push(jwt(payload));
        }
        for email in [
            "a@x.test",
            "ab@x.test",
            "abc@x.test",
            "\u{fb}\u{ff}?>@x.test",
        ] {
            let payload = format!(r#"{{"email":"{email}"}}"#);
            id_tokens.push(format!("h.{}.s", URL_SAFE.encode(&payload)));
            id_tokens.push(format!("h.{}.s", URL_SAFE_NO_PAD.encode(&payload)));
        }
        let fixed = FIXED.iter().map(|login| login.to_vec());
        fixed
            .chain(id_tokens.iter().map(|token| login(token)))
            .collect()
    }

    #[test]
    fn keys_equal_the_old_parser_for_every_login() {
        for login in logins() {
            assert_eq!(
                login_keys(&login)
                    .map(LoginKeys::into_vec)
                    .unwrap_or_default(),
                upstream_identity_keys("codex", &login, None),
                "{}",
                String::from_utf8_lossy(&login)
            );
        }
    }

    #[test]
    fn stored_keys_keep_their_bytes_and_order() {
        let keys = |claims: &str| -> Vec<String> {
            let keys = login_keys(&login(&jwt(claims))).unwrap().into_vec();
            keys.into_iter().map(|identity| identity.key).collect()
        };
        let person = keys(r#"{"email":"A@x.test","sub":"s"}"#);
        assert_eq!(
            person[..4],
            [
                "codex-email:2011610b8883fe32e04466be9cc03f91",
                "codex-sub:349ac6e450a31c326d560d1e89d7f173",
                "codex-key:d233492a669ef60e0bc159508f88b956",
                "codex-token:1ac839d120c789f5ebd0bd356d9b0157",
            ]
        );
        assert_eq!(person.len(), 5);
        assert_eq!(keys("{}")[0], "codex-acct:ws-1");
    }
}
