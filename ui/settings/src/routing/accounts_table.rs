//! The Accounts table: provider, account, quota, reset and state, in the columns the width allows.

use super::accounts_model::{AccountRow, ProviderRows, Quota, reset_text};
use super::frame::quota_color;
use super::*;
use crate::settings::parts::hoverable;
use akort_ui_session::session::SettingsAnchor;

const PROVIDER_W: f32 = 172.0;
const ACCOUNT_W: f32 = 112.0;
const QUOTA_W: f32 = 256.0;
const BAR_W: f32 = 160.0;
const RESETS_W: f32 = 112.0;
const GAP: f32 = 12.0;
const PAD: f32 = 16.0;

/// Which columns fit; narrower ones drop Resets, then stack quota, then the provider name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Columns {
    Full,
    NoResets,
    Stacked,
    Narrow,
}

impl Columns {
    pub(super) fn for_width(width: f32) -> Self {
        if width >= 860.0 {
            Self::Full
        } else if width >= 740.0 {
            Self::NoResets
        } else if width >= 480.0 {
            Self::Stacked
        } else {
            Self::Narrow
        }
    }

    const fn provider_w(self) -> f32 {
        match self {
            Self::Full | Self::NoResets => PROVIDER_W,
            Self::Stacked => 132.0,
            Self::Narrow => 0.0,
        }
    }
}

fn head(columns: Columns, bump: f32) -> Div {
    let label = |text: &'static str| {
        components::text(theme::size::SECTION + bump, theme::TERTIARY, text).flex_none()
    };
    let line = row()
        .h(px(32.0))
        .px(px(PAD))
        .gap(px(GAP))
        .rounded_t(px(theme::radius::CARD - 1.0))
        .bg(theme::RAISED);
    let line = match columns {
        Columns::Narrow => return line.child(label("Accounts by provider")),
        _ => line.child(label("Provider").w(px(columns.provider_w()))),
    };
    if columns == Columns::Stacked {
        return line.child(label("Account and quota"));
    }
    let line = line
        .child(label("Account").w(px(ACCOUNT_W)))
        .child(label("Quota").w(px(QUOTA_W)));
    if columns == Columns::Full {
        line.child(
            label("Resets")
                .w(px(RESETS_W))
                .debug_selector(|| "accounts-head-resets".to_owned()),
        )
    } else {
        line
    }
}

fn quota_cell(id: &str, quota: Quota, bump: f32) -> Div {
    let selector = format!("accounts-quota-{id}:{}", quota.text());
    let bar = quota.fraction().map(|fraction| {
        let selector = format!("accounts-quota-bar-{id}");
        row()
            .debug_selector(move || selector)
            .flex_shrink(1.0)
            .w(px(BAR_W))
            .child(
                components::progress_bar(fraction, quota_color(fraction))
                    .h(px(4.0))
                    .rounded_full(),
            )
    });
    row()
        .debug_selector(move || selector)
        .gap(px(GAP))
        .children(bar)
        .child(
            components::metadata(theme::size::CHROME_SMALL + bump, quota.text())
                .flex_none()
                .whitespace_nowrap(),
        )
}

fn chevron() -> AnyElement {
    components::icon("chevron-right", 14.0, theme::TERTIARY).into_any_element()
}

fn provider_text(label: &str, bump: f32) -> Div {
    components::title(theme::size::NODE_TITLE + bump, label.to_owned()).truncate()
}

fn provider_cell(label: Option<&str>, columns: Columns, bump: f32) -> Option<Div> {
    (columns != Columns::Narrow).then(|| {
        div()
            .flex_none()
            .w(px(columns.provider_w()))
            .min_w_0()
            .children(label.map(|label| provider_text(label, bump)))
    })
}

fn line(id: String, height: f32) -> gpui::Stateful<Div> {
    let selector = id.clone();
    let line = row()
        .id(SharedString::from(id))
        .debug_selector(move || selector)
        .min_h(px(height))
        .px(px(PAD))
        .py(px(6.0))
        .gap(px(GAP));
    hoverable(line)
}

fn account_line(
    provider: &ProviderRows,
    account: &AccountRow,
    first: bool,
    columns: Columns,
    now: i64,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let stacked = matches!(columns, Columns::Stacked | Columns::Narrow);
    let name = components::text(
        theme::size::NODE_TITLE + bump,
        theme::INK,
        account.label.clone(),
    )
    .truncate();
    let quota = quota_cell(&account.id, account.quota, bump);
    let (label, tone) = account.state.pill();
    let pill_selector = format!("accounts-state-{}:{label}", account.id);
    let pill =
        components::state_pill(label, tone.fg(), tone.fill()).debug_selector(move || pill_selector);
    let page = SettingsPage::Provider(provider.key.clone());
    let anchor = SettingsAnchor::Account(account.id.clone());
    let base = line(
        format!("accounts-row-{}", account.id),
        if stacked { 58.0 } else { 44.0 },
    )
    .children(provider_cell(
        first.then_some(provider.label.as_str()),
        columns,
        bump,
    ));
    let base = if stacked {
        base.child(col().flex_1().gap(px(5.0)).child(name).child(quota))
    } else {
        base.child(name.flex_none().w(px(ACCOUNT_W)))
            .child(quota.flex_none().w(px(QUOTA_W)))
    };
    let resets = (columns == Columns::Full).then(|| {
        let text = reset_text(account.resets_at, now);
        let selector = format!("accounts-resets-{}:{text}", account.id);
        components::metadata(theme::size::CHROME_SMALL + bump, text)
            .debug_selector(move || selector)
            .flex_none()
            .w(px(RESETS_W))
            .truncate()
    });
    let state = row().justify_end().child(pill);
    base.children(resets)
        .child(if stacked {
            state.flex_none()
        } else {
            state.flex_1()
        })
        .child(chevron())
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            s.open_settings_at(page.clone(), anchor.clone(), cx);
        }))
        .into_any_element()
}

fn empty_line(
    provider: &ProviderRows,
    columns: Columns,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let page = SettingsPage::Provider(provider.key.clone());
    let add_key = account_setup::supported_provider(&provider.key);
    let add_id = format!("accounts-add-{}", provider.key);
    let add = components::secondary_button(SharedString::from(add_id.clone()), "Add account")
        .debug_selector(move || add_id)
        .flex_none()
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            cx.stop_propagation();
            accounts::open_add_account(s, add_key, cx);
        }));
    line(format!("accounts-provider-{}", provider.key), 44.0)
        .children(provider_cell(Some(&provider.label), columns, bump))
        .child(
            components::text(
                theme::size::NODE_TITLE + bump,
                theme::MUTED,
                "No accounts yet",
            )
            .flex_1()
            .min_w_0()
            .truncate(),
        )
        .child(add)
        .child(chevron())
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| s.open_settings(page.clone(), cx)))
        .into_any_element()
}

fn separator(inset: f32, color: Token) -> Div {
    div().flex_none().ml(px(inset)).h(px(1.0)).bg(color)
}

pub(super) fn render_table(
    rows: &[ProviderRows],
    columns: Columns,
    now: i64,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let inset = match columns {
        Columns::Narrow => PAD,
        _ => PAD + columns.provider_w() + GAP,
    };
    let mut table = components::card()
        .debug_selector(|| "accounts-table".to_owned())
        .child(head(columns, bump));
    for provider in rows {
        table = table.child(separator(0.0, theme::LINE));
        if columns == Columns::Narrow {
            table = table.child(
                provider_text(&provider.label, bump)
                    .px(px(PAD))
                    .pt(px(10.0)),
            );
        }
        if provider.accounts.is_empty() {
            table = table.child(empty_line(provider, columns, bump, cx));
        }
        for (ix, account) in provider.accounts.iter().enumerate() {
            if ix > 0 {
                table = table.child(separator(inset, theme::HAIRLINE));
            }
            table = table.child(account_line(
                provider,
                account,
                ix == 0,
                columns,
                now,
                bump,
                cx,
            ));
        }
    }
    table
}
