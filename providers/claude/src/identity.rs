//! Which account or key a Claude login belongs to.

use std::borrow::Cow;

use akort_proto::upstream_identity::LoginKeys;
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
pub(super) mod tests {
    use akort_proto::upstream_identity::upstream_identity_keys;

    use super::*;

    pub const LOGINS: &[&[u8]] = &[
        br#"{"claudeAiOauth":{"accountUuid":" 0F6C1A52-93D1-4C7B-8E55-1B2C3D4E5F60 ","emailAddress":"a@x.test","apiKey":"k","refreshToken":"r","accessToken":"t"}}"#,
        br#"{"claudeAiOauth":{"accountUuid":"0F6C1A52-93D1-4C7B-8E55-1B2C3D4E5F60","refreshToken":"r","accessToken":"t"},"apiKey":"k"}"#,
        br#"{"claudeAiOauth":{"accountUuid":"aaaaaaaa-93d1-4c7b-8e55-1b2c3d4e5f60","accessToken":"t"}}"#,
        br#"{"claudeAiOauth":{"emailAddress":" A@X.test ","apiKey":"k","refreshToken":"r"}}"#,
        br#"{"claudeAiOauth":{"emailAddress":"b@x.test"}}"#,
        br#"{"claudeAiOauth":{"refreshToken":"r"},"apiKey":" k "}"#,
        br#"{"claudeAiOauth":{"apiKey":"k","refreshToken":"r"},"apiKey":"k2"}"#,
        br#"{"claudeAiOauth":{"accessToken":"t","refreshToken":"r"}}"#,
        br#"{"claudeAiOauth":{"accessToken":"t","refreshToken":" "}}"#,
        br#"{"claudeAiOauth":{"refreshToken":"r","accessToken":"r"},"accessToken":"t"}"#,
        br#"{"claudeAiOauth":{"accountUuid":7,"emailAddress":null,"apiKey":{},"refreshToken":"r"}}"#,
        br#"{"claudeAiOauth":{"accountUuid":"not-a-uuid","refreshToken":"r"}}"#,
        br#"{"claudeAiOauth":{"accountUuid":"","refreshToken":"r","scopes":["a"],"expiresAt":1}}"#,
        br#"{"claudeAiOauth":{"emailAddress":"\u0041@x.test","refreshToken":"r\n"}}"#,
        br#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-live"}}"#,
        br#"{"claudeAiOauth":{"accessToken":null,"refreshToken":"rt-live"}}"#,
        br#"{"claudeAiOauth":{"accessToken":"   "}}"#,
        br#"{"claudeAiOauth":{}}"#,
        br#"{"claudeAiOauth":null,"apiKey":"k"}"#,
        br#"{"claudeAiOauth":"text"}"#,
        br#"{"accessToken":"tok-top"}"#,
        br#"{"apiKey":"sk-ant-api03-live"}"#,
        br#"{"apiKey":"k","apiKey":""}"#,
        br#"{"apiKey":"sk-1"} trailing"#,
        br#"{"hello":"world"}"#,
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

    const ACCOUNT_FILES: &[&[u8]] = &[
        br#"{"projects":{"/x":{}},"oauthAccount":{"accountUuid":"0F6C1A52-93D1-4C7B-8E55-1B2C3D4E5F60","emailAddress":"A@x.test","organizationUuid":"o"}}"#,
        br#"{"oauthAccount":{"accountUuid":"aaaaaaaa-93d1-4c7b-8e55-1b2c3d4e5f60","emailAddress":"b@x.test"}}"#,
        br#"{"oauthAccount":{"emailAddress":"A@x.test"}}"#,
        br#"{"oauthAccount":{"accountUuid":"not-a-uuid","emailAddress":7}}"#,
        br#"{"oauthAccount":null}"#,
        br#"{"oauthAccount":7}"#,
        b"",
        b"{",
        b"[]",
        b"\xff\xfe",
    ];

    #[test]
    fn keys_equal_the_old_parser_for_every_login_and_account_file() {
        let files = || ACCOUNT_FILES.iter().copied().map(Some).chain([None]);
        for &login in LOGINS {
            for file in files() {
                assert_eq!(
                    login_keys(login, file)
                        .map(LoginKeys::into_vec)
                        .unwrap_or_default(),
                    upstream_identity_keys("claude", login, file),
                    "{} {:?}",
                    String::from_utf8_lossy(login),
                    file.map(String::from_utf8_lossy)
                );
            }
        }
    }

    #[test]
    fn stored_keys_keep_their_bytes_and_order() {
        let keys = login_keys(LOGINS[0], None).unwrap().into_vec();
        let keys: Vec<_> = keys.iter().map(|identity| identity.key.as_str()).collect();
        assert_eq!(keys[0], "claude-acct:0f6c1a52-93d1-4c7b-8e55-1b2c3d4e5f60");
        assert_eq!(keys[1], "claude-email:454140808fad909f6d41d7ed78d5a67c");
        assert_eq!(keys[2], "claude-key:ec6379a347ccc01d579b26ed0288d605");
        assert_eq!(keys[3], "claude-token:7d676127d1d3f88409ca521abeb56a52");
        assert_eq!(keys.len(), 5);
    }
}
