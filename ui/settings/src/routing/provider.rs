//! One provider: its accounts, the agents on them, the sign-in order and what it supports.

use super::*;
use crate::settings::page::{content_width, first_time};
use crate::settings::parts::{anchor_target, disclosure_row, open_at_anchor, page_title};
use akort_ui_kit::form::section;
use akort_ui_session::session::{CaptureSettings, SettingsAnchor};
use pools::PoolAccount;

const ORDER_KEY: &str = "provider-sign-in-order";
const SUPPORTS_KEY: &str = "provider-supports";
pub(super) const AGENTS: SettingsAnchor = SettingsAnchor::Section("agents");
pub(super) const HANDOFFS: SettingsAnchor = SettingsAnchor::Section("handoffs");
const SUPPORTS: SettingsAnchor = SettingsAnchor::Section("supports");

/// A control whose element id is also the selector tests click it by.
pub(super) fn named(
    id: impl Into<String>,
    build: impl FnOnce(SharedString) -> gpui::Stateful<Div>,
) -> gpui::Stateful<Div> {
    let id = id.into();
    build(id.clone().into()).debug_selector(move || id)
}

pub(super) fn count(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

/// Described by the host, registered, or in use.
fn is_known(snapshot: &StoreSnapshot, key: &str) -> bool {
    akort_ui_session::providers::descriptor(snapshot, key).is_some()
        || snapshot
            .harnesses
            .values()
            .any(|h| providers::same_provider(&h.harness_key, key))
        || snapshot
            .accounts
            .values()
            .any(|a| providers::same_provider(&a.harness_key, key))
        || snapshot
            .account_sources
            .values()
            .any(|s| providers::same_provider(&s.harness_key, key))
}

pub(crate) fn render_provider(
    session: &DesktopSession,
    harness_key: &str,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let bump = layout.type_bump;
    let snapshot = &session.snapshot;
    if !is_known(snapshot, harness_key) {
        return render_unknown(harness_key, bump, cx);
    }
    account_setup::show_provider(harness_key);
    let target = account_setup::AccountTarget::of(snapshot, harness_key);
    let harness = normalize_account_harness(harness_key);
    let now = accounts_model::now_unix_secs(session, cx);
    let accounts = pools::pool_accounts(snapshot, &harness, now);
    ensure_cooldown_ticker(accounts.iter().any(|a| a.row.counts_down(now)), cx);
    follow_anchor(session, &accounts, cx);

    let label = providers::provider_label(snapshot, harness_key);
    let order = render_sign_in_order(session, &harness, &label, now, bump, cx);
    let supports = render_supports(session, harness_key, &label, bump, cx);
    let narrow = content_width(layout) < pool_account::WIDE_ROW_W;
    let list = if accounts.is_empty() {
        pools::render_empty(&target, &label)
    } else {
        pools::render_accounts_card(session, &accounts, narrow, now, bump, cx)
    };
    col()
        .gap(px(24.0))
        .child(render_header(session, &target, &label, &accounts, bump, cx))
        .children(sources::render_login_state(bump, cx))
        .children(renewal::render_renewals(session, bump, cx))
        .child(list)
        .child(pins::render_pins(session, &harness, &accounts, bump, cx))
        .child(section(
            "ADVANCED",
            rows_card([order.into_any_element(), supports.into_any_element()]),
        ))
}

fn render_unknown(harness_key: &str, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let back = named("provider-unknown-back", |id| {
        components::secondary_button(id, "Show all accounts")
    })
    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.open_settings(SettingsPage::Accounts, cx)));
    let empty = components::empty_state(
        "info",
        "Provider not found",
        format!("This machine has no provider called \u{201c}{harness_key}\u{201d}."),
    );
    col()
        .gap(px(24.0))
        .child(page_title(harness_key.to_owned(), None, None, bump))
        .child(
            components::card()
                .debug_selector(|| "provider-unknown".to_owned())
                .child(empty.child(back.mt(px(8.0)))),
        )
}

/// Each visit starts with every row closed, except what its link points at.
fn follow_anchor(
    session: &DesktopSession,
    accounts: &[PoolAccount<'_>],
    cx: &mut Context<DesktopSession>,
) {
    let seq = session.settings_visit_seq();
    if !first_time(session.entity_id, seq, "provider-visit", cx) {
        return;
    }
    let mut st = ui_state().lock();
    st.force_migrate_target = None;
    st.pools_show_all_pins = false;
    st.expanded_account_actions = match &session.settings_anchor {
        Some(SettingsAnchor::Account(id)) => accounts
            .iter()
            .find(|a| a.answers_to(id))
            .map(|a| a.row.id.clone()),
        _ => match &session.capture_settings_state {
            Some(CaptureSettings::AccountActions(id)) => Some(id.clone()),
            _ => None,
        },
    };
    if session.settings_anchor == Some(AGENTS) {
        st.pools_sub_tab = PoolsSubTab::PinnedSubagents;
    } else if session.settings_anchor == Some(HANDOFFS) {
        st.pools_sub_tab = PoolsSubTab::HandoffLog;
    }
}

/// The host moves agents on by itself only between enabled sign-ins it manages.
fn agents_move_on(snapshot: &StoreSnapshot, harness: &str) -> bool {
    snapshot
        .account_sources_for_harness(harness)
        .into_iter()
        .filter(|source| source.enabled && !account_rows::is_stand_in(source))
        .count()
        > 1
}

fn render_header(
    session: &DesktopSession,
    target: &account_setup::AccountTarget,
    label: &str,
    accounts: &[PoolAccount<'_>],
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let agents: usize = accounts.iter().map(|a| a.agents).sum();
    let mut subtitle = match (accounts.len(), agents) {
        (0, _) => "No accounts yet.".to_owned(),
        (n, 0) => format!("{}, no agents running.", count(n, "account", "accounts")),
        (n, agents) => format!(
            "{}, {} running.",
            count(n, "account", "accounts"),
            count(agents, "agent", "agents")
        ),
    };
    if agents_move_on(
        &session.snapshot,
        &normalize_account_harness(&target.harness),
    ) {
        subtitle.push_str(" Agents move to the next account when one runs out.");
    }
    let add = target.binding.clone().map(|binding| {
        named("pools-add-source", |id| {
            components::primary_button(id, "Add account")
                .flex_row_reverse()
                .gap(px(6.0))
                .child(components::icon("plus", 12.0, theme::ON_PRIMARY))
        })
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            accounts::open_add_account(s, Some(&binding.provider), cx);
        }))
        .into_any_element()
    });
    page_title(label.to_owned(), Some(subtitle.into()), add, bump)
}

fn render_sign_in_order(
    session: &DesktopSession,
    harness: &str,
    label: &str,
    now: i64,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let rows = unified_account_rows_for_harness(&session.snapshot, harness, now);
    open_at_anchor(session, &SettingsAnchor::SignInOrder, ORDER_KEY, cx);
    let value = match rows.len() {
        0 => "None added".to_owned(),
        n => format!("{n} added"),
    };
    let body = disclosure_row(
        ORDER_KEY,
        "Sign-in order",
        Some(format!("The order {label} sign-ins are tried in.").into()),
        value,
        bump,
        cx,
        |cx| sources::render_sources(session, &rows, bump, cx),
    );
    anchor_target(session, &SettingsAnchor::SignInOrder, body, cx)
}

fn render_supports(
    session: &DesktopSession,
    harness: &str,
    label: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    account_setup::ensure_listing(session, cx);
    let seq = session.settings_visit_seq();
    if !session.snapshot.harnesses.is_empty()
        && first_time(session.entity_id, seq, "provider-capabilities", cx)
    {
        ensure_capabilities_fetched(session, cx);
    }
    open_at_anchor(session, &SUPPORTS, SUPPORTS_KEY, cx);
    let (row, notice) = {
        let st = ui_state().lock();
        let row = build_matrix_rows(&session.snapshot, &st.capabilities_cache)
            .into_iter()
            .find(|row| providers::same_provider(&row.harness_key, harness));
        let notice = built_in_notice(row.as_slice(), &st.capabilities_unread);
        (row, notice)
    };
    let value = provider_supports::summary(row.as_ref());
    let body = disclosure_row(
        SUPPORTS_KEY,
        format!("What {label} supports"),
        Some("Tools, MCP, images, plans, resume, subagents, effort, cost and low memory.".into()),
        value,
        bump,
        cx,
        |_| provider_supports::render_list(row.as_ref(), notice, bump),
    );
    anchor_target(session, &SUPPORTS, body, cx)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn agents_are_said_to_move_on_only_with_two_usable_sign_ins() {
        let with = |sources: &[(&str, bool, &str)]| {
            let mut snapshot = StoreSnapshot::default();
            for (id, enabled, identity) in sources {
                Arc::make_mut(&mut snapshot.account_sources).insert(
                    (*id).to_owned(),
                    v1::AccountSource {
                        r#ref: Some(v1::Ref {
                            id: (*id).to_owned(),
                            ..Default::default()
                        }),
                        harness_key: "codex".to_owned(),
                        kind: Some(v1::AccountSourceKind::Local as i32),
                        enabled: *enabled,
                        home_path: Some(format!("/legacy/accounts/{id}")),
                        upstream_identity: (*identity).to_owned(),
                        ..Default::default()
                    },
                );
            }
            agents_move_on(&snapshot, "codex")
        };
        assert!(with(&[("a", true, "a@x"), ("b", true, "b@x")]));
        assert!(!with(&[("a", true, "a@x")]));
        assert!(!with(&[("a", true, "a@x"), ("b", false, "b@x")]));
        assert!(!with(&[("a", true, "a@x"), ("b", true, "legacy:b")]));
    }
}
