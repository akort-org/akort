//! Which account or key a Claude login belongs to.

use std::borrow::Cow;

use akort_accounts::upstream_identity::LoginKeys;
use serde::Deserialize;
use serde::de::IgnoredAny;
use uuid::Uuid;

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
#[serde(rename_all = "camelCase", default)]
struct ClaudeAccount<'a> {
    #[serde(borrow)]
    account_uuid: Field<'a>,
    #[serde(borrow)]
    email_address: Field<'a>,
}

impl ClaudeAccount<'_> {
    fn uuid(&self) -> Option<Uuid> {
        Uuid::try_parse(text(&self.account_uuid)?).ok()
    }

    fn email(&self) -> Option<String> {
        text(&self.email_address).map(str::to_lowercase)
    }

    /// Whether both name an account and it is not the same one.
    fn is_someone_else(&self, other: &ClaudeAccount<'_>) -> bool {
        match (self.uuid(), other.uuid()) {
            (Some(own), Some(other)) => own != other,
            _ => self
                .email()
                .zip(other.email())
                .is_some_and(|(own, other)| own != other),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct ClaudeTokens<'a> {
    #[serde(borrow)]
    api_key: Field<'a>,
    #[serde(borrow)]
    refresh_token: Field<'a>,
    #[serde(borrow)]
    access_token: Field<'a>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct ClaudeCredentials<'a> {
    #[serde(borrow)]
    claude_ai_oauth: Lenient<ClaudeLogin<'a>>,
    #[serde(borrow, flatten)]
    top: ClaudeTokens<'a>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ClaudeLogin<'a> {
    #[serde(borrow, flatten)]
    account: ClaudeAccount<'a>,
    #[serde(borrow, flatten)]
    tokens: ClaudeTokens<'a>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct ClaudeAccountFile<'a> {
    #[serde(borrow)]
    oauth_account: Lenient<ClaudeAccount<'a>>,
}

/// Every key of the login, strongest first; `None` when `credentials` is not such a JSON object.
pub(super) fn login_keys(credentials: &[u8], account_file: Option<&[u8]>) -> Option<LoginKeys> {
    let credentials: ClaudeCredentials = serde_json::from_slice(credentials).ok()?;
    let file: ClaudeAccountFile = account_file
        .and_then(|bytes| serde_json::from_slice(bytes).ok())
        .unwrap_or_default();
    let login = credentials.claude_ai_oauth.get();
    let own = login.map(|login| &login.account);
    // Left over from another sign-in when it names someone else.
    let from_file = file
        .oauth_account
        .get()
        .filter(|file| own.is_none_or(|own| !own.is_someone_else(file)));
    let accounts = [own, from_file];
    let accounts = || accounts.into_iter().flatten();
    let tokens = [login.map(|login| &login.tokens), Some(&credentials.top)];
    let tokens = || tokens.into_iter().flatten();

    let mut keys = LoginKeys::new("claude");
    let uuid = accounts().find_map(ClaudeAccount::uuid);
    keys.add("acct", uuid.map(|uuid| uuid.to_string()).as_deref());
    keys.add(
        "email",
        accounts().find_map(ClaudeAccount::email).as_deref(),
    );
    tokens().for_each(|tokens| keys.add("key", text(&tokens.api_key)));
    tokens().for_each(|tokens| keys.add("token", text(&tokens.refresh_token)));
    tokens().for_each(|tokens| keys.add("token", text(&tokens.access_token)));
    Some(keys)
}

#[cfg(test)]
#[path = "identity_tests.rs"]
pub(super) mod tests;
