//! One account row: quota, status and lifecycle actions.

use super::frame::quota_color;
use super::pools::PoolAccount;
use super::provider::{count, named};
use super::*;
use crate::components::Tone;

fn status_pill(
    status: v1::AccountLifecycleStatus,
    pending: Option<v1::AccountLifecycleStatus>,
) -> Div {
    use v1::AccountLifecycleStatus as Status;
    let (label, tone) = match status {
        Status::AccountStatusActive => ("Active", Tone::Positive),
        Status::AccountStatusDraining => ("Pausing", Tone::Warn),
        Status::AccountStatusCooldown => ("Out of quota", Tone::Warn),
        Status::AccountStatusDisabled => ("Turned off", Tone::Neutral),
        Status::AccountStatusDisconnected => ("Disconnected", Tone::Danger),
    };
    let label = if pending == Some(Status::AccountStatusDisconnected) {
        "Disconnecting"
    } else {
        label
    };
    components::state_pill(label, tone.fg(), tone.fill())
}

/// Plain words for the reset text of [`account_quota_display`]; `None` when there is nothing to say.
fn reset_phrase(resets: &str) -> Option<String> {
    match resets {
        "—" => None,
        "Soon" => Some("Resets soon".to_owned()),
        text if text.ends_with("slots") => Some(format!("{text} in use")),
        text if text.ends_with("UTC") => Some(format!("Resets at {text}")),
        text => Some(format!("Resets in {text}")),
    }
}

/// Narrowest page that fits a row's columns side by side.
pub(super) const WIDE_ROW_W: f32 = 840.0;

fn lifecycle(raw: Option<i32>) -> Option<v1::AccountLifecycleStatus> {
    raw.and_then(|s| v1::AccountLifecycleStatus::try_from(s).ok())
}

fn render_quota(session: &DesktopSession, row_data: &PoolAccount<'_>, bump: f32) -> Div {
    let (quota, resets, _) =
        account_quota_display(&session.snapshot, row_data.account, row_data.id);
    let size = theme::size::CHROME_SMALL + bump;
    let used = match quota {
        Some(pct) => format!("{}% used", (pct * 100.0).round() as u32),
        None => "Quota not reported".to_owned(),
    };
    col()
        .gap(px(6.0))
        .child(
            row()
                .justify_between()
                .gap(px(8.0))
                .child(components::text(size, theme::BODY, used).flex_none())
                .children(
                    reset_phrase(&resets).map(|text| components::metadata(size, text).truncate()),
                ),
        )
        .children(quota.map(|pct| components::progress_bar(pct, quota_color(pct)).h(px(4.0))))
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
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let (id, account) = (data.id, data.account);
    let status =
        lifecycle(account.status).unwrap_or(v1::AccountLifecycleStatus::AccountStatusActive);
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
        .child(components::title(theme::size::NODE_TITLE + bump, account.label.clone()).truncate())
        .children(data.home().map(|path| {
            let full = path.clone();
            named(format!("acct-path-{id}"), |id| {
                components::mono(theme::size::MONO_COUNTER + bump, theme::MUTED, path).id(id)
            })
            .truncate()
            .text_ellipsis_start()
            .tooltip(components::text_tooltip(full))
        }));
    let quota = render_quota(session, data, bump);
    let pill = status_pill(status, lifecycle(account.pending_status));
    let menu = render_menu_button(id, open, cx).mx(px(-7.0));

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
    if !open {
        return block;
    }
    let body = if confirming {
        render_force_confirm(data, bump, cx)
    } else {
        render_actions(session, data, status, bump, cx)
    };
    block.bg(theme::RAISED).child(body)
}

/// Applies `next` while leaving pinned agents in place.
fn status_button(
    button: gpui::Stateful<Div>,
    data: &PoolAccount<'_>,
    next: v1::AccountLifecycleStatus,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<Div> {
    let (harness, id) = (data.account.harness_key.clone(), data.id.to_owned());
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
    status: v1::AccountLifecycleStatus,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    use v1::AccountLifecycleStatus as Status;
    let id = data.id;
    let disconnected = status == Status::AccountStatusDisconnected;
    let mut safe = row().flex_1().flex_wrap().gap(px(8.0));
    if !disconnected {
        let (next, label) = if status == Status::AccountStatusDraining {
            (Status::AccountStatusActive, "Resume")
        } else {
            (Status::AccountStatusDraining, "Stop new agents")
        };
        let drain = named(format!("drain-{id}"), |id| {
            components::secondary_button(id, label)
        });
        safe = safe.child(status_button(drain, data, next, cx));
    }
    if !disconnected && data.agents > 0 {
        let target = (
            data.account.harness_key.clone(),
            id.to_owned(),
            data.account.label.clone(),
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
    let (_, _, cached) = account_quota_display(&session.snapshot, data.account, id);
    if cached != "—" {
        safe = safe.child(components::metadata(
            theme::size::CHROME_SMALL + bump,
            format!("{cached} cached"),
        ));
    }
    let connection = if disconnected {
        let harness = data.account.harness_key.clone();
        let pool = account_pool_key(&session.snapshot, &harness);
        let account_id = id.to_owned();
        named(format!("reconnect-{id}"), |id| danger(id, "Reconnect")).on_click(cx.listener(
            move |s, _: &ClickEvent, _, cx| {
                ui_state().lock().expanded_account_actions = None;
                s.reconnect_account(&harness, &account_id, pool.clone(), cx);
            },
        ))
    } else {
        let button = named(format!("disconnect-{id}"), |id| danger(id, "Disconnect"));
        status_button(button, data, Status::AccountStatusDisconnected, cx)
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
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let (harness, id) = (data.account.harness_key.clone(), data.id.to_owned());
    let question = format!(
        "Move {} off {} now?",
        count(data.agents, "agent", "agents"),
        data.account.label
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

#[cfg(test)]
mod tests {
    use super::reset_phrase;

    #[test]
    fn reset_text_reads_as_a_sentence_and_disappears_without_data() {
        assert_eq!(reset_phrase("—"), None);
        assert_eq!(reset_phrase("Soon").as_deref(), Some("Resets soon"));
        assert_eq!(reset_phrase("3h 13m").as_deref(), Some("Resets in 3h 13m"));
        assert_eq!(
            reset_phrase("3/4 slots").as_deref(),
            Some("3/4 slots in use")
        );
        assert_eq!(
            reset_phrase("10:42 UTC").as_deref(),
            Some("Resets at 10:42 UTC")
        );
    }
}
