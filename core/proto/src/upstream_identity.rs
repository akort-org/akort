// SPDX-License-Identifier: AGPL-3.0-only

//! Which person or key a signed-in CLI home belongs to, so one login is never added twice; shared by the host and the UI.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;
use serde::de::IgnoredAny;
use sha2::{Digest, Sha256};

const CLAUDE_ACCOUNT_FILE: &str = ".claude.json";
const MAX_WORKSPACE_ID_BYTES: usize = 128;
const HASH_HEX_DIGITS: usize = 32;

/// How well a key survives time: an account or an API key stays the same, a token changes on refresh or a new login.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IdentityStrength {
    Account,
    ApiKey,
    Token,
}

/// `key` holds a public id or a hash, never a secret or an email.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UpstreamIdentity {
    pub key: String,
    pub strength: IdentityStrength,
}

/// The strongest identity behind a CLI login: the first of [`upstream_identity_keys`].
pub fn upstream_identity(
    provider: &str,
    credentials: &[u8],
    account_file: Option<&[u8]>,
) -> Option<UpstreamIdentity> {
    upstream_identity_keys(provider, credentials, account_file)
        .into_iter()
        .next()
}

/// Every key a CLI login yields, strongest first; two logins that share any key are the same one.
/// `credentials` is `.credentials.json`, `auth.json` or `antigravity-oauth-token`; `account_file` is Claude's
/// `.claude.json`. The JWT signature is not checked: this finds duplicates, it grants no trust.
pub fn upstream_identity_keys(
    provider: &str,
    credentials: &[u8],
    account_file: Option<&[u8]>,
) -> Vec<UpstreamIdentity> {
    let keys = match provider {
        "claude" => claude(credentials, account_file),
        "codex" => codex(credentials),
        "antigravity" => antigravity(credentials),
        _ => None,
    };
    keys.map(LoginKeys::into_vec).unwrap_or_default()
}

/// The Claude account file candidates for a config folder, in order; the default `~/.claude` keeps its file next to it.
pub fn claude_account_files(config_dir: &Path) -> Vec<PathBuf> {
    let mut files = vec![config_dir.join(CLAUDE_ACCOUNT_FILE)];
    if config_dir.file_name().is_some_and(|name| name == ".claude")
        && let Some(parent) = config_dir.parent()
    {
        files.push(parent.join(CLAUDE_ACCOUNT_FILE));
    }
    files
}

/// Whether `key` is the `local:<provider>:<slug>` stand-in of an account whose real identity was not known.
pub fn is_placeholder_identity(key: &str) -> bool {
    key.strip_prefix("local:")
        .and_then(|rest| rest.split_once(':'))
        .is_some_and(|(provider, _)| !provider.is_empty())
}

/// Whether `key` is one this module makes, not a placeholder or a name a person typed.
pub fn is_derived_identity(key: &str) -> bool {
    KINDS.iter().any(|kind| {
        key.strip_prefix(kind.provider)
            .and_then(|rest| {
                rest.strip_prefix('-')?
                    .strip_prefix(kind.name)?
                    .strip_prefix(':')
            })
            .is_some_and(|value| kind.form.is_well_formed(value))
    })
}

/// How a kind writes its value into the key.
#[derive(Clone, Copy)]
enum Form {
    Uuid,
    Workspace,
    HashedEmail,
    Hashed,
}

impl Form {
    fn encode(self, provider: &str, value: &str) -> Option<String> {
        match self {
            Self::Uuid => {
                let uuid = uuid::Uuid::try_parse(value).ok()?;
                Some(uuid.hyphenated().to_string())
            }
            Self::Workspace => (!value.is_empty()
                && value.len() <= MAX_WORKSPACE_ID_BYTES
                && value.bytes().all(|b| b.is_ascii_graphic()))
            .then(|| value.to_ascii_lowercase()),
            Self::HashedEmail => Some(hash(provider, &value.to_lowercase())),
            Self::Hashed => Some(hash(provider, value)),
        }
    }

    fn is_well_formed(self, value: &str) -> bool {
        match self {
            Self::Uuid | Self::Workspace => self.encode("", value).as_deref() == Some(value),
            Self::HashedEmail | Self::Hashed => {
                value.len() == HASH_HEX_DIGITS
                    && value
                        .bytes()
                        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            }
        }
    }
}

/// One `<provider>-<name>:<value>` key.
struct Kind {
    provider: &'static str,
    name: &'static str,
    form: Form,
    strength: IdentityStrength,
}

const fn kind(
    provider: &'static str,
    name: &'static str,
    form: Form,
    strength: IdentityStrength,
) -> Kind {
    Kind {
        provider,
        name,
        form,
        strength,
    }
}

/// Every key there is; [`LoginKeys::add`] takes only these.
static KINDS: [Kind; 12] = [
    kind("claude", "acct", Form::Uuid, IdentityStrength::Account),
    kind(
        "claude",
        "email",
        Form::HashedEmail,
        IdentityStrength::Account,
    ),
    kind("claude", "key", Form::Hashed, IdentityStrength::ApiKey),
    kind("claude", "token", Form::Hashed, IdentityStrength::Token),
    kind(
        "codex",
        "email",
        Form::HashedEmail,
        IdentityStrength::Account,
    ),
    kind("codex", "sub", Form::Hashed, IdentityStrength::Account),
    kind("codex", "acct", Form::Workspace, IdentityStrength::Account),
    kind("codex", "key", Form::Hashed, IdentityStrength::ApiKey),
    kind("codex", "token", Form::Hashed, IdentityStrength::Token),
    kind(
        "antigravity",
        "email",
        Form::HashedEmail,
        IdentityStrength::Account,
    ),
    kind(
        "antigravity",
        "sub",
        Form::Hashed,
        IdentityStrength::Account,
    ),
    kind(
        "antigravity",
        "token",
        Form::Hashed,
        IdentityStrength::Token,
    ),
];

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
    fn uuid(&self) -> Option<String> {
        Form::Uuid.encode("claude", text(&self.account_uuid)?)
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

fn claude(credentials: &[u8], account_file: Option<&[u8]>) -> Option<LoginKeys> {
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
    keys.add("acct", accounts().find_map(ClaudeAccount::uuid).as_deref());
    keys.add(
        "email",
        accounts().find_map(ClaudeAccount::email).as_deref(),
    );
    tokens().for_each(|tokens| keys.add("key", text(&tokens.api_key)));
    tokens().for_each(|tokens| keys.add("token", text(&tokens.refresh_token)));
    tokens().for_each(|tokens| keys.add("token", text(&tokens.access_token)));
    Some(keys)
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

#[derive(Default, Deserialize)]
#[serde(default)]
struct IdClaims<'a> {
    #[serde(borrow)]
    email: Field<'a>,
    #[serde(borrow)]
    sub: Field<'a>,
}

fn codex(credentials: &[u8]) -> Option<LoginKeys> {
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

#[derive(Default, Deserialize)]
#[serde(default)]
struct AntigravityTokens<'a> {
    #[serde(borrow)]
    id_token_email: Field<'a>,
    #[serde(borrow)]
    id_token: Field<'a>,
    #[serde(borrow)]
    refresh_token: Field<'a>,
    #[serde(borrow)]
    access_token: Field<'a>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct AntigravityLogin<'a> {
    #[serde(borrow)]
    token: Lenient<AntigravityTokens<'a>>,
    #[serde(borrow, flatten)]
    top: AntigravityTokens<'a>,
}

fn antigravity(credentials: &[u8]) -> Option<LoginKeys> {
    let login: AntigravityLogin = serde_json::from_slice(credentials).ok()?;
    let tokens = [Some(&login.top), login.token.get()];
    let tokens = || tokens.into_iter().flatten();
    let claims = tokens()
        .find_map(|tokens| text(&tokens.id_token))
        .and_then(jwt_claims)
        .unwrap_or_default();
    let email = tokens().find_map(|tokens| text(&tokens.id_token_email));

    let mut keys = LoginKeys::new("antigravity");
    keys.add("email", email.or(claims.email.as_deref()));
    keys.add("sub", claims.sub.as_deref());
    tokens().for_each(|tokens| keys.add("token", text(&tokens.refresh_token)));
    tokens().for_each(|tokens| keys.add("token", text(&tokens.access_token)));
    Some(keys)
}

/// Who an ID token names, trimmed; no `Debug`, because the email is private.
#[derive(Default)]
pub struct JwtClaims {
    pub email: Option<String>,
    pub sub: Option<String>,
}

/// Reads the claims without checking the signature: good for finding duplicates, never for trust.
pub fn jwt_claims(jwt: &str) -> Option<JwtClaims> {
    let payload = jwt_payload(jwt)?;
    let claims: IdClaims = serde_json::from_slice(&payload).ok()?;
    Some(JwtClaims {
        email: text(&claims.email).map(str::to_owned),
        sub: text(&claims.sub).map(str::to_owned),
    })
}

fn jwt_payload(jwt: &str) -> Option<Vec<u8>> {
    let mut parts = jwt.split('.');
    let (Some(_), Some(payload), Some(_), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()
}

/// The keys of one login, in the order they were added.
pub struct LoginKeys {
    provider: &'static str,
    found: Vec<UpstreamIdentity>,
}

impl LoginKeys {
    /// `provider` is the prefix of every key, one that [`Self::add`] knows kinds for.
    pub fn new(provider: &'static str) -> Self {
        Self {
            provider,
            found: Vec::new(),
        }
    }

    /// A missing or malformed value adds nothing, and neither does a key already there. Panics on an unlisted `name`.
    pub fn add(&mut self, name: &'static str, value: Option<&str>) {
        let kind = KINDS
            .iter()
            .find(|kind| kind.provider == self.provider && kind.name == name)
            .unwrap_or_else(|| panic!("{}-{name} is not a listed kind", self.provider));
        let Some(value) = value.and_then(|value| kind.form.encode(kind.provider, value)) else {
            return;
        };
        let identity = UpstreamIdentity {
            key: format!("{}-{}:{value}", kind.provider, kind.name),
            strength: kind.strength,
        };
        if !self.found.contains(&identity) {
            self.found.push(identity);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.found.is_empty()
    }

    pub fn into_vec(self) -> Vec<UpstreamIdentity> {
        self.found
    }
}

/// The first 32 hex digits of SHA-256 over `<provider>\0<value>`.
fn hash(provider: &str, value: &str) -> String {
    let digest = Sha256::new()
        .chain_update(provider)
        .chain_update([0])
        .chain_update(value)
        .finalize();
    digest[..HASH_HEX_DIGITS / 2]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests;
