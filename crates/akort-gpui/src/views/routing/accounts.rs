//! Accounts: every provider agents can run on, and the way to its accounts.

use super::*;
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
    id: impl Into<SharedString>,
    title: impl Into<SharedString>,
    detail: Option<&'static str>,
    value: Option<String>,
    page: SettingsPage,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let value = value
        .map(|value| components::metadata(theme::size::CHROME + bump, value).into_any_element());
    link_row(id, title, detail.map(Into::into), value, bump)
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| s.open_settings(page.clone(), cx)))
        .into_any_element()
}

pub(in crate::views) fn render_accounts(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let bump = layout.type_bump;
    let snapshot = &session.snapshot;
    let connected = providers::provider_groups(snapshot).connected;
    let add = components::primary_button("accounts-add", "Add account")
        .debug_selector(|| "accounts-add".to_owned())
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| open_add_account(s, None, cx)));
    let list = if connected.is_empty() {
        render_provider_choice(
            snapshot,
            "Add your first account",
            "Pick a provider to connect an account for. You can add others later.",
            cx,
        )
    } else {
        rows_card(connected.into_iter().map(|entry| {
            page_link(
                format!("accounts-provider-{}", entry.key),
                entry.label,
                None,
                Some(entry.stat.unwrap_or_else(|| "No accounts yet".to_owned())),
                SettingsPage::Provider(entry.key),
                bump,
                cx,
            )
        }))
    };
    let usage = link_row(
        "accounts-usage",
        "Usage and savings",
        Some("Tokens, spend and savings by thread, agent, account or provider.".into()),
        None,
        bump,
    )
    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
        s.open_management(Some(ManagementView::Usage), cx);
    }));
    let more = rows_card([
        page_link(
            "accounts-compare",
            "Compare providers",
            Some("See what each provider supports."),
            None,
            SettingsPage::CompareProviders,
            bump,
            cx,
        ),
        page_link(
            "accounts-other",
            "Other providers",
            Some("Custom agents, local models and providers that are not connected."),
            None,
            SettingsPage::OtherProviders,
            bump,
            cx,
        ),
        usage.into_any_element(),
    ]);
    col()
        .gap(px(24.0))
        .child(page_title(
            "Accounts",
            None,
            Some(add.into_any_element()),
            bump,
        ))
        .children(sources::render_login_state(bump, cx))
        .child(list)
        .child(section("MORE", more))
}
