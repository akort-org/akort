//! The rows of Step 01: what was found on this computer, what is being signed in, and what Akort already has.

use std::collections::HashSet;

use akort_client::{StoreSnapshot, v1};
use akort_proto::account_name::{NamedAccount, named_account};
use akort_proto::upstream_identity::{IdentityStrength, UpstreamIdentity};

use akort_ui_session::session::{
    AccountCopyFailure, AccountCopyState, AccountsBatch, NamedSignInPhase, RefusedAt, found_row_id,
};
use akort_ui_settings::routing::add_account::{name_taken_text, shorten_host_home};
use akort_ui_settings::routing::id_taken;

use super::detect::DetectedLogin;
use super::provider::Provider;

const DEFAULT_NAME: &str = "Personal";
/// From this many rows on, the list uses its compact layout.
pub(super) const COMPACT_ROWS: usize = 6;

/// Row ids of sign-ins start with this, before the id of their account.
pub(super) const SIGN_IN_ROW: &str = "sign-in-";

/// A typed name and what it makes, worked out once per edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AccountName {
    pub(super) text: String,
    pub(super) named: Result<NamedAccount, &'static str>,
}

impl AccountName {
    pub(super) fn new(provider: Provider, text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            named: named_account(provider.key(), &text),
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
    pub(super) fn new(login: DetectedLogin) -> Self {
        Self {
            row_id: found_row_id(login.provider.key()),
            name: AccountName::new(login.provider, DEFAULT_NAME),
            login,
            ticked: true,
            keeps_name: false,
            draft: None,
            signing_in: false,
        }
    }

    /// Two reads of one login: a token changes on refresh, so only keys that last can tell two logins apart.
    fn is_same_login(&self, other: &DetectedLogin) -> bool {
        let lasting = |identities: &[UpstreamIdentity]| -> HashSet<String> {
            identities
                .iter()
                .filter(|identity| identity.strength != IdentityStrength::Token)
                .map(|identity| identity.key.clone())
                .collect()
        };
        let (before, after) = (lasting(&self.login.identities), lasting(&other.identities));
        before.is_empty() || after.is_empty() || !before.is_disjoint(&after)
    }
}

/// Takes in a new detection. A row that is still there keeps its tick and name; the ids of the others are returned.
pub(super) fn merge_detection(
    found: &mut Vec<FoundLogin>,
    logins: Vec<DetectedLogin>,
) -> Vec<String> {
    let mut before = std::mem::take(found);
    for login in logins {
        let mut row = FoundLogin::new(login);
        if let Some(at) = before
            .iter()
            .position(|old| old.row_id == row.row_id && old.is_same_login(&row.login))
        {
            let old = before.remove(at);
            row = FoundLogin {
                login: row.login,
                ..old
            };
        }
        found.push(row);
    }
    before.into_iter().map(|old| old.row_id).collect()
}

/// A sign-in of this session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SignIn {
    pub(super) provider: Provider,
    pub(super) account_id: String,
    pub(super) name: String,
    pub(super) phase: NamedSignInPhase,
}

/// "Personal", or the first of "Personal 2", "Personal 3", … that `taken` does not refuse.
fn first_free_name(provider: Provider, taken: impl Fn(&str) -> bool) -> AccountName {
    let mut name = AccountName::new(provider, DEFAULT_NAME);
    let mut n = 1;
    while name.account_id().is_some_and(&taken) {
        n += 1;
        name = AccountName::new(provider, format!("{DEFAULT_NAME} {n}"));
    }
    name
}

fn same_id(a: Option<&str>, b: &str) -> bool {
    a.is_some_and(|a| a.eq_ignore_ascii_case(b))
}

/// The name a sign-in without a form uses.
pub(super) fn default_name(
    provider: Provider,
    found: &[FoundLogin],
    sign_ins: &[SignIn],
    snapshot: &StoreSnapshot,
) -> AccountName {
    first_free_name(provider, |id| {
        id_taken(snapshot, id)
            || sign_ins.iter().any(|s| same_id(Some(&s.account_id), id))
            || found.iter().any(|f| same_id(f.name.account_id(), id))
    })
}

/// Moves untouched default names out of the way of accounts that have since appeared.
pub(super) fn settle_default_names(
    found: &mut [FoundLogin],
    sign_ins: &[SignIn],
    snapshot: &StoreSnapshot,
) {
    for at in 0..found.len() {
        let (earlier, rest) = found.split_at_mut(at);
        let Some(row) = rest.first_mut().filter(|row| !row.keeps_name) else {
            continue;
        };
        let taken = |id: &str| {
            id_taken(snapshot, id)
                || sign_ins.iter().any(|s| same_id(Some(&s.account_id), id))
                || earlier.iter().any(|f| same_id(f.name.account_id(), id))
        };
        if row.name.account_id().is_some_and(taken) {
            row.name = first_free_name(row.login.provider, taken);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RowSource {
    ThisComputer,
    SignIn,
    Akort,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RowState {
    /// `problem` is what stands against its name while it is ticked.
    Ready {
        ticked: bool,
        problem: Option<String>,
    },
    Copying,
    Added,
    Failed(AccountCopyFailure),
    /// `label` is missing while the account itself is not loaded.
    AlreadyConnected {
        label: Option<String>,
    },
    SigningIn {
        opening: bool,
    },
    SignInFailed {
        reason: String,
        /// The host did not take its name, so it needs another one.
        at_name: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AccountRow {
    pub(super) id: String,
    pub(super) provider: Provider,
    pub(super) name: String,
    /// The folder its login is copied from, as a person writes it.
    pub(super) folder: Option<String>,
    pub(super) renaming: bool,
    pub(super) source: RowSource,
    pub(super) state: RowState,
}

impl AccountRow {
    pub(super) fn is_ticked(&self) -> bool {
        matches!(self.state, RowState::Ready { ticked: true, .. })
    }

    /// The account behind it can be used now.
    pub(super) fn is_usable(&self) -> bool {
        match self.state {
            RowState::Added => true,
            RowState::AlreadyConnected { .. } => self.source == RowSource::ThisComputer,
            _ => false,
        }
    }
}

fn enabled_source<'a>(snapshot: &'a StoreSnapshot, id: &str) -> Option<&'a v1::AccountSource> {
    snapshot.account_sources.get(id).filter(|s| s.enabled)
}

fn connected_as<'a>(login: &DetectedLogin, snapshot: &'a StoreSnapshot) -> Option<&'a String> {
    snapshot
        .account_sources
        .iter()
        .find(|(_, source)| {
            source.enabled
                && Provider::of(&source.harness_key) == login.provider
                && login
                    .identities
                    .iter()
                    .any(|own| own.key == source.upstream_identity)
        })
        .map(|(id, _)| id)
}

fn label_of(snapshot: &StoreSnapshot, account_id: &str) -> Option<String> {
    let source = snapshot.account_sources.get(account_id)?;
    let label = source.label.trim();
    (!label.is_empty()).then(|| label.to_owned())
}

/// `others` are the logins that keep their names when two are the same.
fn name_problem<'a>(
    row: &FoundLogin,
    name: &AccountName,
    others: impl IntoIterator<Item = &'a FoundLogin>,
    sign_ins: &[SignIn],
    snapshot: &StoreSnapshot,
    refused_by_host: bool,
) -> Option<String> {
    let id = match &name.named {
        Ok(named) => named.account_id.as_str(),
        Err(reason) => return Some((*reason).to_owned()),
    };
    let taken = refused_by_host
        || id_taken(snapshot, id)
        || sign_ins.iter().any(|s| same_id(Some(&s.account_id), id))
        || others
            .into_iter()
            .any(|f| f.ticked && same_id(f.name.account_id(), id));
    taken.then(|| name_taken_text(row.login.provider.key()))
}

/// One row per account, in an order that ticking, renaming and copying never change.
pub(super) fn account_rows(
    found: &[FoundLogin],
    batch: &AccountsBatch,
    sign_ins: &[SignIn],
    snapshot: &StoreSnapshot,
) -> Vec<AccountRow> {
    let mut rows = Vec::new();
    let mut shown: HashSet<String> = HashSet::new();
    for (at, row) in found.iter().enumerate() {
        let copied = batch.state(&row.row_id);
        let planned = row.name.account_id();
        let account = match copied {
            // An account removed since then leaves its login free to be added again.
            Some(
                AccountCopyState::Added { account_id }
                | AccountCopyState::AlreadyConnected { account_id },
            ) if snapshot
                .account_sources
                .get(account_id)
                .is_none_or(|s| s.enabled) =>
            {
                Some(account_id)
            }
            Some(AccountCopyState::Copying) => None,
            _ => connected_as(&row.login, snapshot),
        };
        let state = match (copied, account) {
            (Some(AccountCopyState::Added { .. }), Some(account_id)) => {
                shown.insert(account_id.clone());
                RowState::Added
            }
            (_, Some(account_id)) => {
                shown.insert(account_id.clone());
                RowState::AlreadyConnected {
                    label: label_of(snapshot, account_id),
                }
            }
            (Some(AccountCopyState::Copying), None) => RowState::Copying,
            (Some(AccountCopyState::Failed(failure)), None)
                if *failure != AccountCopyFailure::NameTaken =>
            {
                let taken_over = row.signing_in
                    && planned.is_some_and(|id| {
                        enabled_source(snapshot, id).is_some()
                            || sign_ins.iter().any(|s| s.account_id == id)
                    });
                if taken_over {
                    continue;
                }
                RowState::Failed(*failure)
            }
            (copied, None) => {
                let refused = matches!(copied, Some(AccountCopyState::Failed(_)));
                let problem = match &row.draft {
                    Some(draft) => {
                        let others = found.iter().filter(|f| f.row_id != row.row_id);
                        let refused = refused && draft.text == row.name.text;
                        name_problem(row, draft, others, sign_ins, snapshot, refused)
                    }
                    None => name_problem(row, &row.name, &found[..at], sign_ins, snapshot, refused)
                        .filter(|_| row.ticked),
                };
                RowState::Ready {
                    ticked: row.ticked,
                    problem,
                }
            }
        };
        rows.push(AccountRow {
            id: row.row_id.clone(),
            provider: row.login.provider,
            name: row.name.text.trim().to_owned(),
            folder: Some(shorten_host_home(&row.login.folder)),
            renaming: row.draft.is_some() && matches!(state, RowState::Ready { .. }),
            source: RowSource::ThisComputer,
            state,
        });
    }
    for sign_in in sign_ins {
        let id = &sign_in.account_id;
        let state = match &sign_in.phase {
            // Its own row below shows it, or it was removed since.
            NamedSignInPhase::Added if snapshot.account_sources.contains_key(id) => continue,
            NamedSignInPhase::Added => RowState::Added,
            NamedSignInPhase::Starting => RowState::SigningIn { opening: true },
            NamedSignInPhase::Open => RowState::SigningIn { opening: false },
            NamedSignInPhase::AlreadyConnected { label } => RowState::AlreadyConnected {
                label: Some(label.clone()),
            },
            NamedSignInPhase::Refused {
                at: RefusedAt::Machine,
                ..
            } => RowState::SignInFailed {
                reason: format!(
                    "This computer cannot open {}'s sign-in. You can connect it another way in Settings, Accounts.",
                    sign_in.provider.label()
                ),
                at_name: false,
            },
            NamedSignInPhase::Refused { at, message } => RowState::SignInFailed {
                reason: message.clone(),
                at_name: *at == RefusedAt::Name,
            },
            NamedSignInPhase::Failed { message } => RowState::SignInFailed {
                reason: message.clone(),
                at_name: false,
            },
        };
        rows.push(AccountRow {
            id: format!("{SIGN_IN_ROW}{id}"),
            provider: sign_in.provider,
            name: sign_in.name.clone(),
            folder: None,
            renaming: false,
            source: RowSource::SignIn,
            state,
        });
    }
    let own = snapshot
        .account_sources
        .iter()
        .filter(|(id, source)| source.enabled && !shown.contains(*id));
    rows.extend(own.map(|(id, source)| AccountRow {
        id: id.clone(),
        provider: Provider::of(&source.harness_key),
        name: label_of(snapshot, id).unwrap_or_else(|| id.clone()),
        folder: None,
        renaming: false,
        source: RowSource::Akort,
        state: RowState::Added,
    }));
    // Open sign-ins come last; the sort is stable, so found rows keep their order before older accounts.
    rows.sort_by_key(|row| {
        let open = row.source == RowSource::SignIn && row.state != RowState::Added;
        (open, row.provider)
    });
    rows
}

#[cfg(test)]
#[path = "model_tests.rs"]
pub(super) mod tests;
