//! Accounts: every provider agents can run on, and the way to its accounts.

use super::accounts_model::{ProviderRows, counts_down, now_unix_secs, summary, table_rows};
use super::accounts_table::{Columns, render_table};
use super::*;
use crate::views::settings::page::content_width;
use crate::views::settings::parts::{link_row, page_title};
use crate::views::settings::widgets::section;

/// First-time setup: the user picks a provider, so nothing is preselected for them.
pub(super) fn render_provider_choice(
    snapshot: &StoreSnapshot,
    title: &'static str,
    body: &'static str,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let choices = account_setup::setup_choices(snapshot)
        .into_iter()
        .map(|choice| {
            let selector = format!("first-account-{}", choice.provider);
            components::secondary_button(
                SharedString::from(selector.clone()),
                providers::provider_label(snapshot, choice.provider),
            )
            .debug_selector(move || selector)
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                open_add_account(s, Some(choice.provider), cx);
            }))
        });
    let choices = row()
        .flex_wrap()
        .justify_center()
        .gap(px(8.0))
        .mt(px(8.0))
        .children(choices);
    components::card().child(components::empty_state("user-round", title, body).child(choices))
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

fn render_first_account(snapshot: &StoreSnapshot, cx: &mut Context<DesktopSession>) -> Div {
    let (title, body) = if account_setup::setup_choices(snapshot).is_empty() {
        (
            "No provider takes accounts",
            "Every provider that takes accounts is turned off on this machine.",
        )
    } else {
        (
            "Add your first account",
            "Pick a provider to connect an account for. You can add others later.",
        )
    };
    render_provider_choice(snapshot, title, body, cx).debug_selector(|| "accounts-empty".to_owned())
}

pub(in crate::views) fn render_accounts(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let bump = layout.type_bump;
    let snapshot = &session.snapshot;
    let now = now_unix_secs(session, cx);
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
        render_first_account(snapshot, cx)
    } else {
        let columns = Columns::for_width(content_width(layout));
        render_table(&rows, columns, now, bump, cx)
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
        .child(list)
        .child(render_more(snapshot, &rows, bump, cx))
}
