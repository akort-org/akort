//! Account rows: quota bars, cooldown and labels built from the snapshot.

use akort_accounts::upstream_identity::{is_derived_identity, is_placeholder_identity};

use super::*;

#[derive(Debug, Clone, PartialEq)]
pub struct QuotaBarModel {
    pub window_label: &'static str,
    pub used_fraction: f32,
    pub pct_label: String,
    pub resets_label: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UnifiedAccountRow {
    pub source_id: String,
    pub harness_key: String,
    pub label: String,
    pub kind: v1::AccountSourceKind,
    pub kind_label: &'static str,
    pub priority: u32,
    pub enabled: bool,
    pub refresh_owner_label: &'static str,
    pub upstream_identity: String,
    pub endpoint_or_home: Option<String>,
    pub secret_ref_configured: bool,
    pub quota_5h: Option<QuotaBarModel>,
    pub quota_7d: Option<QuotaBarModel>,
    pub in_cooldown: bool,
    pub cooldown_remaining_secs: Option<u64>,
    pub cooldown_label: Option<String>,
    pub account_id: Option<String>,
    pub account_status: Option<v1::AccountLifecycleStatus>,
    pub pinned_count: usize,
}

pub(super) fn account_source_kind(source: &v1::AccountSource) -> v1::AccountSourceKind {
    source
        .kind
        .and_then(|kind| v1::AccountSourceKind::try_from(kind).ok())
        .unwrap_or(v1::AccountSourceKind::Local)
}

/// True for the row the host makes up for an account that has no sign-in of its own; its folder does not exist.
pub(super) fn is_stand_in(source: &v1::AccountSource) -> bool {
    let id = source.r#ref.as_ref().map_or("", |r| r.id.as_str());
    let made_up = match account_source_kind(source) {
        v1::AccountSourceKind::Local => {
            source.home_path.as_deref() == Some(&format!("/legacy/accounts/{id}"))
        }
        v1::AccountSourceKind::Custom => source.harness_key == "local_v1",
        v1::AccountSourceKind::Cliproxy => false,
    };
    made_up && source.upstream_identity == format!("legacy:{id}")
}

/// The identity a person typed for a sign-in; `None` for the keys the host and this app make up.
pub(super) fn typed_identity<'a>(source_id: &str, identity: &'a str) -> Option<&'a str> {
    let identity = identity.trim();
    let made_up = identity.is_empty()
        || is_placeholder_identity(identity)
        || is_derived_identity(identity)
        || ["proxy", "custom", "legacy"]
            .iter()
            .any(|kind| identity == format!("{kind}:{source_id}"));
    (!made_up).then_some(identity)
}

fn account_source_kind_label(kind: v1::AccountSourceKind) -> &'static str {
    match kind {
        v1::AccountSourceKind::Local => "Local",
        v1::AccountSourceKind::Cliproxy => "CLIProxy",
        v1::AccountSourceKind::Custom => "Custom",
    }
}

fn account_refresh_owner_label(source: &v1::AccountSource) -> &'static str {
    match source
        .refresh_owner
        .and_then(|owner| v1::AccountRefreshOwner::try_from(owner).ok())
    {
        Some(v1::AccountRefreshOwner::LocalHarness) => "Local harness",
        Some(v1::AccountRefreshOwner::Cliproxy) => "CLIProxy",
        Some(v1::AccountRefreshOwner::None) | None => "None",
    }
}

fn format_quota_resets_label(resets_at: Option<i64>, now_unix_secs: i64) -> String {
    let Some(reset) = resets_at else {
        return "—".to_owned();
    };
    let delta = reset.saturating_sub(now_unix_secs);
    if delta <= 0 {
        return "Ready".to_owned();
    }
    if delta >= 86_400 {
        let days = delta / 86_400;
        let hours = (delta % 86_400) / 3600;
        format!("{days}d {hours:02}h")
    } else if delta >= 3600 {
        let hours = delta / 3600;
        let mins = (delta % 3600) / 60;
        format!("{hours}h {mins:02}m")
    } else if delta >= 60 {
        format!("{}m", delta / 60)
    } else {
        format!("{delta}s")
    }
}

fn quota_bar_model(
    window_label: &'static str,
    quota: Option<&v1::QuotaWindow>,
    now_unix_secs: i64,
) -> Option<QuotaBarModel> {
    let quota = quota?;
    let used_fraction = (quota.used_fraction as f32).clamp(0.0, 1.0);
    Some(QuotaBarModel {
        window_label,
        used_fraction,
        pct_label: format!("{}%", (used_fraction * 100.0).round() as u32),
        resets_label: format_quota_resets_label(
            quota.resets_at.as_ref().map(|ts| ts.seconds),
            now_unix_secs,
        ),
    })
}

pub fn build_unified_account_row(
    snapshot: &StoreSnapshot,
    source: &v1::AccountSource,
    now_unix_secs: i64,
) -> UnifiedAccountRow {
    let source_id = source
        .r#ref
        .as_ref()
        .map(|r| r.id.clone())
        .unwrap_or_default();
    let status = snapshot.account_source_status(&source_id);
    let kind = account_source_kind(source);
    let (window_5h, window_7d, in_cooldown_raw, account) = match status {
        Some(status) => (
            status.window_5h,
            status.window_7d,
            status.in_cooldown,
            status.account,
        ),
        None => (None, None, None, None),
    };
    let account_id = account
        .and_then(|account| account.r#ref.as_ref().map(|r| r.id.clone()))
        .filter(|id| !id.is_empty());
    let account_status = account
        .and_then(|account| account.status)
        .and_then(|status| v1::AccountLifecycleStatus::try_from(status).ok());
    let in_cooldown = in_cooldown_raw.unwrap_or_else(|| {
        account_status == Some(v1::AccountLifecycleStatus::AccountStatusCooldown)
    });
    let resets_at_secs = window_5h
        .and_then(|q| q.resets_at.as_ref().map(|ts| ts.seconds))
        .or_else(|| account.and_then(|a| a.resets_at.as_ref().map(|ts| ts.seconds)));
    let cooldown_remaining_secs = if in_cooldown {
        cooldown_remaining_secs(resets_at_secs, now_unix_secs)
    } else {
        None
    };
    let cooldown_label =
        cooldown_remaining_secs.map(|secs| format!("Cooldown {}", format_cooldown_countdown(secs)));
    let pinned_count = account
        .and_then(|account| account.r#ref.as_ref().map(|r| r.id.clone()))
        .filter(|id| !id.is_empty())
        .map_or_else(|| snapshot.pins_on(&source_id), |id| snapshot.pins_on(&id));
    let label = if source.label.trim().is_empty() {
        let kind = account_source_kind_label(kind);
        match typed_identity(&source_id, &source.upstream_identity) {
            Some(identity) => format!("{kind} · {identity}"),
            None => kind.to_owned(),
        }
    } else {
        source.label.clone()
    };
    let endpoint_or_home = source.base_url.clone().or_else(|| source.home_path.clone());

    UnifiedAccountRow {
        source_id,
        harness_key: source.harness_key.clone(),
        label,
        kind,
        kind_label: account_source_kind_label(kind),
        priority: source.priority,
        enabled: source.enabled,
        refresh_owner_label: account_refresh_owner_label(source),
        upstream_identity: source.upstream_identity.clone(),
        endpoint_or_home,
        secret_ref_configured: source.secret_ref.is_some(),
        quota_5h: quota_bar_model("5h", window_5h, now_unix_secs),
        quota_7d: quota_bar_model("7d", window_7d, now_unix_secs),
        in_cooldown,
        cooldown_remaining_secs,
        cooldown_label,
        account_id,
        account_status,
        pinned_count,
    }
}

pub fn unified_account_rows_for_harness(
    snapshot: &StoreSnapshot,
    harness_key: &str,
    now_unix_secs: i64,
) -> Vec<UnifiedAccountRow> {
    snapshot
        .account_sources_for_harness(harness_key)
        .into_iter()
        .map(|source| build_unified_account_row(snapshot, source, now_unix_secs))
        .collect()
}

pub fn reorder_source_ids(ids: &[String], from_idx: usize, to_idx: usize) -> Option<Vec<String>> {
    if from_idx >= ids.len() || to_idx >= ids.len() || from_idx == to_idx {
        return None;
    }
    let mut next = ids.to_vec();
    let moved = next.remove(from_idx);
    next.insert(to_idx, moved);
    Some(next)
}

pub fn move_source_by_delta(ids: &[String], source_id: &str, delta: isize) -> Option<Vec<String>> {
    let from_idx = ids.iter().position(|id| id == source_id)?;
    if delta == 0 {
        return None;
    }
    let to_idx = from_idx.checked_add_signed(delta)?;
    reorder_source_ids(ids, from_idx, to_idx)
}

fn format_reset_delta(resets_secs: Option<i64>, measured_secs: Option<i64>) -> String {
    let Some(reset) = resets_secs else {
        return "—".to_owned();
    };
    if let Some(now) = measured_secs {
        let diff_secs = reset.saturating_sub(now);
        if diff_secs <= 0 {
            return "Soon".to_owned();
        }
        let mins = (diff_secs + 59) / 60;
        let hours = mins / 60;
        let rem_mins = mins % 60;
        if hours > 0 {
            return format!("{hours}h {rem_mins:02}m");
        }
        return format!("{rem_mins}m");
    }
    let mins = ((reset.rem_euclid(86_400)) / 60) as u32;
    format!("{:02}:{:02} UTC", mins / 60, mins % 60)
}

pub(super) fn account_quota_display(
    snapshot: &StoreSnapshot,
    account: &v1::Account,
    account_id: &str,
) -> (Option<f32>, String, String) {
    let quota = snapshot
        .quotas
        .values()
        .filter(|q| q.account_key == account_id)
        .min_by_key(|q| if q.window_key == "five_hour" { 0 } else { 1 });

    let (quota_pct, resets_str) = if let Some(q) = quota {
        let pct = (q.used_fraction as f32).clamp(0.0, 1.0);
        let resets = format_reset_delta(
            q.resets_at
                .as_ref()
                .or(account.resets_at.as_ref())
                .map(|t| t.seconds),
            q.measured_at
                .as_ref()
                .or(account.measured_at.as_ref())
                .map(|t| t.seconds),
        );
        (Some(pct), resets)
    } else if let (Some(used), Some(total)) = (account.slots_used, account.slots_total)
        && total > 0
    {
        let pct = (used as f32 / total as f32).clamp(0.0, 1.0);
        (Some(pct), format!("{used}/{total} slots"))
    } else {
        (
            None,
            format_reset_delta(
                account.resets_at.as_ref().map(|t| t.seconds),
                account.measured_at.as_ref().map(|t| t.seconds),
            ),
        )
    };

    let cache_str = account
        .cache_rate
        .map(|rate| format!("{}%", (rate * 100.0).round() as u32))
        .unwrap_or_else(|| "—".to_owned());

    (quota_pct, resets_str, cache_str)
}

pub(super) fn account_pool_key(snapshot: &StoreSnapshot, harness_key: &str) -> Option<String> {
    snapshot
        .pools
        .values()
        .find(|p| p.harness_key == harness_key)
        .map(|p| p.pool_key.clone())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use super::*;

    #[test]
    fn account_quota_uses_real_snapshot_data_without_fabrication() {
        let mut quotas = BTreeMap::new();
        quotas.insert(
            "quota-codex-north-5h".to_owned(),
            v1::QuotaWindow {
                r#ref: None,
                account_key: "codex-north".to_owned(),
                window_key: "five_hour".to_owned(),
                used_fraction: 0.73,
                resets_at: None,
                measured_at: None,
            },
        );
        let snap = StoreSnapshot {
            quotas: Arc::new(quotas),
            ..StoreSnapshot::default()
        };
        let acct = v1::Account {
            r#ref: Some(v1::Ref {
                kind: "account".to_owned(),
                id: "codex-north".to_owned(),
                revision: 1,
                environment_id: ENV_LOCAL.to_owned(),
            }),
            harness_key: HARNESS_CODEX.to_owned(),
            label: "North".to_owned(),
            cache_rate: Some(0.91),
            ..Default::default()
        };
        let (pct, resets, cache) = account_quota_display(&snap, &acct, "codex-north");
        assert!((pct.unwrap() - 0.73).abs() < 1e-5);
        assert_eq!(resets, "—");
        assert_eq!(cache, "91%");
        assert_eq!(format_reset_delta(Some(7200), Some(0)), "2h 00m");
        assert_eq!(format_reset_delta(Some(1080), Some(0)), "18m");

        // Account with no quota window and no slots reports None (no fabricated %) and "—".
        let empty_acct = v1::Account {
            harness_key: HARNESS_CLAUDE.to_owned(),
            label: "Empty".to_owned(),
            ..Default::default()
        };
        let (pct_none, resets_none, cache_none) =
            account_quota_display(&snap, &empty_acct, "claude-empty");
        assert_eq!(pct_none, None);
        assert_eq!(resets_none, "—");
        assert_eq!(cache_none, "—");
    }
}
