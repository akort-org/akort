// SPDX-License-Identifier: AGPL-3.0-only
//! The installed providers as the wire carries them.

use akort_daemon_kernel::login_files::LoginStyle;
use akort_daemon_kernel::provider_catalog::{CAPABILITY_KEYS, CatalogEntry, ProviderMeta};
use akort_daemon_routing::routing::provider_port::AccountProviders;
use akort_proto::v1;

const MAX_DESCRIPTORS: usize = 32;
const MAX_KEY_BYTES: usize = 64;
const BADGE_CHARS: usize = 2;
const MAX_TEXT_BYTES: usize = 256;
const MAX_BLOCKER_BYTES: usize = 1024;

/// Blocking: a login blocker looks for the provider's CLI. A row outside the bounds is left out with a warning.
pub(crate) fn provider_descriptors(port: &dyn AccountProviders) -> Vec<v1::ProviderDescriptor> {
    let mut rows = Vec::new();
    for entry in port.catalog().entries() {
        let provider = entry.meta.account_key;
        if let Err(reason) = within_bounds(&entry.meta) {
            tracing::warn!(
                code = "provider_descriptor_refused",
                provider,
                reason,
                "provider not listed"
            );
            continue;
        }
        if rows.len() == MAX_DESCRIPTORS {
            tracing::warn!(
                code = "provider_descriptor_refused",
                provider,
                reason = "too many providers",
                "provider not listed"
            );
            continue;
        }
        let keyless_label = port.keyless(provider).map_or("", |entry| entry.label);
        if keyless_label.len() > MAX_TEXT_BYTES {
            tracing::warn!(
                code = "provider_descriptor_refused",
                provider,
                reason = "a text is too long",
                "provider not listed"
            );
            continue;
        }
        let mut blocker = port.login_blocker(provider).unwrap_or_default();
        blocker.truncate(blocker.floor_char_boundary(MAX_BLOCKER_BYTES));
        let mut row = descriptor(entry, blocker, keyless_label);
        if let Some(hooks) = &mut row.hooks {
            let style = port.login_style(provider);
            hooks.login_paste_code = matches!(style, Some(LoginStyle::PasteCode { .. }));
        }
        rows.push(row);
    }
    rows
}

fn within_bounds(meta: &ProviderMeta) -> Result<(), &'static str> {
    let is_key = |key: &str| {
        (1..=MAX_KEY_BYTES).contains(&key.len())
            && key
                .bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
    };
    if !is_key(meta.account_key) || !is_key(meta.harness_key) {
        return Err("a key is malformed");
    }
    if meta.badge.letters.chars().count() != BADGE_CHARS {
        return Err("the badge does not have two characters");
    }
    let texts = [
        meta.label,
        meta.account_label,
        meta.subscription.unwrap_or_default(),
        meta.terminal_command.unwrap_or_default(),
    ];
    let notes = meta.turn_notes.iter().map(|(_, note)| *note);
    if texts
        .into_iter()
        .chain(notes)
        .any(|text| text.len() > MAX_TEXT_BYTES)
    {
        return Err("a text is too long");
    }
    Ok(())
}

fn descriptor(
    entry: &CatalogEntry,
    login_blocker: String,
    keyless_label: &str,
) -> v1::ProviderDescriptor {
    let CatalogEntry {
        meta,
        capabilities,
        endpoint,
        ..
    } = entry;
    v1::ProviderDescriptor {
        provider_key: meta.account_key.to_owned(),
        harness_key: meta.harness_key.to_owned(),
        label: meta.label.to_owned(),
        account_label: meta.account_label.to_owned(),
        subscription: meta.subscription.unwrap_or_default().to_owned(),
        terminal_command: meta.terminal_command.unwrap_or_default().to_owned(),
        badge: Some(v1::ProviderBadge {
            letters: meta.badge.letters.to_owned(),
            fill_rgb: meta.badge.fill,
            edge_rgb: meta.badge.edge,
            text_rgb: meta.badge.text,
        }),
        hooks: Some(v1::ProviderHooks {
            auth_import: capabilities.auth_import(),
            identity: capabilities.identity(),
            browser_login: capabilities.browser_login(),
            // Clients offer a custom endpoint for it, which a provider that only runs through a CLIProxy does not take.
            endpoint: endpoint.is_some_and(|rules| rules.custom),
            isolated_home: capabilities.isolated_home(),
            endpoint_accepts_stored_key: endpoint.is_some_and(|rules| rules.accepts_stored_key),
            login_paste_code: false,
        }),
        turn_support: turn_support(meta),
        login_blocker,
        keyless_label: keyless_label.to_owned(),
    }
}

fn turn_support(meta: &ProviderMeta) -> Vec<v1::Capability> {
    let note = |key: &str| {
        let mut notes = meta.turn_notes.iter();
        notes
            .find(|(noted, _)| *noted == key)
            .map_or("", |(_, note)| *note)
    };
    CAPABILITY_KEYS
        .iter()
        .zip(meta.turn_support)
        .map(|(key, support)| v1::Capability {
            key: (*key).to_owned(),
            support: Some(support as i32),
            reason: note(key).to_owned(),
            ..Default::default()
        })
        .collect()
}

#[cfg(test)]
pub(super) mod tests;
