//! OpenCode `auth.json` import validation and deterministic upstream identity extraction.

use std::collections::BTreeMap;

use akort_daemon_kernel::login_files::{
    CandidateFolder, LoginConflict, LoginFile, LoginFiles, LoginLayout, SideFile,
};
use akort_proto::upstream_identity::{LoginKeys, UpstreamIdentity, jwt_claims};
use akort_providers::provider::{AuthImport, IdentityExtractor};
use serde_json::{Map, Value};

pub(crate) const LOGIN_FILE: &str = "auth.json";
pub(crate) const INVALID_JSON_OBJECT: &str = "credential file must be a valid JSON object";
pub(crate) const MISSING_CREDENTIAL: &str = "opencode auth.json lacks a valid provider credential";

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
        access: Option<String>,
        refresh: Option<String>,
        account_id: Option<String>,
    },
    WellKnown {
        key: String,
        token: String,
    },
}

fn trimmed_str(value: &Value) -> Option<&str> {
    let text = value.as_str()?.trim();
    (!text.is_empty()).then_some(text)
}

fn optional_string_field(obj: &Map<String, Value>, name: &str) -> Result<Option<String>, ()> {
    match obj.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            Ok((!trimmed.is_empty()).then(|| trimmed.to_owned()))
        }
        Some(_) => Err(()),
    }
}

fn parse_entry(value: &Value) -> Option<Credential> {
    let obj = value.as_object()?;
    match obj.get("type")?.as_str()? {
        "api" => {
            let key = trimmed_str(obj.get("key")?)?.to_owned();
            Some(Credential::Api { key })
        }
        "oauth" => {
            if let Some(expires) = obj.get("expires")
                && !expires.is_number()
            {
                return None;
            }
            let account_id = optional_string_field(obj, "accountId").ok()?;
            let _enterprise_url = optional_string_field(obj, "enterpriseUrl").ok()?;
            let access = obj.get("access").and_then(trimmed_str).map(str::to_owned);
            let refresh = obj.get("refresh").and_then(trimmed_str).map(str::to_owned);
            if access.is_none() && refresh.is_none() {
                return None;
            }
            Some(Credential::OAuth {
                access,
                refresh,
                account_id,
            })
        }
        "wellknown" => {
            let key = trimmed_str(obj.get("key")?)?.to_owned();
            let token = trimmed_str(obj.get("token")?)?.to_owned();
            Some(Credential::WellKnown { key, token })
        }
        _ => None,
    }
}

fn parse_entries(bytes: &[u8]) -> Result<BTreeMap<String, Credential>, &'static str> {
    let raw: BTreeMap<String, Value> =
        serde_json::from_slice(bytes).map_err(|_| INVALID_JSON_OBJECT)?;
    let mut entries = BTreeMap::new();
    for (provider_id, value) in raw {
        let pid = provider_id.trim();
        if pid.is_empty() {
            continue;
        }
        if let Some(entry) = parse_entry(&value) {
            entries.insert(pid.to_owned(), entry);
        }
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
        let mut acct_parts = Vec::new();
        let mut key_parts = Vec::new();
        let mut token_parts = Vec::new();
        for (pid, entry) in &entries {
            match entry {
                Credential::Api { key } => {
                    key_parts.push(format!("{pid}\0api\0{key}"));
                }
                Credential::WellKnown { key, token } => {
                    key_parts.push(format!("{pid}\0wellknown\0{key}\0{token}"));
                }
                Credential::OAuth {
                    access,
                    refresh,
                    account_id,
                } => {
                    if let Some(account_id) = account_id {
                        acct_parts.push(format!("{pid}\0acct\0{account_id}"));
                    } else if let Some(claims) = access.as_deref().and_then(jwt_claims) {
                        if let Some(email) = claims.email {
                            acct_parts.push(format!("{pid}\0email\0{}", email.to_lowercase()));
                        } else if let Some(sub) = claims.sub {
                            acct_parts.push(format!("{pid}\0sub\0{sub}"));
                        }
                    }
                    if let Some(tok) = refresh.as_deref().or(access.as_deref()) {
                        token_parts.push(format!("{pid}\0oauth\0{tok}"));
                    }
                }
            }
        }
        let mut keys = LoginKeys::new("opencode");
        if !acct_parts.is_empty() {
            keys.add("acct", Some(&acct_parts.join("\x1f")));
        }
        if !key_parts.is_empty() {
            keys.add("key", Some(&key_parts.join("\x1f")));
        }
        if !token_parts.is_empty() {
            keys.add("token", Some(&token_parts.join("\x1f")));
        }
        Ok(keys.into_vec())
    }
}
