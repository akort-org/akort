//! Approval rules per role and model: what the host has stored, what is unsaved, and the RPCs behind both.

use std::collections::{BTreeMap, HashMap};

use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPolicyDraft {
    pub role_key: String,
    pub model_key: String,
    pub require_owner_approval: bool,
    pub min_remaining_quota_pct: Option<u32>,
    pub policy_revision: u64,
}

pub fn build_model_approval_policy(
    draft: &ModelPolicyDraft,
) -> Result<v1::ModelApprovalPolicy, String> {
    let role_key = draft.role_key.trim();
    let model_key = draft.model_key.trim();
    if role_key.is_empty() || model_key.is_empty() {
        return Err("Role key and model key are required".to_owned());
    }
    if let Some(pct) = draft.min_remaining_quota_pct
        && pct > 100
    {
        return Err("Minimum remaining quota must be between 0% and 100%".to_owned());
    }
    Ok(v1::ModelApprovalPolicy {
        role_key: role_key.to_owned(),
        model_key: model_key.to_owned(),
        require_owner_approval: draft.require_owner_approval,
        min_remaining_quota_pct: draft.min_remaining_quota_pct,
        policy_revision: draft.policy_revision,
    })
}

pub fn strict_default_model_policy(
    role_key: &str,
    model_key: &str,
    policy_revision: u64,
) -> v1::ModelApprovalPolicy {
    v1::ModelApprovalPolicy {
        role_key: role_key.trim().to_owned(),
        model_key: model_key.trim().to_owned(),
        require_owner_approval: true,
        min_remaining_quota_pct: None,
        policy_revision,
    }
}

/// The two things a rule says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuleValues {
    pub ask_first: bool,
    pub keep_free_pct: Option<u32>,
}

impl RuleValues {
    fn of(policy: &v1::ModelApprovalPolicy) -> Self {
        Self {
            ask_first: policy.require_owner_approval,
            keep_free_pct: policy.min_remaining_quota_pct,
        }
    }

    /// "Always ask": the strict default.
    pub fn always_ask() -> Self {
        Self::of(&strict_default_model_policy("", "", 1))
    }

    /// Whether the rule can make an agent wait for the owner.
    pub fn can_ask(self) -> bool {
        self.ask_first || self.keep_free_pct.is_some()
    }
}

/// What the page may say about a rule; values are only there once the host returned them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleView {
    Loading,
    Failed,
    Known {
        values: RuleValues,
        /// Someone else changed the rule after these unsaved values were started.
        outdated: bool,
    },
}

impl RuleView {
    pub fn values(self) -> Option<RuleValues> {
        match self {
            Self::Known { values, .. } => Some(values),
            Self::Loading | Self::Failed => None,
        }
    }
}

type RuleKey = (String, String);

#[derive(Debug, Clone, Copy)]
struct RuleDraft {
    /// Revision of the rule the values started from.
    base: u64,
    values: RuleValues,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Load {
    #[default]
    Idle,
    Running,
    Failed,
}

#[derive(Default)]
struct RuleEntry {
    loaded: Option<v1::ModelApprovalPolicy>,
    load: Load,
    load_seq: u64,
    draft: Option<RuleDraft>,
    sending: bool,
    error: Option<String>,
}

/// Every session's rules; a draft never shows up in another window.
#[derive(Default)]
struct ApprovalRules(HashMap<EntityId, BTreeMap<RuleKey, RuleEntry>>);

impl Global for ApprovalRules {}

fn rules_mut(session_id: EntityId, cx: &mut App) -> &mut BTreeMap<RuleKey, RuleEntry> {
    cx.default_global::<ApprovalRules>()
        .0
        .entry(session_id)
        .or_default()
}

fn rules(session_id: EntityId, cx: &App) -> Option<&BTreeMap<RuleKey, RuleEntry>> {
    cx.try_global::<ApprovalRules>()
        .and_then(|rules| rules.0.get(&session_id))
}

fn entry<'a>(session_id: EntityId, key: &RuleKey, cx: &'a App) -> Option<&'a RuleEntry> {
    rules(session_id, cx).and_then(|rules| rules.get(key))
}

fn rule_key(role: &str, model: &str) -> RuleKey {
    (role.to_owned(), model.to_owned())
}

fn revision_of(policy: &v1::ModelApprovalPolicy) -> u64 {
    policy.policy_revision.max(1)
}

/// Whether the owner ever stored this rule; the host answers with a default at revision 1 otherwise.
pub(in crate::views) fn is_stored(policy: &v1::ModelApprovalPolicy) -> bool {
    revision_of(policy) > 1
}

/// The newest confirmed rule: read for this page, or changed elsewhere in the app.
fn confirmed<'a>(
    session: &'a DesktopSession,
    key: &RuleKey,
    entry: Option<&'a RuleEntry>,
) -> Option<&'a v1::ModelApprovalPolicy> {
    entry
        .and_then(|entry| entry.loaded.as_ref())
        .into_iter()
        .chain(session.model_approval_policy(&key.0, &key.1))
        .max_by_key(|policy| revision_of(policy))
}

fn view(session: &DesktopSession, key: &RuleKey, entry: Option<&RuleEntry>) -> RuleView {
    let known = confirmed(session, key, entry);
    if let Some(draft) = entry.and_then(|entry| entry.draft) {
        return RuleView::Known {
            values: draft.values,
            outdated: !entry.is_some_and(|entry| entry.sending)
                && known.is_some_and(|policy| {
                    revision_of(policy) > draft.base && RuleValues::of(policy) != draft.values
                }),
        };
    }
    if entry.is_some_and(|entry| entry.load == Load::Failed) {
        return RuleView::Failed;
    }
    known.map_or(RuleView::Loading, |policy| RuleView::Known {
        values: RuleValues::of(policy),
        outdated: false,
    })
}

pub fn approval_rule(session: &DesktopSession, role: &str, model: &str, cx: &App) -> RuleView {
    let key = rule_key(role, model);
    view(session, &key, entry(session.entity_id, &key, cx))
}

/// Reads the rules of `role` for `models` from the host; without `again` only those never asked for.
pub(in crate::views) fn load_rules(
    session: &DesktopSession,
    role: &str,
    models: impl IntoIterator<Item = String>,
    again: bool,
    cx: &mut Context<DesktopSession>,
) {
    if role.is_empty() {
        return;
    }
    let session_id = session.entity_id;
    let mut wanted = Vec::new();
    for model in models {
        let key = rule_key(role, &model);
        let known = confirmed(session, &key, entry(session_id, &key, cx)).is_some();
        let entry = rules_mut(session_id, cx).entry(key.clone()).or_default();
        let ask = match entry.load {
            Load::Running => false,
            Load::Idle => again || !known,
            Load::Failed => again,
        };
        if ask && !model.is_empty() {
            entry.load = Load::Running;
            entry.load_seq = entry.load_seq.wrapping_add(1);
            wanted.push((key, entry.load_seq));
        }
    }
    if wanted.is_empty() {
        return;
    }
    let store = session.store.clone();
    let keys: Vec<RuleKey> = wanted.iter().map(|(key, _)| key.clone()).collect();
    let handle = session.rt.spawn(async move {
        let mut read = Vec::with_capacity(keys.len());
        for key in keys {
            read.push(read_rule(&store, &key).await);
        }
        read
    });
    cx.spawn(async move |this, cx| {
        let read = handle.await;
        this.update(cx, |_, cx| {
            let mut read = read
                .inspect_err(|join| tracing::warn!(error = %join, "loading approval rules stopped"))
                .unwrap_or_default()
                .into_iter();
            for (key, seq) in wanted {
                let answer = read.next().flatten();
                let entry = rules_mut(session_id, cx).entry(key).or_default();
                if entry.load_seq == seq {
                    entry.settle_load(answer);
                }
            }
            cx.notify();
        })
        .ok();
    })
    .detach();
}

/// The stored rule, or nothing with the reason logged.
async fn read_rule(
    store: &akort_client::AkortStore,
    key: &RuleKey,
) -> Option<v1::ModelApprovalPolicy> {
    let (role, model) = key;
    match store.model_approval_policy(role, model).await {
        Ok(policy) if policy.role_key == *role && policy.model_key == *model => Some(policy),
        Ok(_) => {
            tracing::warn!(role, model, "the host returned another approval rule");
            None
        }
        Err(error) => {
            tracing::warn!(role, model, %error, "an approval rule did not load");
            None
        }
    }
}

impl RuleEntry {
    /// Unsaved, or refused by the host.
    fn is_edited(&self) -> bool {
        self.draft.is_some() || self.error.is_some()
    }

    fn settle_load(&mut self, read: Option<v1::ModelApprovalPolicy>) {
        match read {
            Some(policy) => {
                self.load = Load::Idle;
                // An edit the host already has was saved, even if its answer got lost.
                let is_saved = |draft: RuleDraft| draft.values == RuleValues::of(&policy);
                if !self.sending && self.draft.is_some_and(is_saved) {
                    self.draft = None;
                    self.error = None;
                }
                self.loaded = Some(policy);
            }
            None => self.load = Load::Failed,
        }
    }
}

/// Changes an unsaved rule. Does nothing while its stored values are unknown or were replaced.
pub fn edit_rule(
    session: &DesktopSession,
    role: &str,
    model: &str,
    edit: impl FnOnce(&mut RuleValues),
    cx: &mut Context<DesktopSession>,
) -> bool {
    let key = rule_key(role, model);
    let current = entry(session.entity_id, &key, cx);
    let RuleView::Known {
        mut values,
        outdated: false,
    } = view(session, &key, current)
    else {
        return false;
    };
    let stored = confirmed(session, &key, current).map(|policy| {
        let stored = RuleValues::of(policy);
        (stored, revision_of(policy))
    });
    edit(&mut values);
    let entry = rules_mut(session.entity_id, cx).entry(key).or_default();
    let base = match (entry.draft, stored) {
        (Some(draft), Some((values, revision))) if draft.values == values => revision,
        (Some(draft), _) => draft.base,
        (None, Some((_, revision))) => revision,
        (None, None) => return false,
    };
    let unchanged = stored.is_some_and(|(stored, _)| stored == values);
    entry.draft = (entry.sending || !unchanged).then_some(RuleDraft { base, values });
    entry.error = None;
    cx.notify();
    true
}

/// True while a rule of the session, or of one role, is not stored by the host.
pub(in crate::views) fn has_unsaved(session_id: EntityId, role: Option<&str>, cx: &App) -> bool {
    rules(session_id, cx).is_some_and(|rules| {
        rules.iter().any(|((owner, _), entry)| {
            entry.draft.is_some() && role.is_none_or(|role| role == owner)
        })
    })
}

/// What the footer of an open role has to know about its rules.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::views) struct RulesState {
    pub(in crate::views) sending: bool,
    /// Model of an unsaved rule that was changed elsewhere.
    pub(in crate::views) outdated: Option<String>,
    /// Model and reason of each rule that was not saved.
    pub(in crate::views) errors: Vec<(String, String)>,
}

pub(in crate::views) fn rules_state(session: &DesktopSession, role: &str, cx: &App) -> RulesState {
    let mut state = RulesState::default();
    for (key, entry) in rules(session.entity_id, cx).into_iter().flatten() {
        if key.0 != role {
            continue;
        }
        state.sending |= entry.sending;
        if let RuleView::Known { outdated: true, .. } = view(session, key, Some(entry)) {
            state.outdated.get_or_insert_with(|| key.1.clone());
        }
        if let Some(error) = &entry.error {
            state.errors.push((key.1.clone(), error.clone()));
        }
    }
    state
}

/// Models outside `chain` that have a rule for `role`, are being changed, or are `linked` to.
pub(in crate::views) fn other_rules(
    session: &DesktopSession,
    role: &str,
    chain: &[String],
    linked: Option<&str>,
    cx: &App,
) -> Vec<String> {
    let entries = rules(session.entity_id, cx);
    let stored = session.snapshot.model_approval_policies.keys();
    let read = entries.into_iter().flat_map(BTreeMap::keys);
    let mut models: Vec<String> = stored
        .chain(read)
        .filter(|(owner, model)| owner == role && !chain.contains(model))
        .filter(|key| {
            let entry = entries.and_then(|entries| entries.get(*key));
            confirmed(session, key, entry)
                .is_some_and(|policy| is_stored(policy) || RuleValues::of(policy).can_ask())
                || entry.is_some_and(RuleEntry::is_edited)
        })
        .map(|(_, model)| model.clone())
        .chain(linked.map(str::to_owned))
        .filter(|model| !chain.contains(model))
        .collect();
    models.sort();
    models.dedup();
    models
}

/// Roles that have a stored rule, or unsaved changes to one.
pub(in crate::views) fn roles_with_rules(session: &DesktopSession, cx: &App) -> Vec<String> {
    let entries = rules(session.entity_id, cx);
    let stored = session.snapshot.model_approval_policies.keys();
    let mut roles: Vec<String> = stored
        .chain(entries.into_iter().flat_map(BTreeMap::keys))
        .filter(|key| {
            let entry = entries.and_then(|entries| entries.get(*key));
            confirmed(session, key, entry).is_some_and(is_stored)
                || entry.is_some_and(RuleEntry::is_edited)
        })
        .map(|(role, _)| role.clone())
        .collect();
    roles.sort();
    roles.dedup();
    roles
}

/// Models of `role` whose rule could not be read.
pub(in crate::views) fn unread_rules(session_id: EntityId, role: &str, cx: &App) -> Vec<String> {
    rules(session_id, cx)
        .into_iter()
        .flatten()
        .filter(|((owner, _), entry)| owner == role && entry.load == Load::Failed)
        .map(|((_, model), _)| model.clone())
        .collect()
}

/// Drops the unsaved rules of `role`; one that is being sent stays until the host answered.
pub(in crate::views) fn discard_rules(session_id: EntityId, role: &str, cx: &mut App) {
    for ((owner, _), entry) in rules_mut(session_id, cx).iter_mut() {
        if owner == role && !entry.sending {
            entry.draft = None;
            entry.error = None;
        }
    }
}

/// Marks the unsaved rules of `role` as being sent and returns them with the revision they started from.
pub(in crate::views) fn begin_save(
    session_id: EntityId,
    role: &str,
    cx: &mut App,
) -> Vec<v1::ModelApprovalPolicy> {
    let mut policies = Vec::new();
    for ((owner, model), entry) in rules_mut(session_id, cx).iter_mut() {
        let Some(draft) = entry.draft.filter(|_| owner == role && !entry.sending) else {
            continue;
        };
        let built = build_model_approval_policy(&ModelPolicyDraft {
            role_key: owner.clone(),
            model_key: model.clone(),
            require_owner_approval: draft.values.ask_first,
            min_remaining_quota_pct: draft.values.keep_free_pct,
            policy_revision: draft.base,
        });
        match built {
            Ok(policy) => {
                entry.sending = true;
                entry.error = None;
                policies.push(policy);
            }
            Err(reason) => entry.error = Some(reason),
        }
    }
    policies
}

/// What became of one sent rule.
pub(in crate::views) struct SentRule {
    sent: v1::ModelApprovalPolicy,
    outcome: Result<Option<u64>, String>,
    /// The rule as the host has it now; `None` when it could not be read.
    read: Option<v1::ModelApprovalPolicy>,
}

/// Sends the rules one by one and reads each back.
pub(in crate::views) async fn send_rules(
    store: akort_client::AkortStore,
    policies: Vec<v1::ModelApprovalPolicy>,
) -> Vec<SentRule> {
    let mut results = Vec::with_capacity(policies.len());
    for sent in policies {
        let key = rule_key(&sent.role_key, &sent.model_key);
        let outcome = match store.set_model_approval_policy(sent.clone()).await {
            Ok(receipt) => match classify_receipt("approval rule", &receipt) {
                ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
                    Ok(receipt.result.map(|result| result.revision))
                }
                ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => Err(message),
            },
            Err(error) => {
                tracing::warn!(role = key.0, model = key.1, %error, "an approval rule was not confirmed");
                Err("the host did not confirm it".to_owned())
            }
        };
        let read = read_rule(&store, &key).await;
        // The host has these very values: an earlier try got through and only its answer was lost.
        let outcome = outcome.or_else(|reason| {
            let same =
                |rule: &&v1::ModelApprovalPolicy| RuleValues::of(rule) == RuleValues::of(&sent);
            read.as_ref()
                .filter(same)
                .map(|stored| Some(revision_of(stored)))
                .ok_or(reason)
        });
        results.push(SentRule {
            sent,
            outcome,
            read,
        });
    }
    results
}

/// Whether the host has every rule that was sent.
pub(in crate::views) fn all_saved(sent: &Result<Vec<SentRule>, tokio::task::JoinError>) -> bool {
    sent.as_ref()
        .is_ok_and(|results| results.iter().all(|rule| rule.outcome.is_ok()))
}

/// Settles what was sent for `role`; a refused rule stays unsaved with its reason.
pub(in crate::views) fn finish_save(
    session: &DesktopSession,
    role: &str,
    sent: Result<Vec<SentRule>, tokio::task::JoinError>,
    cx: &mut Context<DesktopSession>,
) {
    match sent {
        Ok(results) => settle_sent(session.entity_id, results, cx),
        Err(join) => {
            tracing::warn!(error = %join, "saving approval rules stopped");
            abandon_save(session, role, cx);
        }
    }
}

fn settle_sent(session_id: EntityId, results: Vec<SentRule>, cx: &mut App) {
    for SentRule {
        sent,
        outcome,
        read,
    } in results
    {
        let key = rule_key(&sent.role_key, &sent.model_key);
        let entry = rules_mut(session_id, cx).entry(key).or_default();
        entry.sending = false;
        entry.load_seq = entry.load_seq.wrapping_add(1);
        match outcome {
            Ok(revision) => {
                let stored = read.or_else(|| {
                    revision.map(|policy_revision| v1::ModelApprovalPolicy {
                        policy_revision,
                        ..sent.clone()
                    })
                });
                // Newer edits continue on our own save only, never on a rule someone else stored since.
                let ours = stored
                    .as_ref()
                    .filter(|stored| RuleValues::of(stored) == RuleValues::of(&sent))
                    .map(revision_of);
                let base = revision.or(ours);
                let newer = entry
                    .draft
                    .filter(|draft| draft.values != RuleValues::of(&sent));
                entry.draft = newer.map(|draft| RuleDraft {
                    base: base.unwrap_or(draft.base),
                    ..draft
                });
                entry.error = None;
                entry.settle_load(stored);
            }
            Err(message) => {
                entry.error = Some(message);
                if read.is_some() {
                    entry.settle_load(read);
                } else if entry.load == Load::Running {
                    entry.load = Load::Idle;
                }
            }
        }
    }
}

/// Ends a save whose task stopped before the host answered, and reads which rules were stored until then.
fn abandon_save(session: &DesktopSession, role: &str, cx: &mut Context<DesktopSession>) {
    let mut unknown = Vec::new();
    for ((owner, model), entry) in rules_mut(session.entity_id, cx).iter_mut() {
        if owner == role && entry.sending {
            entry.sending = false;
            entry.error = Some("saving stopped before the host answered".to_owned());
            unknown.push(model.clone());
        }
    }
    load_rules(session, role, unknown, true, cx);
}

#[cfg(test)]
mod tests;
