use std::path::Path;

use akort_client::{StoreSnapshot, v1};
use akort_proto::onboarding::{normalize_account_slug_hint, validate_account_slug};

use super::catalog::{
    BUILTIN_PROVIDERS, ISOLATED_CLI_LOGIN_HINT, NamedSubscription, ProviderEntry, alloc_uid,
    base_entry, mk_sub, supports_local_credential_import,
};
use super::catalog_ops::validate_custom_v1_url;

const MAX_AUTH_FILE_BYTES: u64 = 1024 * 1024;

fn harness_is_connected(snapshot: &StoreSnapshot, key: &str) -> bool {
    snapshot.harnesses.values().any(|h| {
        (h.harness_key == key || h.adapter_key == key)
            && h.connection == Some(v1::HarnessConnection::Connected as i32)
    })
}

fn has_usable_json_auth_file(dir: &Path, filename: &str) -> bool {
    let Ok(dir_meta) = std::fs::symlink_metadata(dir) else {
        return false;
    };
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return false;
    }
    let file = dir.join(filename);
    let Ok(meta) = std::fs::symlink_metadata(&file) else {
        return false;
    };
    if meta.file_type().is_symlink()
        || !meta.is_file()
        || meta.len() == 0
        || meta.len() > MAX_AUTH_FILE_BYTES
    {
        return false;
    }
    let Ok(bytes) = std::fs::read(&file) else {
        return false;
    };
    matches!(
        serde_json::from_slice::<serde_json::Value>(&bytes),
        Ok(serde_json::Value::Object(map)) if !map.is_empty()
    )
}

fn probe_auth_dir(
    home: Option<&Path>,
    rel: &str,
    files: &[&str],
    hint: &str,
    allow_import: bool,
) -> Option<(String, Option<String>)> {
    let dir = home?.join(rel);
    if !files.iter().any(|f| has_usable_json_auth_file(&dir, f)) {
        return None;
    }
    let import_path = allow_import.then(|| dir.to_string_lossy().into_owned());
    Some((hint.to_owned(), import_path))
}

fn probe_dir(home: Option<&Path>, rel: &str, hint: &str) -> Option<(String, Option<String>)> {
    let path = home?.join(rel);
    path.is_dir().then(|| (hint.to_owned(), None))
}

pub(super) fn normalize_ollama_host(raw: &str) -> Option<(String, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let with_scheme = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_owned()
    } else {
        format!("http://{trimmed}")
    };
    let clean = with_scheme.trim_end_matches('/');
    let url = if clean.ends_with("/v1") {
        clean.to_owned()
    } else {
        format!("{clean}/v1")
    };
    let validated = validate_custom_v1_url(&url).ok()?;
    let label = validated
        .strip_prefix("https://")
        .or_else(|| validated.strip_prefix("http://"))
        .unwrap_or(&validated)
        .split('/')
        .next()
        .unwrap_or(&validated)
        .to_owned();
    Some((validated, label))
}

fn slug_for_existing_source(provider_key: Option<&str>, src: &v1::AccountSource) -> String {
    if let (Some(key), Some(id)) = (provider_key, src.r#ref.as_ref().map(|r| r.id.as_str()))
        && let Some(suffix) = id.strip_prefix(&format!("{key}-"))
        && validate_account_slug(suffix).is_ok()
    {
        return suffix.to_owned();
    }
    normalize_account_slug_hint(&src.label)
}

pub fn probe_local_providers_in(
    home: Option<&Path>,
    snapshot: &StoreSnapshot,
    next_uid: &mut u64,
) -> Vec<ProviderEntry> {
    let ollama_host = std::env::var("OLLAMA_HOST").ok();
    probe_local_providers_with_env(home, ollama_host.as_deref(), snapshot, next_uid)
}

pub(super) fn probe_local_providers_with_env(
    home: Option<&Path>,
    ollama_host: Option<&str>,
    snapshot: &StoreSnapshot,
    next_uid: &mut u64,
) -> Vec<ProviderEntry> {
    let mut entries: Vec<ProviderEntry> = BUILTIN_PROVIDERS.iter().map(base_entry).collect();
    for entry in &mut entries {
        let probe = match entry.id.as_str() {
            "claude" => probe_auth_dir(
                home,
                ".claude",
                &[".credentials.json"],
                "from ~/.claude",
                true,
            ),
            "antigravity" => probe_auth_dir(
                home,
                ".antigravity",
                &["auth.json", "credentials.json"],
                ISOLATED_CLI_LOGIN_HINT,
                false,
            )
            .or_else(|| {
                probe_auth_dir(
                    home,
                    ".config/antigravity",
                    &["auth.json", "credentials.json"],
                    ISOLATED_CLI_LOGIN_HINT,
                    false,
                )
            }),
            "codex" => probe_auth_dir(home, ".codex", &["auth.json"], "from ~/.codex", true),
            "opencode" => probe_auth_dir(
                home,
                ".local/share/opencode",
                &["auth.json"],
                ISOLATED_CLI_LOGIN_HINT,
                false,
            )
            .or_else(|| {
                probe_auth_dir(
                    home,
                    ".config/opencode",
                    &["auth.json"],
                    ISOLATED_CLI_LOGIN_HINT,
                    false,
                )
            }),
            "local_v1" => ollama_host
                .and_then(normalize_ollama_host)
                .map(|(url, label)| {
                    entry.base_url = Some(url);
                    entry.endpoint_label = Some(label.clone());
                    (label, None)
                })
                .or_else(|| {
                    home.is_some_and(|h| h.join(".ollama").is_dir())
                        .then(|| ("localhost:11434".to_owned(), None))
                }),
            "cursor" => probe_dir(home, ".cursor", "Found session in ~/.cursor"),
            _ => None,
        };

        let mut existing: Vec<&v1::AccountSource> = snapshot
            .account_sources
            .values()
            .filter(|src| Some(src.harness_key.as_str()) == entry.account_provider_key)
            .collect();
        existing.sort_by(|a, b| {
            let aid = a.r#ref.as_ref().map(|r| r.id.as_str()).unwrap_or("");
            let bid = b.r#ref.as_ref().map(|r| r.id.as_str()).unwrap_or("");
            a.priority.cmp(&b.priority).then_with(|| aid.cmp(bid))
        });

        let live_connected = entry
            .account_provider_key
            .is_some_and(|k| harness_is_connected(snapshot, k));
        let supported = entry.is_supported();
        let can_copy = supports_local_credential_import(entry.account_provider_key);

        if let Some((hint, import_path)) = probe {
            entry.detected = true;
            entry.detected_hint = Some(hint.clone());
            entry.import_source_path = if can_copy { import_path } else { None };
            if supported {
                entry.checked = true;
                let mut sub = mk_sub(
                    next_uid,
                    entry.default_slug,
                    if can_copy || entry.base_url.is_some() {
                        &hint
                    } else {
                        ISOLATED_CLI_LOGIN_HINT
                    },
                    can_copy && entry.import_source_path.is_some(),
                );
                sub.base_url = entry.base_url.clone();
                entry.subs.push(sub);
            }
        } else if supported && (live_connected || !existing.is_empty()) {
            entry.detected = true;
            entry.checked = true;
            entry.detected_hint = Some("Connected in daemon".to_owned());
        }

        for src in existing {
            let slug = slug_for_existing_source(entry.account_provider_key, src);
            let account_id = src
                .r#ref
                .as_ref()
                .map(|r| r.id.clone())
                .filter(|id| !id.is_empty());
            if let Some(sub) = entry.subs.iter_mut().find(|s| {
                (account_id.is_some() && s.existing_account_id == account_id) || s.slug == slug
            }) {
                sub.existing_account_id = account_id;
                sub.home_path = src.home_path.clone();
                sub.base_url = src.base_url.clone().or_else(|| sub.base_url.clone());
                sub.origin_tag = "Existing account".to_owned();
                sub.import_from_detected = false;
            } else {
                entry.subs.push(NamedSubscription {
                    uid: alloc_uid(next_uid),
                    slug,
                    origin_tag: "Existing account".to_owned(),
                    import_from_detected: false,
                    existing_account_id: account_id,
                    home_path: src.home_path.clone(),
                    base_url: src.base_url.clone(),
                });
            }
        }
        if supported && entry.checked && entry.subs.is_empty() {
            let origin = if entry.base_url.is_some() {
                entry.endpoint_label.as_deref().unwrap_or("local endpoint")
            } else if can_copy {
                "OAuth ready"
            } else {
                ISOLATED_CLI_LOGIN_HINT
            };
            let mut sub = mk_sub(next_uid, entry.default_slug, origin, false);
            sub.base_url = entry.base_url.clone();
            entry.subs.push(sub);
        }
    }
    entries
}
