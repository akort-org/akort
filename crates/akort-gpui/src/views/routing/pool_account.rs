//! One account row: quota, status and lifecycle actions.

use super::frame::quota_color;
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

pub(super) fn render_account(
    session: &DesktopSession,
    account: &v1::Account,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let account_id = account
        .r#ref
        .as_ref()
        .map_or_else(|| account.label.clone(), |r| r.id.clone());
    let pins = session.snapshot.pins_on(&account_id);
    let status = account
        .status
        .and_then(|s| v1::AccountLifecycleStatus::try_from(s).ok())
        .unwrap_or(v1::AccountLifecycleStatus::AccountStatusActive);
    let pending = account
        .pending_status
        .and_then(|s| v1::AccountLifecycleStatus::try_from(s).ok());
    let disconnected = status == v1::AccountLifecycleStatus::AccountStatusDisconnected;
    let (quota, resets, cache) = account_quota_display(&session.snapshot, account, &account_id);
    let menu_open =
        ui_state().lock().expanded_account_actions.as_deref() == Some(account_id.as_str());

    let mut meta = match pins {
        0 => "No agents".to_owned(),
        1 => "1 agent".to_owned(),
        n => format!("{n} agents"),
    };
    if cache != "—" {
        meta = format!("{meta}, {cache} cached");
    }
    let quota_text = match quota {
        Some(pct) => format!("{}% used", (pct * 100.0).round() as u32),
        None => "Quota not reported".to_owned(),
    };
    let quota_cell = col()
        .flex_1()
        .gap(px(7.0))
        .child(
            row()
                .justify_between()
                .gap(px(8.0))
                .child(
                    components::text(theme::size::CHROME_SMALL + bump, theme::BODY, quota_text)
                        .flex_none(),
                )
                .children(reset_phrase(&resets).map(|text| {
                    components::metadata(theme::size::CHROME_SMALL + bump, text).truncate()
                })),
        )
        .children(quota.map(|pct| components::progress_bar(pct, quota_color(pct))));

    let action = if disconnected {
        reconnect_button(
            session,
            account,
            &account_id,
            format!("reconnect-{account_id}"),
            cx,
        )
        .into_any_element()
    } else {
        let toggle_id = account_id.clone();
        components::icon_button(
            SharedString::from(format!("acct-menu-{account_id}")),
            if menu_open { "x" } else { "ellipsis" },
            menu_open,
        )
        .tooltip(components::text_tooltip(if menu_open {
            "Close account actions"
        } else {
            "Account actions"
        }))
        .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
            let mut st = ui_state().lock();
            st.selected_account = Some(toggle_id.clone());
            st.expanded_account_actions = if menu_open {
                None
            } else {
                Some(toggle_id.clone())
            };
            cx.notify();
        }))
        .into_any_element()
    };

    let line = row()
        .gap(px(16.0))
        .min_h(px(60.0))
        .px(px(16.0))
        .py(px(10.0))
        .child(
            col()
                .flex_none()
                .w(px(120.0))
                .gap(px(3.0))
                .child(
                    components::title(theme::size::NODE_TITLE + bump, account.label.clone())
                        .truncate(),
                )
                .child(components::metadata(theme::size::CHROME_SMALL + bump, meta).truncate()),
        )
        .child(quota_cell)
        .child(
            row()
                .flex_none()
                .w(px(112.0))
                .justify_end()
                .child(status_pill(status, pending)),
        )
        .child(row().flex_none().child(action));
    let mut block = col().child(line);
    if menu_open && !disconnected {
        block = block.child(render_account_actions(
            account,
            &account_id,
            status,
            pins,
            cx,
        ));
    }
    block
}

fn reconnect_button(
    session: &DesktopSession,
    account: &v1::Account,
    account_id: &str,
    element_id: String,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<Div> {
    let harness = account.harness_key.clone();
    let pool = account_pool_key(&session.snapshot, &harness);
    let id = account_id.to_owned();
    components::secondary_button(SharedString::from(element_id), "Reconnect").on_click(cx.listener(
        move |s, _: &ClickEvent, _, cx| {
            ui_state().lock().expanded_account_actions = None;
            s.reconnect_account(&harness, &id, pool.clone(), cx);
        },
    ))
}

/// Applies `next` while leaving pinned agents in place.
fn on_click_set_status(
    button: gpui::Stateful<Div>,
    account: &v1::Account,
    account_id: &str,
    next: v1::AccountLifecycleStatus,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<Div> {
    let (harness, id) = (account.harness_key.clone(), account_id.to_owned());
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

fn render_account_actions(
    account: &v1::Account,
    account_id: &str,
    status: v1::AccountLifecycleStatus,
    pins: usize,
    cx: &mut Context<DesktopSession>,
) -> Div {
    use v1::AccountLifecycleStatus as Status;
    let draining = status == Status::AccountStatusDraining;
    let drain_next = if draining {
        Status::AccountStatusActive
    } else {
        Status::AccountStatusDraining
    };
    let force_target = (
        account.harness_key.clone(),
        account_id.to_owned(),
        account.label.clone(),
        pins,
    );
    row()
        .flex_wrap()
        .gap(px(8.0))
        .px(px(16.0))
        .pb(px(14.0))
        .child(on_click_set_status(
            components::secondary_button(
                SharedString::from(format!("drain-{account_id}")),
                if draining {
                    "Resume"
                } else {
                    "Stop new agents"
                },
            ),
            account,
            account_id,
            drain_next,
            cx,
        ))
        .child(on_click_set_status(
            components::secondary_button(
                SharedString::from(format!("disconnect-{account_id}")),
                "Disconnect",
            ),
            account,
            account_id,
            Status::AccountStatusDisconnected,
            cx,
        ))
        .child(
            components::danger_button(
                SharedString::from(format!("force-migrate-{account_id}")),
                "Move agents off now",
            )
            .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                let mut st = ui_state().lock();
                st.expanded_account_actions = None;
                st.force_migrate_target = Some(force_target.clone());
                cx.notify();
            })),
        )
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
