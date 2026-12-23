//! The editable copy of a role's rules and how it is filled from the snapshot.

use super::*;

#[derive(Debug, Clone)]
pub(super) struct ChainDraft {
    pub(super) harness_key: String,
    pub(super) model_key: String,
    pub(super) pool_key: String,
    pub(super) environment_id: String,
    pub(super) effort_key: Option<String>,
    pub(super) display_label: String,
    pub(super) pool_badge: String,
    pub(super) health_meter: String,
    pub(super) execution_mode: v1::RouteExecutionMode,
    pub(super) trigger_override: Option<v1::FallbackTrigger>,
}

#[derive(Debug, Clone)]
pub(super) struct PolicyDraft {
    /// The role's own rules the values came from; `None` while it has none and shows defaults.
    pub(super) base: Option<(String, u64)>,
    pub(super) entries_loaded_revision: Option<u64>,
    pub(super) dirty: bool,
    pub(super) chain_dirty: bool,
    /// Counts edits, so a finished save can tell whether the draft moved on.
    pub(super) edits: u64,
    pub(super) save: role_save::RoleSave,
    pub(super) primary_in_chain: bool,
    pub(super) chain: Vec<ChainDraft>,
    pub(super) on_macro_quota: bool,
    pub(super) outage_after_secs: Option<u64>,
    pub(super) on_model_error: bool,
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
            primary_in_chain: true,
            chain: Vec::new(),
            on_macro_quota: true,
            outage_after_secs: Some(60),
            on_model_error: true,
            on_offline_use_local: true,
            failback_policy: v1::FailbackPolicy::FailbackNewAgentsImmediately,
        }
    }
}

/// True while a role's edits are not stored by the host.
pub(in crate::views) fn has_unsaved_roles(session_id: EntityId) -> bool {
    ui_state()
        .lock()
        .role_drafts
        .iter()
        .any(|((owner, _), draft)| *owner == session_id && draft.dirty)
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
    snapshot: &StoreSnapshot,
    trigger_override: Option<v1::FallbackTrigger>,
) -> ChainDraft {
    let harness_label = snapshot
        .harnesses
        .get(&route.harness_key)
        .map_or(route.harness_key.as_str(), |h| h.label.as_str());
    let model_id = format!("{}/{}", route.harness_key, route.model_key);
    let model_label = snapshot
        .models
        .get(&model_id)
        .map_or(route.model_key.as_str(), |m| m.label.as_str());
    let pool_badge = snapshot
        .pools
        .get(&route.pool_key)
        .map_or(route.pool_key.as_str(), |p| p.label.as_str())
        .to_owned();
    let health_meter = snapshot
        .accounts
        .values()
        .find(|a| a.harness_key == route.harness_key)
        .and_then(|a| {
            let aid = a.r#ref.as_ref().map(|r| r.id.as_str()).unwrap_or("");
            account_quota_display(snapshot, a, aid)
                .0
                .map(|pct| format!("{}%", (pct * 100.0).round() as u32))
        })
        .unwrap_or_else(|| "—".to_owned());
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
        display_label: format!("{harness_label} · {model_label}"),
        pool_badge,
        health_meter,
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

pub(super) fn same_route_target(item: &ChainDraft, route: &v1::RouteTarget) -> bool {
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

pub(super) fn fallback_entries_to_chain_drafts(
    entries: &[v1::FallbackEntry],
    snapshot: &StoreSnapshot,
) -> Vec<ChainDraft> {
    let mut ordered: Vec<&v1::FallbackEntry> = entries.iter().collect();
    ordered.sort_by_key(|e| e.ordinal);
    ordered
        .into_iter()
        .filter_map(|e| {
            e.route
                .as_ref()
                .map(|r| route_to_chain_draft(r, snapshot, e.trigger_override))
        })
        .collect()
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
    let role_policy = find_policy_for_role(snapshot, role_key);
    let policy = role_policy.or_else(|| {
        snapshot.policies.values().find(|p| {
            matches!(
                p.scope.as_ref(),
                Some(v1::fallback_policy::Scope::PoolKey(_))
            )
        })
    });
    if let Some(pol) = policy {
        if let Some(trig) = pol.trigger.as_ref() {
            draft.on_macro_quota = trig.on_macro_quota;
            draft.outage_after_secs = trig
                .on_provider_outage_after_secs
                .map(|s| s.max(MIN_OUTAGE_FAILOVER_SECS));
            draft.on_model_error = trig.on_model_error;
            draft.on_offline_use_local = trig.on_offline_use_local;
        }
        if let Some(fb) = pol
            .failback
            .and_then(|v| v1::FailbackPolicy::try_from(v).ok())
        {
            draft.failback_policy = fb;
        }
        if let Some(cached) = cached_entries {
            apply_cached_fallback_entries(snapshot, pol, cached, &mut draft);
            return draft;
        }
        if let Some(primary) = pol.primary.as_ref() {
            draft.chain = vec![route_to_chain_draft(primary, snapshot, None)];
            draft.primary_in_chain = true;
        }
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
