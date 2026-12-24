//! What the Accounts, Models and Usage pages show, as plain values for Settings search.

use super::accounts_model::{AccountRow, AccountState, now_unix_secs, reset_text, table_rows};
use super::*;
use crate::settings::approval_rule::{RuleValues, RuleView, approval_rule};
use crate::settings::page::{PAGE_W, first_time};

pub(crate) struct AccountFact {
    pub(crate) id: String,
    /// Key and name of its provider.
    pub(crate) provider: (String, String),
    pub(crate) label: String,
    /// Its quota while it works, or what keeps it from working.
    pub(crate) value: String,
    pub(crate) out_of_quota: bool,
    pub(crate) counts_down: bool,
}

pub(crate) struct ProviderFact {
    pub(crate) key: String,
    pub(crate) label: String,
    /// Entries of its sign-in order.
    pub(crate) sign_ins: usize,
}

pub(crate) struct AccountsFacts {
    pub(crate) accounts: Vec<AccountFact>,
    pub(crate) ready: usize,
    pub(crate) providers: Vec<ProviderFact>,
    /// How many other providers there are, in words.
    pub(crate) others: String,
}

fn account_value(row: &AccountRow, now: i64) -> String {
    match row.state {
        AccountState::Active => row.quota.text(),
        AccountState::OutOfQuota if row.resets_at.is_some() => {
            format!("Resets {}", reset_text(row.resets_at, now))
        }
        state => state.pill().0.to_owned(),
    }
}

pub(crate) fn accounts(
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> AccountsFacts {
    let snapshot = &session.snapshot;
    let now = now_unix_secs(session, cx);
    let table = table_rows(snapshot, now);
    let others = registry::OtherProviders::of(snapshot, &table).summary();
    let mut facts = AccountsFacts {
        accounts: Vec::new(),
        ready: 0,
        providers: Vec::with_capacity(table.len()),
        others,
    };
    for provider in table {
        let harness = normalize_account_harness(&provider.key);
        facts.providers.push(ProviderFact {
            sign_ins: snapshot.account_sources_for_harness(&harness).len(),
            key: provider.key.clone(),
            label: provider.label.clone(),
        });
        for row in provider.accounts {
            facts.ready += usize::from(row.state == AccountState::Active);
            facts.accounts.push(AccountFact {
                value: account_value(&row, now),
                out_of_quota: row.state == AccountState::OutOfQuota,
                counts_down: row.state == AccountState::OutOfQuota && row.counts_down(now),
                provider: (provider.key.clone(), provider.label.clone()),
                id: row.id,
                label: row.label,
            });
        }
    }
    facts
}

pub(crate) struct ApprovalFact {
    pub(crate) model_key: String,
    pub(crate) model: String,
    pub(crate) values: RuleValues,
}

/// The switching rules an open role shows.
pub(crate) struct SwitchFacts {
    pub(crate) quota: bool,
    pub(crate) outage: SharedString,
    pub(crate) recovery: &'static str,
}

pub(crate) struct RoleFact {
    pub(crate) key: String,
    pub(crate) name: String,
    pub(crate) chain: String,
    /// Models in its order; with one there is nothing to switch to.
    pub(crate) routes: usize,
    /// `None` for a role without rules, whose page shows none either.
    pub(crate) switching: Option<SwitchFacts>,
    /// The approval rules that are loaded.
    pub(crate) approvals: Vec<ApprovalFact>,
}

/// Every role as the Models page shows it, unsaved changes included.
pub(crate) fn roles(session: &DesktopSession, cx: &mut App) -> Vec<RoleFact> {
    roles::models_rows(session, PAGE_W, cx)
        .into_iter()
        .map(|row| {
            let role = row.role_key;
            let draft = role_draft::hydrated_draft(session, &role, cx);
            let mut models = Vec::new();
            if route_list(session, &role, cx) == RouteList::Loaded {
                models = draft.models();
                let others = approvals::other_rules(session, &role, &models, None, cx);
                models.extend(others);
            }
            let approvals = models.into_iter().filter_map(|model_key| {
                let rule = approval_rule(session, &role, &model_key, cx);
                let RuleView::Known { values, .. } = rule else {
                    return None;
                };
                Some(ApprovalFact {
                    model: models_text::rule_model_label(&session.snapshot, &model_key),
                    model_key,
                    values,
                })
            });
            let approvals = approvals.collect();
            let is_set = draft.base.is_some() || !draft.chain.is_empty();
            RoleFact {
                name: row.name,
                chain: row.chain,
                routes: draft.chain.len(),
                switching: is_set.then(|| SwitchFacts {
                    quota: draft.on_macro_quota,
                    outage: models_rules::outage_label(draft.outage_after_secs),
                    recovery: models_rules::recovery_label(draft.failback_policy),
                }),
                approvals,
                key: role,
            }
        })
        .collect()
}

/// Reads each role's order once per revision and its approval rules once per visit to Settings.
pub(crate) fn load_roles(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    let seq = session.settings_visit_seq();
    for row in roles::models_rows(session, PAGE_W, cx) {
        let role = row.role_key;
        if let Some(policy) = find_policy_for_role(&session.snapshot, &role) {
            ensure_fallback_entries_fetched(session, policy, cx);
        }
        if route_list(session, &role, cx) != RouteList::Loaded {
            continue;
        }
        let models = role_draft::hydrated_draft(session, &role, cx).models();
        let visit = SharedString::from(format!("search-rules-{role}"));
        let again = !models.is_empty() && first_time(session.entity_id, seq, visit, cx);
        approvals::load_rules(session, &role, models, again, cx);
    }
}

/// Title of the open thread and what it runs on.
pub(crate) fn thread(session: &DesktopSession) -> Option<(String, String)> {
    let title = match session.active_mission()?.title.trim() {
        "" => "Untitled thread".to_owned(),
        title => title.to_owned(),
    };
    Some((title, models::thread_route(session)))
}

/// What the Usage page measures when a search result opens it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageBy {
    Thread,
    Agent,
    Account,
    Provider,
}

pub(crate) fn open_usage(
    session: &mut DesktopSession,
    by: UsageBy,
    cx: &mut Context<DesktopSession>,
) {
    let scope = match by {
        UsageBy::Thread => UsageScope::Tree,
        UsageBy::Agent => UsageScope::Thread,
        UsageBy::Account => UsageScope::Account,
        UsageBy::Provider => UsageScope::Provider,
    };
    super::usage_subject::pick_scope(session, scope, cx);
    session.open_management(Some(ManagementView::Usage), cx);
}
