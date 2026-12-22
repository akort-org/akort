use std::collections::HashSet;

use akort_client::v1;
use akort_proto::onboarding::{provider_account_id, validate_account_slug};
use gpui::Context;

use crate::session::{DesktopSession, OnboardingStep};

use super::catalog::{
    ISOLATED_CLI_LOGIN_HINT, NamedSubscription, ProviderEntry, alloc_uid,
    supports_local_credential_import,
};
use super::probe::{catalog_ready, require_catalog};
use super::state::{ProviderFilter, ui_state};

pub(super) fn next_unique_slug_for(subs: &[NamedSubscription], default_first: &str) -> String {
    if subs.is_empty() {
        return default_first.to_owned();
    }
    for candidate in ["work", "team", "personal", "primary"] {
        if !subs.iter().any(|s| s.slug == candidate) {
            return candidate.to_owned();
        }
    }
    for n in 2..=99 {
        let candidate = format!("sub-{n}");
        if !subs.iter().any(|s| s.slug == candidate) {
            return candidate;
        }
    }
    format!("sub-{}", subs.len() + 1)
}

pub fn validate_custom_v1_url(raw: &str) -> Result<String, &'static str> {
    let trimmed = raw.trim();
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .filter(|r| !r.is_empty())
        .ok_or("Base URL must start with http:// or https://")?;
    if rest.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("Base URL must not contain whitespace or control characters");
    }
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') || trimmed.contains(['?', '#']) {
        return Err("Base URL must use a plain host[:port] without userinfo, query, or fragment");
    }
    Ok(trimmed.to_owned())
}

pub(super) fn validate_selected_accounts(providers: &[ProviderEntry]) -> Result<usize, String> {
    let mut total = 0usize;
    let mut seen_provider_ids: HashSet<String> = HashSet::new();
    for provider in providers.iter().filter(|p| p.checked && p.is_supported()) {
        if provider.subs.is_empty() {
            return Err(format!(
                "{}: add at least one named account",
                provider.display_name
            ));
        }
        if provider.is_custom_v1 {
            let url = provider.base_url.as_deref().unwrap_or("");
            validate_custom_v1_url(url)
                .map_err(|err| format!("{}: {err}", provider.display_name))?;
        }
        let mut local_slugs: HashSet<&str> = HashSet::new();
        for sub in &provider.subs {
            validate_account_slug(&sub.slug)
                .map_err(|err| format!("{} (`{}`): {err}", provider.display_name, sub.slug))?;
            if !local_slugs.insert(sub.slug.as_str()) {
                return Err(format!(
                    "{}: duplicate account name `{}`",
                    provider.display_name, sub.slug
                ));
            }
            if let Some(key) = provider.account_provider_key {
                let id = match &sub.existing_account_id {
                    Some(existing) if !existing.is_empty() => existing.clone(),
                    _ => provider_account_id(key, &sub.slug)
                        .map_err(|err| format!("{}: {err}", provider.display_name))?,
                };
                if !seen_provider_ids.insert(id.clone()) {
                    return Err(format!("Duplicate account id `{id}` across endpoints"));
                }
            }
            total += 1;
        }
    }
    Ok(total)
}

pub(super) fn filtered_provider_indices(
    providers: &[ProviderEntry],
    filter: ProviderFilter,
    query: &str,
) -> Vec<usize> {
    let q = query.trim().to_ascii_lowercase();
    providers
        .iter()
        .enumerate()
        .filter(|(_, p)| match filter {
            ProviderFilter::All => true,
            ProviderFilter::Detected => p.detected,
            ProviderFilter::Other => !p.detected,
        })
        .filter(|(_, p)| {
            q.is_empty()
                || p.display_name.to_ascii_lowercase().contains(&q)
                || p.id.to_ascii_lowercase().contains(&q)
                || p.glyph.to_ascii_lowercase().contains(&q)
                || p.subs
                    .iter()
                    .any(|s| s.slug.to_ascii_lowercase().contains(&q))
        })
        .map(|(idx, _)| idx)
        .collect()
}

pub fn set_provider_filter(filter: ProviderFilter) {
    ui_state().lock().provider_filter = filter;
}

pub fn set_provider_search_query(query: &str) {
    ui_state().lock().provider_search_query = query.to_owned();
}

pub fn filtered_provider_ids(session: &DesktopSession) -> Vec<String> {
    if !catalog_ready(session) {
        return Vec::new();
    }
    let st = ui_state().lock();
    filtered_provider_indices(&st.providers, st.provider_filter, &st.provider_search_query)
        .into_iter()
        .map(|i| st.providers[i].id.clone())
        .collect()
}

pub fn toggle_provider_checked(session: &DesktopSession, provider_id: &str) -> bool {
    if !catalog_ready(session) {
        return false;
    }
    let mut st = ui_state().lock();
    let mut uid = st.next_sub_uid;
    let Some(p) = st.providers.iter_mut().find(|p| p.id == provider_id) else {
        return false;
    };
    if !p.is_supported() {
        p.checked = false;
        return false;
    }
    p.checked = !p.checked;
    if p.checked && p.subs.is_empty() {
        let slug = next_unique_slug_for(&p.subs, p.default_slug);
        let can_copy = supports_local_credential_import(p.account_provider_key);
        let origin = if p.base_url.is_some() {
            p.detected_hint
                .clone()
                .or_else(|| p.endpoint_label.clone())
                .unwrap_or_else(|| "local endpoint".to_owned())
        } else if can_copy {
            p.detected_hint
                .clone()
                .unwrap_or_else(|| "OAuth ready".to_owned())
        } else {
            ISOLATED_CLI_LOGIN_HINT.to_owned()
        };
        let from_detected = can_copy && p.import_source_path.is_some();
        let base_url = p.base_url.clone();
        p.subs.push(NamedSubscription {
            uid: alloc_uid(&mut uid),
            slug,
            origin_tag: origin,
            import_from_detected: from_detected,
            existing_account_id: None,
            home_path: None,
            base_url,
        });
    }
    let checked = p.checked;
    st.next_sub_uid = uid;
    checked
}

pub fn add_named_sub_for_provider(
    session: &DesktopSession,
    provider_id: &str,
    explicit_slug: Option<&str>,
) -> Result<(u64, String), String> {
    require_catalog(session)?;
    let mut st = ui_state().lock();
    let mut uid = st.next_sub_uid;
    let Some(p) = st.providers.iter_mut().find(|p| p.id == provider_id) else {
        return Err(format!("Unknown provider `{provider_id}`"));
    };
    if !p.is_supported() {
        return Err(format!(
            "{} is not yet supported directly — use + Custom /v1 if it exposes an OpenAI-compatible endpoint",
            p.display_name
        ));
    }
    let slug = match explicit_slug {
        Some(raw) => validate_account_slug(raw).map_err(str::to_owned)?,
        None => next_unique_slug_for(&p.subs, p.default_slug),
    };
    if p.subs.iter().any(|s| s.slug == slug) {
        return Err(format!("Duplicate slug `{slug}` for {}", p.display_name));
    }
    p.checked = true;
    let sub_uid = alloc_uid(&mut uid);
    let can_copy = supports_local_credential_import(p.account_provider_key);
    let base_url = p.base_url.clone();
    p.subs.push(NamedSubscription {
        uid: sub_uid,
        slug: slug.clone(),
        origin_tag: if p.base_url.is_some() {
            "local endpoint".to_owned()
        } else if can_copy {
            "OAuth ready".to_owned()
        } else {
            ISOLATED_CLI_LOGIN_HINT.to_owned()
        },
        import_from_detected: false,
        existing_account_id: None,
        home_path: None,
        base_url,
    });
    st.next_sub_uid = uid;
    Ok((sub_uid, slug))
}

pub(super) fn remove_named_sub_for_provider(provider_id: &str, sub_uid: u64) {
    let mut st = ui_state().lock();
    if let Some(p) = st.providers.iter_mut().find(|p| p.id == provider_id)
        && p.subs.len() > 1
    {
        p.subs.retain(|s| s.uid != sub_uid);
        if st.editing_sub.as_ref() == Some(&(provider_id.to_owned(), sub_uid)) {
            st.editing_sub = None;
        }
    }
}

pub fn set_named_sub_slug(
    session: &DesktopSession,
    provider_id: &str,
    sub_index: usize,
    raw_slug: &str,
) -> Result<(), String> {
    require_catalog(session)?;
    let mut st = ui_state().lock();
    let Some(p) = st.providers.iter_mut().find(|p| p.id == provider_id) else {
        return Err(format!("Unknown provider `{provider_id}`"));
    };
    let Some(sub) = p.subs.get_mut(sub_index) else {
        return Err("Subscription index out of bounds".to_owned());
    };
    if sub.slug != raw_slug {
        sub.existing_account_id = None;
        sub.home_path = None;
    }
    sub.slug = raw_slug.to_owned();
    validate_account_slug(raw_slug)
        .map(|_| ())
        .map_err(str::to_owned)
}

pub fn add_custom_v1_provider(
    session: &DesktopSession,
    raw_slug: &str,
    raw_url: &str,
) -> Result<String, String> {
    require_catalog(session)?;
    let slug = validate_account_slug(raw_slug.trim()).map_err(str::to_owned)?;
    let url = validate_custom_v1_url(raw_url).map_err(str::to_owned)?;
    let account_id = provider_account_id("local_v1", &slug).map_err(str::to_owned)?;
    let mut st = ui_state().lock();
    let conflict = st.providers.iter().any(|p| {
        p.account_provider_key == Some("local_v1") && p.subs.iter().any(|s| s.slug == slug)
    });
    if conflict {
        return Err(format!("Endpoint name `{slug}` already exists"));
    }
    let mut uid = st.next_sub_uid;
    let sub_uid = alloc_uid(&mut uid);
    let host_label = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(&url)
        .split('/')
        .next()
        .unwrap_or(&url)
        .to_owned();
    st.providers.push(ProviderEntry {
        id: format!("custom-v1-{sub_uid}"),
        account_provider_key: Some("local_v1"),
        display_name: format!("Custom /v1 · {slug}"),
        glyph: "V1".to_owned(),
        glyph_palette: (0x1D1E42, 0x343778, 0xA5B4FC),
        path_segment: "local_v1".to_owned(),
        default_slug: "custom",
        detected: false,
        detected_hint: Some(host_label.clone()),
        import_source_path: None,
        base_url: Some(url.clone()),
        endpoint_label: Some(host_label),
        checked: true,
        is_custom_v1: true,
        subs: vec![NamedSubscription {
            uid: sub_uid,
            slug,
            origin_tag: "custom /v1".to_owned(),
            import_from_detected: false,
            existing_account_id: None,
            home_path: None,
            base_url: Some(url),
        }],
    });
    st.next_sub_uid = uid;
    st.custom_v1_open = false;
    st.custom_v1_error = None;
    Ok(account_id)
}

pub fn validate_selected_onboarding_accounts(session: &DesktopSession) -> Result<usize, String> {
    require_catalog(session)?;
    let st = ui_state().lock();
    validate_selected_accounts(&st.providers)
}

pub(super) fn build_onboarding_account_batch(
    session: &DesktopSession,
) -> Result<Vec<(String, v1::AccountSource, Option<String>)>, String> {
    require_catalog(session)?;
    let providers = ui_state().lock().providers.clone();
    validate_selected_accounts(&providers)?;

    let env_id = session.snapshot.environment_id.clone();
    let mut next_priority = session
        .snapshot
        .account_sources
        .values()
        .map(|s| s.priority)
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    let mut batch = Vec::new();

    for provider in providers.iter().filter(|p| p.checked && p.is_supported()) {
        let Some(provider_key) = provider.account_provider_key else {
            continue;
        };
        let can_copy = supports_local_credential_import(Some(provider_key));
        for sub in &provider.subs {
            if let Some(existing_id) = sub.existing_account_id.as_deref()
                && session.snapshot.account_sources.contains_key(existing_id)
            {
                continue;
            }
            let account_id = provider_account_id(provider_key, &sub.slug).map_err(str::to_owned)?;
            let upstream_identity = format!("local:{provider_key}:{}", sub.slug);
            let already_exists = session.snapshot.account_sources.contains_key(&account_id)
                || session.snapshot.account_sources.values().any(|existing| {
                    existing.harness_key == provider_key
                        && existing.upstream_identity == upstream_identity
                });
            if already_exists {
                continue;
            }
            let effective_url = sub.base_url.clone().or_else(|| provider.base_url.clone());
            let (kind, refresh_owner, base_url, import_path) = if let Some(url) = effective_url {
                (
                    v1::AccountSourceKind::Custom,
                    v1::AccountRefreshOwner::None,
                    Some(url),
                    None,
                )
            } else {
                (
                    v1::AccountSourceKind::Local,
                    v1::AccountRefreshOwner::LocalHarness,
                    None,
                    (can_copy && sub.import_from_detected)
                        .then(|| provider.import_source_path.clone())
                        .flatten(),
                )
            };
            let label = format!("{}/{}", provider.display_name, sub.slug);
            let source = v1::AccountSource {
                r#ref: Some(v1::Ref {
                    kind: "account_sources".to_owned(),
                    id: account_id,
                    revision: 1,
                    environment_id: env_id.clone(),
                }),
                kind: Some(kind as i32),
                harness_key: provider_key.to_owned(),
                label: sub.slug.clone(),
                priority: next_priority,
                enabled: true,
                base_url,
                secret_ref: None,
                upstream_identity,
                refresh_owner: Some(refresh_owner as i32),
                home_path: sub.home_path.clone(),
                generation: 1,
            };
            next_priority = next_priority.saturating_add(1);
            batch.push((label, source, import_path));
        }
    }
    Ok(batch)
}

pub fn import_selected_onboarding_accounts_with_advance(
    session: &mut DesktopSession,
    advance_on_success: Option<OnboardingStep>,
    cx: &mut Context<DesktopSession>,
) -> Result<usize, String> {
    let batch = build_onboarding_account_batch(session)?;
    let count = batch.len();
    session.add_named_account_sources_batch(batch, advance_on_success, cx);
    Ok(count)
}

pub fn import_selected_onboarding_accounts(
    session: &mut DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> Result<usize, String> {
    import_selected_onboarding_accounts_with_advance(session, None, cx)
}
