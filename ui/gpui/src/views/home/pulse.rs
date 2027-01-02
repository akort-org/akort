//! One quiet line: provider quota left and this host's connection.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use akort_client::StoreSnapshot;
use gpui::{
    AnyElement, ClickEvent, Context, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};

use crate::v1;
use akort_ui_chat::agent_chat::header::harness_display;
use akort_ui_kit::components;
use akort_ui_kit::theme;
use akort_ui_session::session::{DesktopSession, sorted_account_sources};
use akort_ui_settings::routing::build_unified_account_row;

use super::row;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderQuota {
    pub harness_key: String,
    pub label: String,
    pub percent_left: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostPulse {
    pub name: String,
    pub online: bool,
}

pub(super) fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Tightest measured window per provider: its first enabled source, else its roomiest active account.
pub fn provider_quotas(snapshot: &StoreSnapshot, now_unix_secs: i64) -> Vec<ProviderQuota> {
    let mut out: Vec<ProviderQuota> = Vec::new();
    for source in sorted_account_sources(snapshot) {
        if !source.enabled || out.iter().any(|q| q.harness_key == source.harness_key) {
            continue;
        }
        let account = build_unified_account_row(snapshot, source, now_unix_secs);
        let Some(used) = [&account.quota_5h, &account.quota_7d]
            .into_iter()
            .flatten()
            .map(|quota| quota.used_fraction)
            .reduce(f32::max)
        else {
            continue;
        };
        out.push(quota(snapshot, account.harness_key, f64::from(used)));
    }
    let mut unmanaged: BTreeMap<&str, f64> = BTreeMap::new();
    for (key, account) in snapshot.accounts.iter() {
        let harness = account.harness_key.as_str();
        let active = Some(v1::AccountLifecycleStatus::AccountStatusActive as i32);
        let has_source = snapshot
            .account_sources
            .values()
            .any(|source| source.harness_key == harness);
        if harness.is_empty() || has_source || account.status != active {
            continue;
        }
        let tightest = snapshot
            .quotas
            .values()
            .filter(|window| window.account_key == *key)
            .map(|window| window.used_fraction)
            .reduce(f64::max);
        if let Some(used) = tightest {
            unmanaged
                .entry(harness)
                .and_modify(|best| *best = best.min(used))
                .or_insert(used);
        }
    }
    out.extend(
        unmanaged
            .into_iter()
            .map(|(harness, used)| quota(snapshot, harness.to_owned(), used)),
    );
    out.sort_by(|a, b| a.label.cmp(&b.label));
    out
}

fn quota(snapshot: &StoreSnapshot, harness_key: String, used_fraction: f64) -> ProviderQuota {
    ProviderQuota {
        label: harness_display(snapshot, &harness_key),
        harness_key,
        percent_left: ((1.0 - used_fraction.clamp(0.0, 1.0)) * 100.0).round() as u32,
    }
}

pub fn host_pulse(snapshot: &StoreSnapshot) -> Option<HostPulse> {
    let env = snapshot.environments.get(&snapshot.environment_id)?;
    let name = env.name.trim();
    (!name.is_empty()).then(|| HostPulse {
        name: name.to_owned(),
        online: snapshot.is_online(&snapshot.environment_id),
    })
}

pub(super) fn render_pulse(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let quotas = provider_quotas(&session.snapshot, now_unix_secs());
    let host = host_pulse(&session.snapshot);
    if quotas.is_empty() && host.is_none() {
        return None;
    }
    let size = theme::size::CHROME_SMALL + bump;
    let mut parts: Vec<AnyElement> = quotas
        .into_iter()
        .map(|quota| {
            let color = if quota.percent_left <= 10 {
                theme::NEEDS_YOU_DOT
            } else {
                theme::MUTED
            };
            components::text(
                size,
                color,
                format!("{} {}% left", quota.label, quota.percent_left),
            )
            .into_any_element()
        })
        .collect();
    if let Some(host) = host {
        let (dot, label) = if host.online {
            (theme::RUNNING_DOT, host.name)
        } else {
            (theme::NEEDS_YOU_DOT, format!("{} offline", host.name))
        };
        let selector = format!("home-host:{label}");
        parts.push(
            row()
                .debug_selector(move || selector)
                .gap(px(6.0))
                .child(div().flex_none().size(px(6.0)).rounded_full().bg(dot))
                .child(components::text(size, theme::BODY, label))
                .into_any_element(),
        );
    }
    let mut pill = row()
        .id("home-pulse")
        .debug_selector(|| "home-pulse".to_owned())
        .flex_none()
        .gap(px(8.0))
        .h(px(24.0))
        .px(px(10.0))
        .rounded_full()
        .bg(theme::NAV)
        .border_1()
        .border_color(theme::HAIRLINE)
        .hover(|s| s.bg(theme::RAISED).border_color(theme::HOVER_EDGE))
        .cursor_pointer()
        .tooltip(components::text_tooltip("Accounts and connection"))
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
            cx.stop_propagation();
            s.toggle_account_popover(cx);
        }));
    for (index, part) in parts.into_iter().enumerate() {
        if index > 0 {
            pill = pill.child(components::text(size, theme::DISABLED, "·"));
        }
        pill = pill.child(part);
    }
    Some(pill.into_any_element())
}
