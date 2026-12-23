//! The editable copy of a role's rules and how it is filled from the snapshot.

use super::*;

#[derive(Debug, Clone)]
pub(super) struct ChainDraft {
    pub(super) harness_key: String,
    pub(super) model_key: String,
    pub(super) pool_key: String,
    pub(super) environment_id: String,
    pub(super) effort_key: Option<String>,
    pub(super) execution_mode: v1::RouteExecutionMode,
    pub(super) trigger_override: Option<v1::FallbackTrigger>,
}

#[derive(Debug, Clone)]
pub(super) struct PolicyDraft {
    /// The role's own rules the values came from; `None` while it has none.
    pub(super) base: Option<(String, u64)>,
    pub(super) entries_loaded_revision: Option<u64>,
    pub(super) dirty: bool,
    pub(super) chain_dirty: bool,
    /// Counts edits, so a finished save can tell whether the draft moved on.
    pub(super) edits: u64,
    pub(super) save: role_save::RoleSave,
    pub(super) chain: Vec<ChainDraft>,
    pub(super) on_macro_quota: bool,
    pub(super) outage_after_secs: Option<u64>,
    /// Not shown while no host acts on it; saved as it was stored.
    pub(super) on_model_error: bool,
    /// As [`Self::on_model_error`].
    pub(super) on_offline_use_local: bool,
    pub(super) failback_policy: v1::FailbackPolicy,
}

impl Default for PolicyDraft {
    fn default() -> Self {
        Self {
            base: None,
            entries_loaded_revision: None,
            dirty: false,
            chain_dirty: false,
            edits: 0,
            save: role_save::RoleSave::Idle,
            chain: Vec::new(),
            on_macro_quota: true,
            outage_after_secs: Some(60),
            on_model_error: false,
            on_offline_use_local: false,
            failback_policy: v1::FailbackPolicy::FailbackNewAgentsImmediately,
        }
    }
}

impl PolicyDraft {
    /// Keys of the models in the order, each once.
    pub(super) fn models(&self) -> Vec<String> {
        let mut models: Vec<String> = Vec::new();
        for route in &self.chain {
            if !route.model_key.is_empty() && !models.contains(&route.model_key) {
                models.push(route.model_key.clone());
            }
        }
        models
    }
}

/// True while edits to a role or to one of its approval rules are not stored by the host.
pub(in crate::views) fn has_unsaved_roles(session_id: EntityId, cx: &App) -> bool {
    models_state::peek(session_id, cx).is_some_and(|ui| ui.drafts.values().any(|draft| draft.dirty))
        || approvals::has_unsaved(session_id, None, cx)
}

/// As [`has_unsaved_roles`] for one role.
pub(super) fn is_unsaved(session_id: EntityId, role_key: &str, cx: &App) -> bool {
    models_state::peek(session_id, cx)
        .and_then(|ui| ui.drafts.get(role_key))
        .is_some_and(|draft| draft.dirty)
        || approvals::has_unsaved(session_id, Some(role_key), cx)
}

/// The role's draft, refreshed from the snapshot unless it has unsaved edits.
pub(super) fn hydrated_draft(
    session: &DesktopSession,
    role_key: &str,
    cx: &mut App,
) -> PolicyDraft {
    let snapshot = &session.snapshot;
    let policy = find_policy_for_role(snapshot, role_key);
    let base = role_policy_base(snapshot, role_key);
    let ui = models_ui(session.entity_id, cx);
    let cached = base
        .as_ref()
        .and_then(|(id, revision)| ui.entries.get(id).filter(|c| c.revision == *revision))
        .cloned();
    let needs_hydrate = match ui.drafts.get_mut(role_key) {
        None => true,
        Some(draft) => {
            draft.settle(&base);
            draft.needs_hydrate(&base)
        }
    };
    if needs_hydrate {
        let draft = hydrate_policy_draft_with_entries(snapshot, role_key, cached.as_ref());
        ui.drafts.insert(role_key.to_owned(), draft);
    } else if let (Some(policy), Some(cached)) = (policy, cached.as_ref())
        && let Some(draft) = ui.drafts.get_mut(role_key)
        && draft.base == base
        && !draft.chain_dirty
        && draft.entries_loaded_revision != Some(cached.revision)
    {
        apply_cached_fallback_entries(policy, cached, draft);
    }
    ui.drafts.get(role_key).cloned().unwrap_or_default()
}

/// Changes the draft the role shows and marks it unsaved.
pub(super) fn edit_draft(
    role_key: &str,
    edit: impl FnOnce(&mut PolicyDraft),
    cx: &mut Context<DesktopSession>,
) {
    let ui = models_ui(cx.entity_id(), cx);
    let Some(draft) = ui.drafts.get_mut(role_key) else {
        tracing::warn!(role_key, "an edit to a role that is not shown was ignored");
        return;
    };
    edit(draft);
    draft.mark_edited();
    cx.notify();
}

pub fn hydrate_role_fallback_chain(
    snapshot: &StoreSnapshot,
    role_key: &str,
) -> Vec<v1::RouteTarget> {
    let draft = hydrate_policy_draft_with_entries(snapshot, &role_key.to_ascii_lowercase(), None);
    draft.chain.iter().map(chain_draft_to_route).collect()
}

pub(super) fn find_policy_for_role<'a>(
    snapshot: &'a StoreSnapshot,
    role_key: &str,
) -> Option<&'a v1::FallbackPolicy> {
    snapshot.policies.values().find(|p| {
        matches!(
            p.scope.as_ref(),
            Some(v1::fallback_policy::Scope::RoleKey(rk)) if rk == role_key
        )
    })
}

pub(super) fn route_to_chain_draft(
    route: &v1::RouteTarget,
    trigger_override: Option<v1::FallbackTrigger>,
) -> ChainDraft {
    let execution_mode = route
        .execution_mode
        .and_then(|m| v1::RouteExecutionMode::try_from(m).ok())
        .unwrap_or(v1::RouteExecutionMode::LocalExecution);
    ChainDraft {
        harness_key: route.harness_key.clone(),
        model_key: route.model_key.clone(),
        pool_key: route.pool_key.clone(),
        environment_id: if route.environment_id.is_empty() {
            ENV_LOCAL.to_owned()
        } else {
            route.environment_id.clone()
        },
        effort_key: route.effort_key.clone(),
        execution_mode,
        trigger_override,
    }
}

pub(super) fn chain_draft_to_route(item: &ChainDraft) -> v1::RouteTarget {
    v1::RouteTarget {
        environment_id: item.environment_id.clone(),
        harness_key: item.harness_key.clone(),
        model_key: item.model_key.clone(),
        pool_key: item.pool_key.clone(),
        effort_key: item.effort_key.clone(),
        execution_mode: Some(item.execution_mode as i32),
    }
}

fn same_route_target(item: &ChainDraft, route: &v1::RouteTarget) -> bool {
    let route_env = if route.environment_id.is_empty() {
        ENV_LOCAL
    } else {
        route.environment_id.as_str()
    };
    item.environment_id == route_env
        && item.harness_key == route.harness_key
        && item.model_key == route.model_key
        && item.pool_key == route.pool_key
        && item.effort_key == route.effort_key
}

fn fallback_entries_to_chain_drafts(entries: &[v1::FallbackEntry]) -> Vec<ChainDraft> {
    let mut ordered: Vec<&v1::FallbackEntry> = entries.iter().collect();
    ordered.sort_by_key(|e| e.ordinal);
    ordered
        .into_iter()
        .filter_map(|e| {
            e.route
                .as_ref()
                .map(|r| route_to_chain_draft(r, e.trigger_override))
        })
        .collect()
}

/// The order the host tries: the role's own model, then the stored entries.
pub(super) fn ordered_chain(
    primary: Option<&v1::RouteTarget>,
    entries: &[v1::FallbackEntry],
) -> Vec<ChainDraft> {
    let mut chain = fallback_entries_to_chain_drafts(entries);
    if let Some(primary) = primary {
        let first = chain
            .iter()
            .position(|item| same_route_target(item, primary))
            .map_or_else(
                || route_to_chain_draft(primary, None),
                |at| chain.remove(at),
            );
        chain.insert(0, first);
    }
    chain
}

pub(super) fn hydrate_policy_draft_with_entries(
    snapshot: &StoreSnapshot,
    role_key: &str,
    cached_entries: Option<&CachedFallbackEntries>,
) -> PolicyDraft {
    let mut draft = PolicyDraft {
        base: role_policy_base(snapshot, role_key),
        ..PolicyDraft::default()
    };
    if let Some(pol) = find_policy_for_role(snapshot, role_key) {
        // The host reads rules without triggers as all of them off.
        let trig = pol.trigger.unwrap_or_default();
        draft.on_macro_quota = trig.on_macro_quota;
        draft.outage_after_secs = trig
            .on_provider_outage_after_secs
            .map(|s| s.max(MIN_OUTAGE_FAILOVER_SECS));
        draft.on_model_error = trig.on_model_error;
        draft.on_offline_use_local = trig.on_offline_use_local;
        if let Some(fb) = pol
            .failback
            .and_then(|v| v1::FailbackPolicy::try_from(v).ok())
        {
            draft.failback_policy = fb;
        }
        if let Some(cached) = cached_entries {
            apply_cached_fallback_entries(pol, cached, &mut draft);
            return draft;
        }
        draft.chain = ordered_chain(pol.primary.as_ref(), &[]);
    }
    draft
}

/// Id and revision of the rules saved for this role.
pub(super) fn role_policy_base(snapshot: &StoreSnapshot, role_key: &str) -> Option<(String, u64)> {
    find_policy_for_role(snapshot, role_key).map(|pol| {
        pol.r#ref
            .as_ref()
            .map_or_else(Default::default, |r| (r.id.clone(), r.revision))
    })
}

pub(super) fn chain_edits_ready(
    snapshot: &StoreSnapshot,
    role_key: &str,
    draft: &PolicyDraft,
) -> bool {
    let base = role_policy_base(snapshot, role_key);
    if draft.base != base {
        return false;
    }
    match base {
        Some((_, rev)) => draft.entries_loaded_revision == Some(rev),
        None => true,
    }
}
