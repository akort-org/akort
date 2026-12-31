//! OpenCode `auth.json` import validation and deterministic upstream identity extraction.

use std::collections::BTreeMap;

use akort_accounts::upstream_identity::{LoginKeys, UpstreamIdentity, jwt_claims};
use akort_daemon_kernel::login_files::{
    CandidateFolder, LoginConflict, LoginFile, LoginFiles, LoginLayout, SideFile,
};
#[cfg(unix)]
use akort_providers::provider::DerivedLogin;
use akort_providers::provider::{AuthImport, IdentityExtractor};
use serde_json::{Map, Value};

pub(crate) const LOGIN_FILE: &str = "auth.json";
pub(crate) const INVALID_JSON_OBJECT: &str = "credential file must be a valid JSON object";
pub(crate) const MISSING_CREDENTIAL: &str = "opencode auth.json lacks a valid provider credential";
pub(crate) const INVALID_CREDENTIAL_ENTRY: &str =
    "opencode auth.json contains an invalid provider credential";

pub(crate) static LAYOUT: LoginLayout = LoginLayout {
    folder: &[".xdg", "data", "opencode"],
    files: &[LoginFile {
        name: LOGIN_FILE,
        max_bytes: 1024 * 1024,
    }],
};

pub(crate) static CANDIDATES: [CandidateFolder; 2] = [
    CandidateFolder::Fixed(&[".local", "share", "opencode"]),
    CandidateFolder::Fixed(&[".config", "opencode"]),
];

enum Credential {
    Api {
        key: String,
    },
    OAuth {
        access: String,
        refresh: String,
        account_id: Option<String>,
        enterprise_url: Option<String>,
    },
    WellKnown {
        key: String,
        token: String,
    },
}

pub(crate) fn encode_parts(parts: &[&str]) -> String {
    parts
        .iter()
        .map(|part| format!("{}:{part}", part.len()))
        .collect::<Vec<_>>()
        .join("|")
}

pub(crate) fn is_valid_provider_id(provider_id: &str) -> bool {
    !provider_id.is_empty()
        && provider_id == provider_id.trim()
        && !provider_id.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn required_non_blank_str<'a>(
    obj: &'a Map<String, Value>,
    name: &str,
) -> Result<&'a str, &'static str> {
    let raw = obj
        .get(name)
        .and_then(Value::as_str)
        .ok_or(INVALID_CREDENTIAL_ENTRY)?;
    if raw.trim().is_empty() {
        return Err(INVALID_CREDENTIAL_ENTRY);
    }
    Ok(raw)
}

fn optional_string_field(
    obj: &Map<String, Value>,
    name: &str,
) -> Result<Option<String>, &'static str> {
    match obj.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => Ok((!raw.trim().is_empty()).then(|| raw.clone())),
        Some(_) => Err(INVALID_CREDENTIAL_ENTRY),
    }
}

fn normalize_enterprise_scope(url: Option<&str>) -> String {
    let Some(trimmed) = url
        .map(|raw| raw.trim().trim_end_matches('/'))
        .filter(|s| !s.is_empty())
    else {
        return String::new();
    };
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return trimmed.to_ascii_lowercase();
    };
    let (authority, tail) = match rest.find(['/', '?', '#']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    format!(
        "{}://{}{tail}",
        scheme.to_ascii_lowercase(),
        authority.to_ascii_lowercase()
    )
}

fn parse_entry(value: &Value) -> Result<Credential, &'static str> {
    let obj = value.as_object().ok_or(INVALID_CREDENTIAL_ENTRY)?;
    let kind = obj
        .get("type")
        .and_then(Value::as_str)
        .ok_or(INVALID_CREDENTIAL_ENTRY)?;
    match kind {
        "api" => {
            let key = required_non_blank_str(obj, "key")?.to_owned();
            Ok(Credential::Api { key })
        }
        "oauth" => {
            let access = required_non_blank_str(obj, "access")?.to_owned();
            let refresh = required_non_blank_str(obj, "refresh")?.to_owned();
            if !obj
                .get("expires")
                .and_then(Value::as_f64)
                .is_some_and(f64::is_finite)
            {
                return Err(INVALID_CREDENTIAL_ENTRY);
            }
            let account_id = optional_string_field(obj, "accountId")?;
            let enterprise_url = optional_string_field(obj, "enterpriseUrl")?;
            Ok(Credential::OAuth {
                access,
                refresh,
                account_id,
                enterprise_url,
            })
        }
        "wellknown" => {
            let key = required_non_blank_str(obj, "key")?.to_owned();
            let token = required_non_blank_str(obj, "token")?.to_owned();
            Ok(Credential::WellKnown { key, token })
        }
        _ => Err(INVALID_CREDENTIAL_ENTRY),
    }
}

fn parse_entries(bytes: &[u8]) -> Result<BTreeMap<String, Credential>, &'static str> {
    let raw: BTreeMap<String, Value> =
        serde_json::from_slice(bytes).map_err(|_| INVALID_JSON_OBJECT)?;
    let mut entries = BTreeMap::new();
    for (provider_id, value) in raw {
        if !is_valid_provider_id(&provider_id) {
            return Err(INVALID_CREDENTIAL_ENTRY);
        }
        let entry = parse_entry(&value)?;
        entries.insert(provider_id, entry);
    }
    Ok(entries)
}

pub(crate) struct LoginAccount;

impl AuthImport for LoginAccount {
    fn layout(&self) -> &'static LoginLayout {
        &LAYOUT
    }

    fn candidates(&self) -> &'static [CandidateFolder] {
        &CANDIDATES
    }

    fn check(&self, files: &LoginFiles) -> Result<(), &'static str> {
        let bytes = files.get(LOGIN_FILE).ok_or(MISSING_CREDENTIAL)?;
        let entries = parse_entries(bytes)?;
        if entries.is_empty() {
            return Err(MISSING_CREDENTIAL);
        }
        Ok(())
    }

    #[cfg(unix)]
    fn derived(
        &self,
        folder: std::os::fd::BorrowedFd<'_>,
    ) -> Result<Option<DerivedLogin>, &'static str> {
        let login = crate::login_store::read_db_decided(folder).map_err(|error| {
            tracing::warn!(code = "opencode_login_unreadable", %error, "an OpenCode login could not be read");
            error.reason
        })?;
        Ok(login.map(|login| DerivedLogin {
            files: LoginFiles::new(
                login
                    .auth
                    .map(|bytes| (LOGIN_FILE, bytes.into()))
                    .into_iter()
                    .collect(),
            ),
            mark: login.mark,
        }))
    }
}

impl IdentityExtractor for LoginAccount {
    fn side_files(&self) -> &'static [SideFile] {
        &[]
    }

    fn identify(
        &self,
        files: &LoginFiles,
        _side: Option<&[u8]>,
    ) -> Result<Vec<UpstreamIdentity>, LoginConflict> {
        let Some(bytes) = files.get(LOGIN_FILE) else {
            return Ok(Vec::new());
        };
        let Ok(entries) = parse_entries(bytes) else {
            return Ok(Vec::new());
        };
        let mut acct_keys = Vec::new();
        let mut key_keys = Vec::new();
        let mut token_keys = Vec::new();
        for (pid, entry) in &entries {
            match entry {
                Credential::Api { key } => {
                    key_keys.push(encode_parts(&[pid, "api", key]));
                }
                Credential::WellKnown { key, token } => {
                    key_keys.push(encode_parts(&[pid, "wellknown", key, token]));
                }
                Credential::OAuth {
                    access,
                    refresh,
                    account_id,
                    enterprise_url,
                } => {
                    let scope = normalize_enterprise_scope(enterprise_url.as_deref());
                    if let Some(account_id) = account_id {
                        acct_keys.push(encode_parts(&[pid, &scope, "acct", account_id]));
                    } else if let Some(claims) = jwt_claims(access) {
                        if let Some(email) = claims.email {
                            let email = email.to_lowercase();
                            acct_keys.push(encode_parts(&[pid, &scope, "email", &email]));
                        } else if let Some(sub) = claims.sub {
                            acct_keys.push(encode_parts(&[pid, &scope, "sub", &sub]));
                        }
                    }
                    token_keys.push(encode_parts(&[pid, &scope, "oauth", refresh]));
                }
            }
        }
        let mut keys = LoginKeys::new("opencode");
        for encoded in &acct_keys {
            keys.add("acct", Some(encoded));
        }
        for encoded in &key_keys {
            keys.add("key", Some(encoded));
        }
        for encoded in &token_keys {
            keys.add("token", Some(encoded));
        }
        Ok(keys.into_vec())
    }
}
