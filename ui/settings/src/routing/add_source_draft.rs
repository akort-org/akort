//! Checks an "Add account" draft and turns it into the source that is sent.

use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddSourceDraft {
    pub source_id: String,
    pub harness_key: String,
    pub kind: v1::AccountSourceKind,
    pub label: String,
    pub upstream_identity: String,
    pub base_url: String,
    pub secret_scheme: Option<String>,
    pub secret_ref_override: String,
    /// The host's reference to the stored client key, never the key.
    pub client_key_ref: Option<String>,
    pub home_path: String,
}

/// Whether accounts added this way hold a management and a client key, which the host stores itself.
pub(super) fn holds_two_keys(kind: v1::AccountSourceKind, provider: &str) -> bool {
    kind == v1::AccountSourceKind::Cliproxy && akort_accounts::runs_through_cliproxy(provider)
}

fn single_path_component(value: &str) -> bool {
    let mut components = std::path::Path::new(value).components();
    matches!(
        (components.next(), components.next()),
        (Some(Component::Normal(part)), None) if part == value
    )
}

fn canonical_account_home(home_path: &str, harness_key: &str, source_id: &str) -> String {
    let trimmed = home_path.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let path = std::path::Path::new(trimmed);
    let tail: Vec<Component> = path.components().rev().take(3).collect();
    let tail_matches = tail.len() == 3
        && tail[0] == Component::Normal(source_id.as_ref())
        && tail[1] == Component::Normal(harness_key.as_ref())
        && tail[2] == Component::Normal("accounts".as_ref());
    if path.is_absolute() && !path.components().any(|c| c == Component::ParentDir) && tail_matches {
        trimmed.to_owned()
    } else {
        String::new()
    }
}

fn account_secret_scheme_label(scheme: Option<&str>) -> Result<Option<&'static str>, String> {
    let Some(raw) = scheme.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let lowered = raw.to_ascii_lowercase();
    match lowered.as_str() {
        "keychain" | "keychain:" => Ok(Some("keychain")),
        "vault" | "vault:" => Ok(Some("vault")),
        _ => {
            if raw.contains("://") || raw.contains(' ') || raw.starts_with("sk-") || raw.len() > 64
            {
                return Err(
                    "Secret must be a keychain: or vault: reference; paste raw API keys into the vault field."
                        .to_owned(),
                );
            }
            Err("Secret scheme must be keychain or vault; raw token strings are not stored on the source."
                .to_owned())
        }
    }
}

fn validate_source_base_url(url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("Enter the address.".to_owned());
    }
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .filter(|rest| !rest.is_empty())
        .ok_or_else(|| "The address must start with https:// or http://.".to_owned())?;
    if rest.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("The address must not contain whitespace or control characters.".to_owned());
    }
    if rest.contains(['@', '?', '#']) {
        return Err("The address must not carry userinfo, a query, or a fragment.".to_owned());
    }
    if trimmed.len() > 2_048 {
        return Err("The address is longer than 2048 bytes.".to_owned());
    }
    let authority = rest.split('/').next().unwrap_or_default();
    let valid_port = |port: &str| {
        (1..=5).contains(&port.len())
            && !port.starts_with('0')
            && port.bytes().all(|b| b.is_ascii_digit())
            && port.parse::<u16>().is_ok()
    };
    let valid_host_name = |host: &str| {
        let dns = host.strip_suffix('.').unwrap_or(host);
        !dns.is_empty()
            && dns.len() <= 253
            && dns.split('.').all(|label| {
                (1..=63).contains(&label.len())
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
    };
    let valid = match authority.strip_prefix('[') {
        Some(bracketed) => {
            let (host, after) = bracketed
                .split_once(']')
                .ok_or_else(|| "The address must be a plain host[:port].".to_owned())?;
            let ipv6 = host.bytes().all(|b| b.is_ascii_hexdigit() || b == b':')
                && host.parse::<std::net::Ipv6Addr>().is_ok();
            let port_ok = match after {
                "" => true,
                _ => after.strip_prefix(':').is_some_and(valid_port),
            };
            ipv6 && port_ok
        }
        None => {
            let (host, port) = match authority.split_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (authority, None),
            };
            valid_host_name(host) && port.is_none_or(valid_port)
        }
    };
    if valid {
        Ok(())
    } else {
        Err("The address must be a plain host[:port]; use https:// unless targeting loopback or a local gateway."
            .to_owned())
    }
}

/// Refuses an address the host could never route to, for a provider whose endpoint takes no key.
pub(super) fn ensure_usable_endpoint(
    provider: &v1::ProviderDescriptor,
    source: v1::AccountSource,
) -> Result<v1::AccountSource, String> {
    let hooks = akort_ui_session::providers::hooks(provider);
    let keyless = hooks.endpoint && !hooks.endpoint_accepts_stored_key;
    let is_custom = source.kind == Some(v1::AccountSourceKind::Custom as i32);
    let address = source.base_url.as_deref().unwrap_or_default();
    if keyless
        && is_custom
        && akort_accounts::endpoint_uri::local_v1_uri(address, "models").is_err()
    {
        return Err("Use an https address, or http on 127.0.0.1.".to_owned());
    }
    Ok(source)
}

fn resolve_secret_ref(
    draft: &AddSourceDraft,
    harness_key: &str,
    source_id: &str,
) -> Result<Option<String>, String> {
    let scheme = account_secret_scheme_label(draft.secret_scheme.as_deref())?;
    let override_ref = draft.secret_ref_override.trim();
    if override_ref.is_empty() {
        return Ok(scheme
            .map(|scheme| format!("{scheme}:akort/account/{harness_key}/{source_id}/api-key")));
    }
    let expected_keychain = format!("keychain:akort/account/{harness_key}/{source_id}/api-key");
    let expected_vault = format!("vault:akort/account/{harness_key}/{source_id}/api-key");
    if override_ref == expected_keychain || override_ref == expected_vault {
        return Ok(Some(override_ref.to_owned()));
    }
    let Some((ref_scheme, ref_name)) = override_ref.split_once(':') else {
        return Err(
            "Secret reference must use keychain: or vault:; raw token strings are never stored inline."
                .to_owned(),
        );
    };
    if ref_scheme != "keychain" && ref_scheme != "vault" {
        return Err(
            "Secret reference must use keychain: or vault:; raw token strings are never stored inline."
                .to_owned(),
        );
    }
    if ref_name.is_empty() || ref_name.chars().any(char::is_control) {
        return Err(
            "Secret reference must use keychain: or vault:; raw token strings are never stored inline."
                .to_owned(),
        );
    }
    let expected = format!("akort/account/{harness_key}/{source_id}/api-key");
    if ref_name != expected {
        return Err(format!(
            "Secret reference must be {ref_scheme}:akort/account/{harness_key}/{source_id}/api-key for this account."
        ));
    }
    Ok(Some(override_ref.to_owned()))
}

/// The checked id, name, identity and provider of a draft.
struct Named<'a> {
    source_id: &'a str,
    label: &'a str,
    upstream_identity: &'a str,
    harness_key: String,
}

fn check_names(draft: &AddSourceDraft) -> Result<Named<'_>, String> {
    let source_id = draft.source_id.trim();
    if !single_path_component(source_id) {
        return Err(
            "The short id can only have letters, digits, hyphens and underscores.".to_owned(),
        );
    }
    let label = draft.label.trim();
    if label.is_empty() {
        return Err("Enter a name for this account.".to_owned());
    }
    let upstream_identity = draft.upstream_identity.trim();
    if upstream_identity.is_empty() {
        return Err("Enter who this account is signed in as.".to_owned());
    }
    if upstream_identity.len() > 256 {
        return Err("The signed-in name is longer than 256 bytes.".to_owned());
    }
    let harness_key = normalize_account_harness(&draft.harness_key);
    if harness_key.is_empty() {
        return Err("Pick a provider first.".to_owned());
    }
    Ok(Named {
        source_id,
        label,
        upstream_identity,
        harness_key,
    })
}

/// What can be said against a proxy draft before its keys are stored.
pub(super) fn check_before_keys(draft: &AddSourceDraft) -> Result<(), String> {
    check_names(draft)?;
    validate_source_base_url(&draft.base_url)
}

pub fn build_new_account_source(
    draft: &AddSourceDraft,
    next_priority: u32,
) -> Result<v1::AccountSource, String> {
    let Named {
        source_id,
        label,
        upstream_identity,
        harness_key,
    } = check_names(draft)?;
    let client_key_ref = match holds_two_keys(draft.kind, &harness_key) {
        true => draft.client_key_ref.clone(),
        false => None,
    };

    let (refresh_owner, base_url, secret_ref, home_path) = match draft.kind {
        v1::AccountSourceKind::Local => {
            if draft.home_path.trim().is_empty() {
                return Err(format!(
                    "Enter the full path of the sign-in folder. It ends in accounts/{harness_key}/{source_id}."
                ));
            }
            let home = canonical_account_home(&draft.home_path, &harness_key, source_id);
            if home.is_empty() {
                return Err(format!(
                    "The folder must be a full path ending in accounts/{harness_key}/{source_id}, without \"..\"."
                ));
            }
            (
                v1::AccountRefreshOwner::LocalHarness,
                None,
                None,
                Some(home),
            )
        }
        v1::AccountSourceKind::Cliproxy => {
            validate_source_base_url(&draft.base_url)?;
            let secret_ref =
                resolve_secret_ref(draft, &harness_key, source_id)?.ok_or_else(|| {
                    "Choose where the secret is kept, or enter a keychain: or vault: reference."
                        .to_owned()
                })?;
            if client_key_ref.is_none() && holds_two_keys(draft.kind, &harness_key) {
                return Err("Paste the client API key first.".to_owned());
            }
            (
                v1::AccountRefreshOwner::Cliproxy,
                Some(draft.base_url.trim().to_owned()),
                Some(secret_ref),
                None,
            )
        }
        v1::AccountSourceKind::Custom => {
            validate_source_base_url(&draft.base_url)?;
            let secret_ref = resolve_secret_ref(draft, &harness_key, source_id)?;
            (
                v1::AccountRefreshOwner::None,
                Some(draft.base_url.trim().to_owned()),
                secret_ref,
                None,
            )
        }
    };

    Ok(v1::AccountSource {
        r#ref: Some(v1::Ref {
            kind: "account_sources".to_owned(),
            id: source_id.to_owned(),
            revision: 1,
            environment_id: String::new(),
        }),
        kind: Some(draft.kind as i32),
        harness_key,
        label: label.to_owned(),
        priority: next_priority,
        enabled: true,
        base_url,
        secret_ref,
        upstream_identity: upstream_identity.to_owned(),
        refresh_owner: Some(refresh_owner as i32),
        home_path,
        generation: 1,
        client_key_ref,
    })
}
