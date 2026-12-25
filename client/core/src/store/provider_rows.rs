//! The providers a host offers and the logins it found, checked again on this side before anyone reads them.

use std::sync::Arc;

use super::{Inner, State, account_provider};
use crate::{ClientError, v1};

const MAX_DESCRIPTORS: usize = 32;
const MAX_KEY_BYTES: usize = 64;
const BADGE_LETTERS: usize = 2;
const MAX_TEXT_BYTES: usize = 256;
const MAX_LOGIN_BLOCKER_BYTES: usize = 1024;
const MAX_RGB: u32 = 0xFF_FFFF;
const MAX_LOGINS: usize = 64;
const MAX_ISSUES: usize = 64;
const MAX_LOGIN_KEYS: usize = 16;
const MAX_REASON_BYTES: usize = 512;
const MAX_SOURCE_PATH_BYTES: usize = akort_proto::MAX_ACCOUNT_HOME_PATH_BYTES;

/// Orders listings apart from the account rows, which a scan or a later page must not outdate.
const GENERATION_KEY: &str = "provider_listing";

/// What the host said about its providers.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum ProviderListing {
    #[default]
    Unloaded,
    /// The host runs an Akort that does not list its providers.
    HostTooOld,
    /// This device may not manage accounts on the host.
    Denied,
    Ready {
        /// In display order.
        providers: Arc<[v1::ProviderDescriptor]>,
        /// Malformed rows that were left out.
        dropped: usize,
    },
}

impl ProviderListing {
    /// Empty unless `Ready`.
    pub fn providers(&self) -> &[v1::ProviderDescriptor] {
        match self {
            Self::Ready { providers, .. } => providers,
            Self::Unloaded | Self::HostTooOld | Self::Denied => &[],
        }
    }

    /// The provider with this provider or harness key, in either spelling of the local one.
    pub fn find(&self, key: &str) -> Option<&v1::ProviderDescriptor> {
        let key = account_provider(key);
        let providers = self.providers();
        providers
            .iter()
            .find(|row| account_provider(&row.provider_key) == key)
            .or_else(|| {
                providers
                    .iter()
                    .find(|row| account_provider(&row.harness_key) == key)
            })
    }

    /// What the first page of account sources says; `None` when its error says nothing about providers.
    pub(super) fn of_first_page(
        answer: Result<Vec<v1::ProviderDescriptor>, &ClientError>,
    ) -> Option<Self> {
        match answer {
            Ok(rows) if rows.is_empty() => {
                tracing::warn!(
                    event = "provider_catalog_missing",
                    "the host lists no providers; it runs an older Akort"
                );
                Some(Self::HostTooOld)
            }
            Ok(rows) => Some(admit_descriptors(rows)),
            Err(ClientError::IncompatibleProtocol(_)) => {
                tracing::warn!(
                    event = "provider_catalog_missing",
                    "the host does not serve account sources; it runs an older Akort"
                );
                Some(Self::HostTooOld)
            }
            Err(ClientError::Unauthorized(_)) => {
                tracing::warn!(
                    event = "provider_catalog_denied",
                    "this device may not list the host's providers"
                );
                Some(Self::Denied)
            }
            Err(_) => None,
        }
    }
}

fn admit_descriptors(rows: Vec<v1::ProviderDescriptor>) -> ProviderListing {
    let total = rows.len();
    let mut kept: Vec<v1::ProviderDescriptor> = Vec::with_capacity(total.min(MAX_DESCRIPTORS));
    for (index, mut row) in rows.into_iter().enumerate() {
        if kept.len() == MAX_DESCRIPTORS {
            let rows = total - index;
            tracing::warn!(index, rows, "dropping providers over the limit of the list");
            break;
        }
        let key = account_provider(&row.provider_key);
        let is_duplicate = kept
            .iter()
            .any(|other| account_provider(&other.provider_key) == key);
        let checked = if is_duplicate {
            Err("duplicate provider_key")
        } else {
            check_descriptor(&row)
        };
        if let Err(reason) = checked {
            tracing::warn!(index, reason, "dropping a malformed provider");
            continue;
        }
        if cut_text(&mut row.login_blocker, MAX_LOGIN_BLOCKER_BYTES) {
            tracing::warn!(index, "cutting an overlong login_blocker of a provider");
        }
        kept.push(row);
    }
    ProviderListing::Ready {
        dropped: total - kept.len(),
        providers: kept.into(),
    }
}

fn check_descriptor(row: &v1::ProviderDescriptor) -> Result<(), &'static str> {
    if !is_key(&row.provider_key) {
        return Err("invalid provider_key");
    }
    if !is_key(&row.harness_key) {
        return Err("invalid harness_key");
    }
    let texts = [
        &row.label,
        &row.account_label,
        &row.subscription,
        &row.terminal_command,
    ];
    if texts.iter().any(|text| text.len() > MAX_TEXT_BYTES) {
        return Err("overlong text");
    }
    let badge = row.badge.as_ref().ok_or("missing badge")?;
    if badge.letters.chars().count() != BADGE_LETTERS {
        return Err("badge letters are not two characters");
    }
    if [badge.fill_rgb, badge.edge_rgb, badge.text_rgb]
        .iter()
        .any(|&rgb| rgb > MAX_RGB)
    {
        return Err("badge color out of range");
    }
    Ok(())
}

fn is_key(key: &str) -> bool {
    (1..=MAX_KEY_BYTES).contains(&key.len())
        && key
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
}

/// Cuts on a character boundary; returns whether it had to.
fn cut_text(text: &mut String, max_bytes: usize) -> bool {
    let is_long = text.len() > max_bytes;
    if is_long {
        text.truncate(text.floor_char_boundary(max_bytes));
    }
    is_long
}

/// Bounds a scan; when anything was cut or left out, its last issue says how many rows.
pub(super) fn admit_scan(scan: v1::LocalLoginScan) -> v1::LocalLoginScan {
    let mut incomplete = 0;
    let mut logins = Vec::new();
    let total = scan.logins.len();
    for (index, mut login) in scan.logins.into_iter().enumerate() {
        if logins.len() == MAX_LOGINS {
            let rows = total - index;
            tracing::warn!(
                index,
                rows,
                "dropping found logins over the limit of a scan"
            );
            incomplete += rows;
            break;
        }
        if let Err(reason) = check_login(&login) {
            tracing::warn!(index, reason, "dropping a malformed found login");
            incomplete += 1;
            continue;
        }
        let listed = login.keys.len();
        login
            .keys
            .retain(|key| !key.key.is_empty() && key.key.len() <= MAX_TEXT_BYTES);
        login.keys.truncate(MAX_LOGIN_KEYS);
        if login.keys.len() < listed {
            let keys = listed - login.keys.len();
            tracing::warn!(index, keys, "dropping unusable keys of a found login");
            incomplete += 1;
        }
        logins.push(login);
    }

    let mut issues = Vec::new();
    for (index, mut issue) in scan.issues.into_iter().enumerate() {
        if let Err(reason) = check_issue(&issue) {
            tracing::warn!(index, reason, "dropping a malformed login issue");
            incomplete += 1;
            continue;
        }
        if cut_text(&mut issue.reason, MAX_REASON_BYTES) {
            tracing::warn!(index, "cutting an overlong reason of a login issue");
            incomplete += 1;
        }
        issues.push(issue);
    }
    if incomplete > 0 || issues.len() > MAX_ISSUES {
        let room = MAX_ISSUES - 1;
        if issues.len() > room {
            // The host's last row may itself name missing ones, so it stays.
            let extra = issues.len() - room;
            issues.drain(room - 1..room - 1 + extra);
            tracing::warn!(rows = extra, "dropping login issues over the limit");
            incomplete += extra;
        }
        issues.push(v1::LocalLoginIssue {
            reason: format!(
                "{incomplete} rows of this scan were cut or left out because they were malformed or over a limit"
            ),
            ..Default::default()
        });
    }
    v1::LocalLoginScan { logins, issues }
}

fn check_login(login: &v1::DetectedLogin) -> Result<(), &'static str> {
    if !is_key(&login.provider_key) {
        return Err("invalid provider_key");
    }
    if login.source_path.is_empty() {
        return Err("missing source_path");
    }
    if login.source_path.len() > MAX_SOURCE_PATH_BYTES {
        return Err("overlong source_path");
    }
    Ok(())
}

/// The host's own summary row names no provider and no path.
fn check_issue(issue: &v1::LocalLoginIssue) -> Result<(), &'static str> {
    if !issue.provider_key.is_empty() && !is_key(&issue.provider_key) {
        return Err("invalid provider_key");
    }
    if issue.source_path.len() > MAX_SOURCE_PATH_BYTES {
        return Err("overlong source_path");
    }
    Ok(())
}

impl State {
    /// Shows `listing` unless a later-issued one landed; returns whether that changed the view.
    pub(super) fn install_provider_listing(
        &mut self,
        generation: u64,
        listing: ProviderListing,
    ) -> bool {
        self.accept_generation(GENERATION_KEY, generation)
            && self.view.set_provider_listing(listing)
    }
}

impl Inner {
    pub(super) fn show_provider_listing(&self, generation: u64, listing: Option<ProviderListing>) {
        let Some(listing) = listing else { return };
        let mut state = self.state.lock();
        if state.install_provider_listing(generation, listing) {
            self.publish(&mut state);
        }
    }
}
