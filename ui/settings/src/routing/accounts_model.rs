//! What the Accounts table shows: one row per account, its quota, reset and state, and the summary line.

use super::*;
use akort_ui_kit::components::Tone;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Quota {
    Used(f32),
    Slots { used: u64, total: u64 },
    Unknown,
}

impl Quota {
    pub(super) fn fraction(self) -> Option<f32> {
        match self {
            Self::Used(fraction) => Some(fraction),
            Self::Slots { used, total } => Some((used as f32 / total as f32).clamp(0.0, 1.0)),
            Self::Unknown => None,
        }
    }

    pub(super) fn text(self) -> String {
        match self {
            Self::Used(fraction) => format!("{}% used", (fraction * 100.0).round() as u32),
            Self::Slots { used, total } => format!("{used} of {total} slots"),
            Self::Unknown => "Not reported".to_owned(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AccountState {
    Active,
    OutOfQuota,
    Pausing,
    NotResponding,
    TurnedOff,
    Disconnecting,
    Disconnected,
    /// The provider or the proxy refused its login or key.
    Rejected,
    Unknown,
}

impl AccountState {
    pub(super) const fn pill(self) -> (&'static str, Tone) {
        match self {
            Self::Active => ("Active", Tone::Positive),
            Self::OutOfQuota => ("Out of quota", Tone::Warn),
            Self::Pausing => ("Pausing", Tone::Warn),
            Self::NotResponding => ("Not responding", Tone::Danger),
            Self::TurnedOff => ("Turned off", Tone::Neutral),
            Self::Disconnecting => ("Disconnecting", Tone::Danger),
            Self::Disconnected => ("Disconnected", Tone::Danger),
            Self::Rejected => ("Rejected", Tone::Danger),
            Self::Unknown => ("Not checked yet", Tone::Neutral),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct AccountRow {
    /// The account's id, or its sign-in source's while the host reports no account for it.
    pub(super) id: String,
    pub(super) label: String,
    pub(super) quota: Quota,
    pub(super) resets_at: Option<i64>,
    pub(super) state: AccountState,
}

impl AccountRow {
    pub(super) fn counts_down(&self, now: i64) -> bool {
        self.resets_at.is_some_and(|at| at > now)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct ProviderRows {
    pub(super) key: String,
    pub(super) label: String,
    pub(super) accounts: Vec<AccountRow>,
}

/// "2h 25m", rounded up to the minute so a countdown never promises too little.
pub(super) fn duration_text(secs: i64) -> String {
    if secs < 60 {
        return format!("{secs}s");
    }
    let mins = secs.saturating_add(59) / 60;
    let (days, hours, mins) = (mins / 1440, mins % 1440 / 60, mins % 60);
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {mins:02}m")
    } else {
        format!("{mins}m")
    }
}

pub(super) fn reset_text(resets_at: Option<i64>, now: i64) -> String {
    match resets_at {
        None => "—".to_owned(),
        Some(at) if at <= now => "soon".to_owned(),
        Some(at) => format!("in {}", duration_text(at - now)),
    }
}

/// The window that limits the account now: the fullest one, as the host ranks accounts.
fn limiting_window<'a>(
    snapshot: &'a StoreSnapshot,
    id: &str,
    now: i64,
) -> Option<&'a v1::QuotaWindow> {
    let reset = |q: &v1::QuotaWindow| q.resets_at.as_ref().map(|at| at.seconds);
    let live = |q: &v1::QuotaWindow| reset(q).is_none_or(|at| at > now);
    snapshot
        .quotas
        .values()
        .filter(|q| q.account_key == id && q.used_fraction.is_finite())
        .max_by(|a, b| {
            live(a)
                .cmp(&live(b))
                .then(a.used_fraction.total_cmp(&b.used_fraction))
                .then(reset(a).cmp(&reset(b)))
        })
}

/// The host's text about a login or key that was rejected, while that holds.
pub(super) fn rejection(account: &v1::Account) -> Option<&str> {
    account
        .sign_in_required
        .as_deref()
        .filter(|text| !text.is_empty())
}

fn account_state(
    status: Option<v1::AccountLifecycleStatus>,
    in_cooldown: bool,
    account: Option<&v1::Account>,
) -> AccountState {
    use v1::AccountLifecycleStatus as Status;
    let pending = account
        .and_then(|a| a.pending_status)
        .and_then(|s| Status::try_from(s).ok());
    let failing = account
        .and_then(|a| a.health)
        .and_then(|h| v1::AccountHealth::try_from(h).ok())
        .is_some_and(|h| {
            matches!(
                h,
                v1::AccountHealth::Degraded | v1::AccountHealth::Unhealthy
            )
        });
    match status {
        Some(Status::AccountStatusDisabled) => AccountState::TurnedOff,
        Some(Status::AccountStatusDisconnected) => AccountState::Disconnected,
        _ if pending == Some(Status::AccountStatusDisconnected) => AccountState::Disconnecting,
        _ if account.and_then(rejection).is_some() => AccountState::Rejected,
        _ if in_cooldown => AccountState::OutOfQuota,
        Some(Status::AccountStatusDraining) => AccountState::Pausing,
        Some(_) if failing => AccountState::NotResponding,
        Some(_) => AccountState::Active,
        None => AccountState::Unknown,
    }
}

fn account_row(
    snapshot: &StoreSnapshot,
    id: &str,
    account: Option<&v1::Account>,
    sources: &[UnifiedAccountRow],
    now: i64,
) -> AccountRow {
    use v1::AccountLifecycleStatus as Status;
    let status = account
        .and_then(|a| a.status)
        .and_then(|s| Status::try_from(s).ok())
        .or_else(|| sources.iter().find_map(|s| s.account_status));
    let cooling = status == Some(Status::AccountStatusCooldown)
        || account.is_some_and(|a| a.pending_status == Some(Status::AccountStatusCooldown as i32))
        || sources.iter().any(|s| s.in_cooldown);
    let mut state = account_state(status, cooling, account);
    if !sources.is_empty() && sources.iter().all(|s| !s.enabled) {
        state = AccountState::TurnedOff;
    }
    let window = limiting_window(snapshot, id, now);
    let slots = account.and_then(|a| a.slots_used.zip(a.slots_total));
    let quota = match (window, slots) {
        (Some(window), _) => Quota::Used((window.used_fraction as f32).clamp(0.0, 1.0)),
        (None, Some((used, total))) if total > 0 => Quota::Slots { used, total },
        _ => Quota::Unknown,
    };
    let account_reset = account
        .and_then(|a| a.resets_at.as_ref())
        .map(|at| at.seconds);
    let window_reset = window
        .and_then(|w| w.resets_at.as_ref())
        .map(|at| at.seconds);
    let resets_at = if state == AccountState::OutOfQuota {
        account_reset.or(window_reset)
    } else {
        window_reset.or(account_reset)
    };
    let label = account
        .map(|a| a.label.trim())
        .filter(|label| !label.is_empty())
        .or_else(|| sources.first().map(|s| s.label.as_str()))
        .unwrap_or(id);
    AccountRow {
        id: id.to_owned(),
        label: label.to_owned(),
        quota,
        resets_at,
        state,
    }
}

/// The id of the row a sign-in source belongs to.
pub(super) fn row_id(source: &UnifiedAccountRow) -> &str {
    source.account_id.as_deref().unwrap_or(&source.source_id)
}

/// The accounts of one provider, in the order and with the state every page shows.
pub(super) fn provider_accounts(
    snapshot: &StoreSnapshot,
    harness_key: &str,
    now: i64,
) -> Vec<AccountRow> {
    let mut sources: HashMap<String, Vec<UnifiedAccountRow>> = HashMap::new();
    let own_sources = snapshot
        .account_sources
        .values()
        .filter(|s| providers::same_provider(&s.harness_key, harness_key));
    for source in own_sources {
        let row = build_unified_account_row(snapshot, source, now);
        let id = row_id(&row).to_owned();
        sources.entry(id).or_default().push(row);
    }
    for rows in sources.values_mut() {
        rows.sort_by_key(|row| row.priority);
    }
    let mut rows: Vec<(u32, AccountRow)> = Vec::new();
    for (id, account) in snapshot.accounts.iter() {
        if providers::same_provider(&account.harness_key, harness_key) {
            let own = sources.remove(id).unwrap_or_default();
            let priority = own.first().map_or(u32::MAX, |s| s.priority);
            rows.push((
                priority,
                account_row(snapshot, id, Some(account), &own, now),
            ));
        }
    }
    for (id, own) in sources {
        let priority = own.first().map_or(u32::MAX, |s| s.priority);
        rows.push((priority, account_row(snapshot, &id, None, &own, now)));
    }
    rows.sort_by(|(pa, a), (pb, b)| {
        pa.cmp(pb)
            .then_with(|| a.label.cmp(&b.label))
            .then_with(|| a.id.cmp(&b.id))
    });
    let off = snapshot.harnesses.values().any(|h| {
        providers::same_provider(&h.harness_key, harness_key)
            && h.connection == Some(v1::HarnessConnection::Disabled as i32)
    });
    rows.into_iter()
        .map(|(_, mut row)| {
            if off {
                row.state = AccountState::TurnedOff;
            }
            row
        })
        .collect()
}

/// Every provider with accounts, then the ones an account can be added for.
pub(super) fn table_rows(snapshot: &StoreSnapshot, now: i64) -> Vec<ProviderRows> {
    let addable = account_setup::setup_choices(snapshot);
    let can_add = |key: &str| {
        addable
            .iter()
            .any(|choice| providers::same_provider(&choice.provider, key))
    };
    let mut keys: Vec<String> = build_matrix_rows(snapshot, &HashMap::new())
        .into_iter()
        .map(|row| row.harness_key)
        .collect();
    keys.extend(providers::unlisted_providers(snapshot));
    for choice in &addable {
        if !keys
            .iter()
            .any(|key| providers::same_provider(key, &choice.provider))
        {
            keys.push(choice.provider.to_string());
        }
    }
    let mut rows: Vec<ProviderRows> = keys
        .into_iter()
        .map(|key| ProviderRows {
            label: providers::provider_label(snapshot, &key),
            accounts: provider_accounts(snapshot, &key, now),
            key,
        })
        .filter(|row| !row.accounts.is_empty() || can_add(&row.key))
        .collect();
    rows.sort_by_key(|row| row.accounts.is_empty());
    rows
}

fn trouble(name: &str, row: &AccountRow, now: i64) -> Option<String> {
    Some(match row.state {
        AccountState::Active => return None,
        AccountState::OutOfQuota => match row.resets_at {
            Some(at) if at > now => format!(
                "{name} is out of quota for another {}.",
                duration_text(at - now)
            ),
            Some(_) => format!("{name} is out of quota and should be back soon."),
            None => format!("{name} is out of quota."),
        },
        AccountState::Pausing => format!("{name} takes no new agents."),
        AccountState::NotResponding => format!("{name} is not responding."),
        AccountState::TurnedOff => format!("{name} is turned off."),
        AccountState::Disconnecting => format!("{name} is disconnecting."),
        AccountState::Disconnected => format!("{name} is disconnected."),
        AccountState::Rejected => format!("{name} was rejected by its provider."),
        AccountState::Unknown => format!("{name} has not been checked yet."),
    })
}

/// "6 of 7 accounts ready. Codex Studio is out of quota for another 2h 25m."
pub(super) fn summary(rows: &[ProviderRows], now: i64) -> Option<String> {
    const NAMED: usize = 2;
    let accounts: Vec<(&ProviderRows, &AccountRow)> = rows
        .iter()
        .flat_map(|provider| provider.accounts.iter().map(move |row| (provider, row)))
        .collect();
    let total = accounts.len();
    let mut troubled: Vec<&(&ProviderRows, &AccountRow)> = accounts
        .iter()
        .filter(|(_, row)| row.state != AccountState::Active)
        .collect();
    troubled.sort_by_key(|(_, row)| row.state != AccountState::OutOfQuota);
    let ready = total - troubled.len();
    let noun = if total == 1 { "account" } else { "accounts" };
    let mut parts = match (total, ready) {
        (0, _) => return None,
        (1, 1) => return Some("Your account is ready.".to_owned()),
        (_, ready) if ready == total => return Some(format!("All {total} accounts are ready.")),
        _ => vec![format!("{ready} of {total} {noun} ready.")],
    };
    parts.extend(troubled.iter().take(NAMED).filter_map(|(provider, row)| {
        trouble(&format!("{} {}", provider.label, row.label), row, now)
    }));
    match troubled.len().saturating_sub(NAMED) {
        0 => {}
        1 => parts.push("1 more is not ready.".to_owned()),
        more => parts.push(format!("{more} more are not ready.")),
    }
    Some(parts.join(" "))
}

/// True while any reset on screen is still ahead, so the text has to count down.
pub(super) fn counts_down(rows: &[ProviderRows], now: i64) -> bool {
    rows.iter()
        .flat_map(|provider| &provider.accounts)
        .any(|row| row.counts_down(now))
}

#[derive(Default)]
struct DemoClock(HashMap<EntityId, Instant>);

impl gpui::Global for DemoClock {}

/// Wall clock, or for the demo backend its fixed day plus the time the page has been in use.
pub(crate) fn now_unix_secs(session: &DesktopSession, cx: &mut Context<DesktopSession>) -> i64 {
    if !session.is_shadow() {
        return chrono::Utc::now().timestamp();
    }
    let now = cx.background_executor().now();
    let clock = cx.default_global::<DemoClock>();
    let started = *clock.0.entry(session.entity_id).or_insert(now);
    let elapsed = now.saturating_duration_since(started).as_secs();
    akort_client::shadow::atlas::epoch_time().timestamp() + elapsed as i64
}

#[cfg(test)]
#[path = "accounts_model_tests.rs"]
mod tests;
