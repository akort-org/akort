//! Which person, workspace or key a Codex login belongs to.

use std::borrow::Cow;

use akort_accounts::upstream_identity::{LoginKeys, jwt_claims};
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
#[path = "identity_tests.rs"]
pub(super) mod tests;
