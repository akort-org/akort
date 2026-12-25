//! Accounts: every provider agents can run on, and the way to its accounts.

use super::accounts_model::{ProviderRows, counts_down, now_unix_secs, summary, table_rows};
use super::accounts_table::{Columns, render_table};
use super::*;
use crate::settings::page::content_width;
use crate::settings::parts::{link_row, page_title};
use akort_ui_kit::form::section;
use akort_ui_session::providers::provider_title;

/// First-time setup: the user picks a provider, so nothing is preselected for them.
fn render_first_account(
    snapshot: &StoreSnapshot,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let choices = account_setup::setup_choices(snapshot);
    let listing = account_setup::render_listing_notice(snapshot, bump);
    let (title, body) = if !choices.is_empty() {
        (
            "Add your first account",
            "Pick a provider to connect an account for. You can add others later.",
        )
    } else if listing.is_some() {
        ("Add your first account", "No provider can be picked yet.")
    } else {
        (
            "No provider takes accounts",
            "No provider that is turned on takes accounts on this machine.",
        )
    };
    let choices = choices.into_iter().map(|choice| {
        let selector = format!("first-account-{}", choice.provider);
        components::secondary_button(
            SharedString::from(selector.clone()),
            provider_title(snapshot, &choice.provider),
        )
        .debug_selector(move || selector)
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            open_add_account(s, Some(&choice.provider), cx);
        }))
    });
    let choices = row()
        .flex_wrap()
        .justify_center()
        .gap(px(8.0))
        .mt(px(8.0))
        .children(choices);
    let empty = components::empty_state("user-round", title, body)
        .child(choices)
        .children(listing);
    components::card()
        .debug_selector(|| "accounts-empty".to_owned())
        .child(empty)
}

pub(super) fn open_add_account(
    session: &mut DesktopSession,
    provider: Option<&str>,
    cx: &mut Context<DesktopSession>,
) {
    session.open_settings(SettingsPage::AddAccount(provider.map(str::to_owned)), cx);
}

fn page_link(
    id: &'static str,
    title: &'static str,
    detail: String,
    page: SettingsPage,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    link_row(id, title, Some(detail.into()), None, bump)
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| s.open_settings(page.clone(), cx)))
        .into_any_element()
}

fn compare_detail(snapshot: &StoreSnapshot) -> String {
    match snapshot.harnesses.len() {
        0 => "Filled in once this machine reports its providers.".to_owned(),
        1 => "See what your provider supports: tools, MCP, images, plans, resume and subagents."
            .to_owned(),
        n => format!(
            "See which of {n} providers support tools, MCP, images, plans, resume and subagents."
        ),
    }
}

fn usage_link(bump: f32, cx: &mut Context<DesktopSession>) -> AnyElement {
    let trailing = row()
        .gap(px(12.0))
        .child(components::metadata(
            theme::size::CHROME_SMALL + bump,
            "Opens Usage",
        ))
        .child(components::icon("arrow-up-right", 14.0, theme::TERTIARY));
    setting_row(
        "Usage and savings",
        Some("Tokens, spend and savings by thread, agent, account or provider.".into()),
        trailing,
        bump,
    )
    .id("accounts-usage")
    .debug_selector(|| "accounts-usage".to_owned())
    .cursor_pointer()
    .rounded_b(px(theme::radius::CARD - 1.0))
    .hover(|s| s.bg(theme::RAISED))
    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
        s.open_management(Some(ManagementView::Usage), cx);
    }))
    .into_any_element()
}

fn render_more(
    snapshot: &StoreSnapshot,
    rows: &[ProviderRows],
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let links = rows_card([
        page_link(
            "accounts-compare",
            "Compare providers",
            compare_detail(snapshot),
            SettingsPage::CompareProviders,
            bump,
            cx,
        ),
        page_link(
            "accounts-other",
            "Other providers",
            registry::OtherProviders::of(snapshot, rows).summary(),
            SettingsPage::OtherProviders,
            bump,
            cx,
        ),
        usage_link(bump, cx),
    ]);
    section("MORE", links)
}

pub(crate) fn render_accounts(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let bump = layout.type_bump;
    let snapshot = &session.snapshot;
    let now = now_unix_secs(session, cx);
    account_setup::ensure_listing(session, cx);
    let rows = table_rows(snapshot, now);
    ensure_cooldown_ticker(counts_down(&rows, now), cx);
    let subtitle = summary(&rows, now);
    let add = components::primary_button("accounts-add", "Add account")
        .debug_selector(|| "accounts-add".to_owned())
        .flex_row_reverse()
        .gap(px(6.0))
        .child(components::icon("plus", 12.0, theme::ON_PRIMARY))
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| open_add_account(s, None, cx)));
    let list = if subtitle.is_none() {
        render_first_account(snapshot, bump, cx)
    } else {
        let columns = Columns::for_width(content_width(layout));
        col()
            .gap(px(12.0))
            .children(account_setup::render_listing_notice(snapshot, bump))
            .child(render_table(&rows, columns, now, bump, cx))
    };
    col()
        .gap(px(24.0))
        .child(
            page_title(
                "Accounts",
                subtitle.clone().map(Into::into),
                Some(add.into_any_element()),
                bump,
            )
            .debug_selector(move || format!("accounts-summary:{}", subtitle.unwrap_or_default())),
        )
        .children(sources::render_login_state(bump, cx))
        .children(renewal::render_renewals(session, bump, cx))
        .child(list)
        .child(render_more(snapshot, &rows, bump, cx))
}
