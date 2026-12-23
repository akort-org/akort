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

/// The identity behind a CLI login. `credentials` is `.credentials.json`, `auth.json` or `antigravity-oauth-token`;
/// `account_file` is Claude's `.claude.json`. The JWT signature is not checked: this finds duplicates, it grants no trust.
pub fn upstream_identity(
    provider: &str,
    credentials: &[u8],
    account_file: Option<&[u8]>,
) -> Option<UpstreamIdentity> {
    match provider {
        "claude" => claude(credentials, account_file),
        "codex" => codex(credentials),
        "antigravity" => antigravity(credentials),
        _ => None,
    }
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
        let uuid = uuid::Uuid::try_parse(text(&self.account_uuid)?).ok()?;
        Some(uuid.hyphenated().to_string())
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

fn claude(credentials: &[u8], account_file: Option<&[u8]>) -> Option<UpstreamIdentity> {
    const PROVIDER: &str = "claude";
    let credentials: ClaudeCredentials = serde_json::from_slice(credentials).ok()?;
    let file: ClaudeAccountFile = account_file
        .and_then(|bytes| serde_json::from_slice(bytes).ok())
        .unwrap_or_default();
    let login = credentials.claude_ai_oauth.get();
    let accounts = [login.map(|login| &login.account), file.oauth_account.get()];
    let accounts = || accounts.into_iter().flatten();
    if let Some(uuid) = accounts().find_map(ClaudeAccount::uuid) {
        return account(format!("claude-acct:{uuid}"));
    }
    if let Some(email) = accounts().find_map(|account| text(&account.email_address)) {
        return account(hashed_email(PROVIDER, email));
    }
    let tokens = [login.map(|login| &login.tokens), Some(&credentials.top)];
    let tokens = || tokens.into_iter().flatten();
    if let Some(key) = tokens().find_map(|tokens| text(&tokens.api_key)) {
        return api_key(PROVIDER, key);
    }
    let value = tokens()
        .find_map(|tokens| text(&tokens.refresh_token))
        .or_else(|| tokens().find_map(|tokens| text(&tokens.access_token)))?;
    token(PROVIDER, value)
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

fn codex(credentials: &[u8]) -> Option<UpstreamIdentity> {
    const PROVIDER: &str = "codex";
    let auth: CodexAuth = serde_json::from_slice(credentials).ok()?;
    let tokens = auth.tokens.get();
    let payload = tokens
        .and_then(|tokens| text(&tokens.id_token))
        .and_then(jwt_payload);
    let claims: IdClaims = payload
        .as_deref()
        .and_then(|payload| serde_json::from_slice(payload).ok())
        .unwrap_or_default();
    if let Some(email) = text(&claims.email) {
        return account(hashed_email(PROVIDER, email));
    }
    if let Some(sub) = text(&claims.sub) {
        return account(format!("codex-sub:{}", hash(PROVIDER, sub)));
    }
    if let Some(workspace) = tokens
        .and_then(|tokens| text(&tokens.account_id))
        .filter(|id| id.len() <= MAX_WORKSPACE_ID_BYTES && id.bytes().all(|b| b.is_ascii_graphic()))
    {
        return account(format!("codex-acct:{}", workspace.to_ascii_lowercase()));
    }
    if let Some(key) = text(&auth.api_key) {
        return api_key(PROVIDER, key);
    }
    let tokens = tokens?;
    token(
        PROVIDER,
        text(&tokens.refresh_token).or_else(|| text(&tokens.access_token))?,
    )
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct AntigravityEmail<'a> {
    #[serde(borrow)]
    id_token_email: Field<'a>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct AntigravityToken<'a> {
    #[serde(borrow)]
    id_token_email: Field<'a>,
    #[serde(borrow)]
    token: Lenient<AntigravityEmail<'a>>,
}

fn antigravity(credentials: &[u8]) -> Option<UpstreamIdentity> {
    let file: AntigravityToken = serde_json::from_slice(credentials).ok()?;
    let email = text(&file.id_token_email).or_else(|| text(&file.token.get()?.id_token_email))?;
    account(hashed_email("antigravity", email))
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

fn account(key: String) -> Option<UpstreamIdentity> {
    let strength = IdentityStrength::Account;
    Some(UpstreamIdentity { key, strength })
}

fn api_key(provider: &str, value: &str) -> Option<UpstreamIdentity> {
    Some(UpstreamIdentity {
        key: format!("{provider}-key:{}", hash(provider, value)),
        strength: IdentityStrength::ApiKey,
    })
}

fn token(provider: &str, value: &str) -> Option<UpstreamIdentity> {
    Some(UpstreamIdentity {
        key: format!("{provider}-token:{}", hash(provider, value)),
        strength: IdentityStrength::Token,
    })
}

fn hashed_email(provider: &str, email: &str) -> String {
    format!("{provider}-email:{}", hash(provider, &email.to_lowercase()))
}

/// The first 32 hex digits of SHA-256 over `<provider>\0<value>`.
fn hash(provider: &str, value: &str) -> String {
    let digest = Sha256::new()
        .chain_update(provider)
        .chain_update([0])
        .chain_update(value)
        .finalize();
    digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests;
