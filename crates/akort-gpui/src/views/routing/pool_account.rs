//! One account row: quota, status and lifecycle actions.

use super::accounts_model::{AccountRow, Quota, reset_text};
use super::frame::quota_color;
use super::pools::PoolAccount;
use super::provider::{count, named};
use super::*;

/// Narrowest page that fits a row's columns side by side.
pub(super) const WIDE_ROW_W: f32 = 840.0;

fn render_quota(row_data: &AccountRow, now: i64, bump: f32) -> Div {
    let size = theme::size::CHROME_SMALL + bump;
    let used = match row_data.quota {
        Quota::Unknown => "Quota not reported".to_owned(),
        quota => quota.text(),
    };
    let resets = row_data
        .resets_at
        .map(|at| format!("Resets {}", reset_text(Some(at), now)));
    let selector = format!(
        "acct-quota-{}:{used}, {}",
        row_data.id,
        resets.as_deref().unwrap_or("no reset")
    );
    col()
        .debug_selector(move || selector)
        .gap(px(6.0))
        .child(
            row()
                .justify_between()
                .gap(px(8.0))
                .child(components::text(size, theme::BODY, used).flex_none())
                .children(resets.map(|text| components::metadata(size, text).truncate())),
        )
        .children(row_data.quota.fraction().map(|fraction| {
            components::progress_bar(fraction, quota_color(fraction))
                .h(px(4.0))
                .rounded_full()
        }))
}

fn render_menu_button(
    account_id: &str,
    open: bool,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<Div> {
    let toggle_id = account_id.to_owned();
    named(format!("acct-menu-{account_id}"), |id| {
        components::icon_button(id, if open { "x" } else { "ellipsis" }, false)
    })
    .tooltip(components::text_tooltip(if open {
        "Close account actions"
    } else {
        "Account actions"
    }))
    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
        let mut st = ui_state().lock();
        st.selected_account = Some(toggle_id.clone());
        st.force_migrate_target = None;
        st.expanded_account_actions = (!open).then(|| toggle_id.clone());
        cx.notify();
    }))
}

pub(super) fn render_account(
    session: &DesktopSession,
    data: &PoolAccount<'_>,
    narrow: bool,
    now: i64,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let id = data.row.id.as_str();
    let (open, confirming) = {
        let st = ui_state().lock();
        let confirming = st
            .force_migrate_target
            .as_ref()
            .is_some_and(|(_, target, ..)| target == id);
        (
            st.expanded_account_actions.as_deref() == Some(id),
            confirming && data.agents > 0,
        )
    };
    let agents = match data.agents {
        0 => "No agents".to_owned(),
        n => count(n, "agent", "agents"),
    };
    let agents = components::metadata(theme::size::CHROME_SMALL + bump, agents).flex_none();
    let name = col()
        .gap(px(3.0))
        .child(components::title(theme::size::NODE_TITLE + bump, data.row.label.clone()).truncate())
        .children(data.home().map(|path| {
            let full = path.clone();
            named(format!("acct-path-{id}"), |id| {
                components::mono(theme::size::MONO_COUNTER + bump, theme::MUTED, path).id(id)
            })
            .truncate()
            .text_ellipsis_start()
            .tooltip(components::text_tooltip(full))
        }));
    let quota = render_quota(&data.row, now, bump);
    let (label, tone) = data.row.state.pill();
    let pill_selector = format!("acct-state-{id}:{label}");
    let pill =
        components::state_pill(label, tone.fg(), tone.fill()).debug_selector(move || pill_selector);
    // Nothing can be sent for a sign-in the host has no account for; its actions are in the sign-in order.
    let menu = div().flex_none().w(px(14.0)).children(
        data.account
            .map(|_| render_menu_button(id, open, cx).mx(px(-7.0))),
    );

    let line = if narrow {
        col()
            .gap(px(8.0))
            .child(
                row()
                    .gap(px(12.0))
                    .child(name.flex_1())
                    .child(pill)
                    .child(menu),
            )
            .child(
                row()
                    .items_end()
                    .gap(px(16.0))
                    .child(quota.flex_1())
                    .child(agents.w(px(56.0)).flex().justify_end()),
            )
    } else {
        row()
            .gap(px(16.0))
            .child(name.flex_none().w(px(248.0)))
            .child(quota.flex_none().w(px(280.0)))
            .child(agents.w(px(72.0)))
            .child(row().flex_1().justify_end().child(pill))
            .child(menu)
    };
    let selector = format!("acct-row-{id}");
    let block = col()
        .debug_selector(move || selector)
        .child(line.min_h(px(60.0)).px(px(16.0)).py(px(10.0)));
    let Some(account) = data.account.filter(|_| open) else {
        return block;
    };
    let body = if confirming {
        render_force_confirm(data, account, bump, cx)
    } else {
        render_actions(session, data, account, bump, cx)
    };
    block.bg(theme::RAISED).child(body)
}

/// Applies `next` while leaving pinned agents in place.
fn status_button(
    button: gpui::Stateful<Div>,
    id: &str,
    account: &v1::Account,
    next: v1::AccountLifecycleStatus,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<Div> {
    let (harness, id) = (account.harness_key.clone(), id.to_owned());
    button.on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
        ui_state().lock().expanded_account_actions = None;
        s.set_account_status(
            &harness,
            &id,
            next,
            v1::AccountDrainPolicy::AccountDrainKeepPins,
            cx,
        );
    }))
}

fn danger(id: SharedString, label: &'static str) -> gpui::Stateful<Div> {
    components::danger_button(id, label)
        .text_color(theme::DANGER)
        .border_color(theme::DANGER.alpha(0.3))
}

fn render_actions(
    session: &DesktopSession,
    data: &PoolAccount<'_>,
    account: &v1::Account,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    use v1::AccountLifecycleStatus as Status;
    let id = data.row.id.as_str();
    let status = account.status.and_then(|s| Status::try_from(s).ok());
    let disconnected = status == Some(Status::AccountStatusDisconnected);
    let mut safe = row().flex_1().flex_wrap().gap(px(8.0));
    if !disconnected {
        let (next, label) = if status == Some(Status::AccountStatusDraining) {
            (Status::AccountStatusActive, "Resume")
        } else {
            (Status::AccountStatusDraining, "Stop new agents")
        };
        let drain = named(format!("drain-{id}"), |id| {
            components::secondary_button(id, label)
        });
        safe = safe.child(status_button(drain, id, account, next, cx));
    }
    if !disconnected && data.agents > 0 {
        let target = (
            account.harness_key.clone(),
            id.to_owned(),
            data.row.label.clone(),
            data.agents,
        );
        let label = format!("Move {} off now", count(data.agents, "agent", "agents"));
        safe = safe.child(
            named(format!("force-migrate-{id}"), |id| {
                components::secondary_button(id, label)
            })
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                ui_state().lock().force_migrate_target = Some(target.clone());
                cx.notify();
            })),
        );
    }
    if let Some(rate) = account.cache_rate {
        safe = safe.child(components::metadata(
            theme::size::CHROME_SMALL + bump,
            format!("{}% cached", (rate * 100.0).round() as u32),
        ));
    }
    let connection = if disconnected {
        let harness = account.harness_key.clone();
        let pool = account_pool_key(&session.snapshot, &harness);
        let account_id = id.to_owned();
        named(format!("reconnect-{id}"), |id| {
            components::secondary_button(id, "Reconnect")
        })
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            ui_state().lock().expanded_account_actions = None;
            s.reconnect_account(&harness, &account_id, pool.clone(), cx);
        }))
    } else {
        let button = named(format!("disconnect-{id}"), |id| danger(id, "Disconnect"));
        status_button(button, id, account, Status::AccountStatusDisconnected, cx)
    };
    row()
        .gap(px(8.0))
        .px(px(16.0))
        .pb(px(12.0))
        .child(safe)
        .child(connection.flex_none())
}

fn render_force_confirm(
    data: &PoolAccount<'_>,
    account: &v1::Account,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let (harness, id) = (account.harness_key.clone(), data.row.id.clone());
    let question = format!(
        "Move {} off {} now?",
        count(data.agents, "agent", "agents"),
        data.row.label
    );
    let cancel = named("force-cancel", |id| {
        components::secondary_button(id, "Cancel")
    })
    .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
        ui_state().lock().force_migrate_target = None;
        cx.notify();
    }));
    let confirm = named("force-confirm", |id| {
        components::primary_button(id, "Move agents")
    })
    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
        {
            let mut st = ui_state().lock();
            st.force_migrate_target = None;
            st.expanded_account_actions = None;
        }
        s.set_account_status(
            &harness,
            &id,
            v1::AccountLifecycleStatus::AccountStatusDraining,
            v1::AccountDrainPolicy::AccountDrainForceMigratePins,
            cx,
        );
    }));
    row()
        .gap(px(16.0))
        .px(px(16.0))
        .pb(px(12.0))
        .child(title_block(
            question,
            Some(
                "They continue on another account and may lose their warm prompt cache, which makes the next turn cost more."
                    .into(),
            ),
            bump,
        ))
        .child(row().flex_none().gap(px(8.0)).child(cancel).child(confirm))
}
