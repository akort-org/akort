//! The logins the host found on its computer, what the user chose for each, and how that outlives a new search.

use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::sync::Arc;

use akort_accounts::account_name::{NamedAccount, named_account};
use akort_accounts::upstream_identity::{IdentityStrength, UpstreamIdentity};
use akort_client::{account_provider, v1};
use akort_ui_session::session::found_row_id;

pub(super) const DEFAULT_NAME: &str = "Personal";

/// A login the host can copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DetectedLogin {
    pub(super) provider: Arc<str>,
    /// The CLI's own folder on the host, which the login is copied from.
    pub(super) folder: String,
    /// Every key the login is known by, strongest first; empty when it names no account.
    pub(super) identities: Vec<UpstreamIdentity>,
}

fn strength_of(provider: &str, wire: Option<i32>) -> IdentityStrength {
    match wire.and_then(|raw| v1::LoginKeyStrength::try_from(raw).ok()) {
        Some(v1::LoginKeyStrength::Account) => IdentityStrength::Account,
        Some(v1::LoginKeyStrength::ApiKey) => IdentityStrength::ApiKey,
        Some(v1::LoginKeyStrength::Token) => IdentityStrength::Token,
        None => {
            tracing::warn!(
                provider,
                ?wire,
                "a login key has an unknown strength; it counts as one that does not last"
            );
            IdentityStrength::Token
        }
    }
}

impl From<v1::DetectedLogin> for DetectedLogin {
    fn from(login: v1::DetectedLogin) -> Self {
        let provider = account_provider(&login.provider_key);
        let keys = login.keys.into_iter().map(|key| UpstreamIdentity {
            strength: strength_of(provider, key.strength),
            key: key.key,
        });
        Self {
            identities: keys.collect(),
            provider: provider.into(),
            folder: login.source_path,
        }
    }
}

/// A typed name and what it makes, worked out once per edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AccountName {
    pub(super) text: String,
    pub(super) named: Result<NamedAccount, &'static str>,
}

impl AccountName {
    pub(super) fn new(provider: &str, text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            named: named_account(provider, &text),
            text,
        }
    }

    pub(super) fn account_id(&self) -> Option<&str> {
        self.named.as_ref().ok().map(|n| n.account_id.as_str())
    }
}

/// A detected login and what the user chose for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FoundLogin {
    pub(super) row_id: String,
    pub(super) login: DetectedLogin,
    pub(super) ticked: bool,
    pub(super) name: AccountName,
    /// Typed or already sent, so a default no longer replaces it.
    pub(super) keeps_name: bool,
    /// The name being typed in the compact list, which counts once it is saved.
    pub(super) draft: Option<AccountName>,
    /// Its copy failed and the user signs in for it instead.
    pub(super) signing_in: bool,
}

impl FoundLogin {
    pub(super) fn new(row_id: String, login: DetectedLogin) -> Self {
        Self {
            row_id,
            name: AccountName::new(&login.provider, DEFAULT_NAME),
            login,
            ticked: true,
            keeps_name: false,
            draft: None,
            signing_in: false,
        }
    }

    /// Whether both reads are of one account; `None` while one of them has only tokens, which change on refresh.
    fn is_same_account(&self, other: &DetectedLogin) -> Option<bool> {
        let lasting = |login: &DetectedLogin| -> HashSet<String> {
            let keys = login.identities.iter();
            keys.filter(|key| key.strength != IdentityStrength::Token)
                .map(|key| key.key.clone())
                .collect()
        };
        let (own, theirs) = (lasting(&self.login), lasting(other));
        (!own.is_empty() && !theirs.is_empty()).then(|| !own.is_disjoint(&theirs))
    }

    fn is_same_folder(&self, other: &DetectedLogin) -> bool {
        self.login.folder == other.folder && self.is_same_account(other) != Some(false)
    }

    fn shares_key(&self, other: &DetectedLogin) -> bool {
        self.is_same_account(other).unwrap_or_else(|| {
            let mut own = self.login.identities.iter();
            own.any(|key| other.identities.iter().any(|theirs| theirs.key == key.key))
        })
    }
}

/// The row of a login that is not its provider's first.
pub(super) fn path_row_id(provider: &str, folder: &str, attempt: u32) -> String {
    let mut hasher = DefaultHasher::new();
    (folder, attempt).hash(&mut hasher);
    format!("{}-{:08x}", found_row_id(provider), hasher.finish() >> 32)
}

fn free_row_id(login: &DetectedLogin, used: &HashSet<String>) -> String {
    let first = found_row_id(&login.provider);
    if !used.contains(&first) {
        return first;
    }
    // A row that moved keeps the id of its old folder, so another login there needs a further one.
    let mut attempt = 0;
    loop {
        let id = path_row_id(&login.provider, &login.folder, attempt);
        if !used.contains(&id) {
            return id;
        }
        attempt += 1;
    }
}

/// Takes in a new search. A login that is still there keeps its row, tick and name; the ids of the others are returned.
pub(super) fn merge_logins(found: &mut Vec<FoundLogin>, logins: Vec<DetectedLogin>) -> Vec<String> {
    let mut before: Vec<Option<FoundLogin>> = std::mem::take(found).into_iter().map(Some).collect();
    let mut places: Vec<Option<usize>> = vec![None; logins.len()];
    let rules: [fn(&FoundLogin, &DetectedLogin) -> bool; 2] =
        [FoundLogin::is_same_folder, FoundLogin::shares_key];
    for is_same in rules {
        for (at, login) in logins.iter().enumerate() {
            if places[at].is_some() {
                continue;
            }
            places[at] = before.iter().enumerate().position(|(place, old)| {
                let same =
                    |old: &FoundLogin| old.login.provider == login.provider && is_same(old, login);
                !places.contains(&Some(place)) && old.as_ref().is_some_and(same)
            });
        }
    }

    let mut fresh = Vec::new();
    let mut kept: Vec<(usize, FoundLogin)> = Vec::new();
    for (login, place) in logins.into_iter().zip(places) {
        match place.and_then(|place| Some((place, before[place].take()?))) {
            Some((place, old)) => kept.push((place, FoundLogin { login, ..old })),
            None => fresh.push(login),
        }
    }
    kept.sort_by_key(|(place, _)| *place);
    let mut used: HashSet<String> = kept.iter().map(|(_, row)| row.row_id.clone()).collect();
    found.extend(kept.into_iter().map(|(_, row)| row));
    for login in fresh {
        let row_id = free_row_id(&login, &used);
        used.insert(row_id.clone());
        found.push(FoundLogin::new(row_id, login));
    }
    before.into_iter().flatten().map(|old| old.row_id).collect()
}

#[cfg(test)]
#[path = "found_tests.rs"]
mod tests;
