//! Accounts of one provider: quota, lifecycle, sign-in sources and pinned agents.

use super::*;

/// The one "Add account" control: opens or closes the form and drops a stale outcome.
fn toggle_add_source_panel(cx: &mut Context<DesktopSession>) {
    let session_id = cx.entity_id();
    let mut st = ui_state().lock();
    let next_open = !st.add_source_panel_open;
    st.add_source_panel_open = next_open;
    if next_open {
        st.add_source_harness = st.selected_harness.clone();
    }
    let entry = st.add_source_submissions.entry(session_id).or_default();
    entry.req_seq = entry.req_seq.wrapping_add(1);
    if next_open || matches!(entry.state, AddSourceSubmissionState::Failed { .. }) {
        entry.state = AddSourceSubmissionState::Idle;
    }
    drop(st);
    cx.notify();
}

pub(super) fn render_pools(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let (selected, force_target, panel_open) = {
        let st = ui_state().lock();
        (
            st.selected_harness.clone(),
            st.force_migrate_target.clone(),
            st.add_source_panel_open,
        )
    };
    let snapshot = &session.snapshot;
    let Some(harness) = providers::resolve_provider(snapshot, &selected) else {
        return components::empty_state(
            "user-round",
            "No providers connected",
            "Connect a provider to see its accounts, quota and the agents using them.",
        )
        .into_any_element();
    };
    let mut accounts: Vec<&v1::Account> = snapshot
        .accounts
        .values()
        .filter(|a| a.harness_key == harness)
        .collect();
    accounts.sort_by(|a, b| {
        account_rank(&a.label)
            .cmp(&account_rank(&b.label))
            .then_with(|| a.label.cmp(&b.label))
    });

    let now_unix_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let mut content = col().gap(px(16.0)).child(render_header(
        session,
        &harness,
        accounts.len(),
        panel_open,
        force_target.is_some(),
        bump,
        cx,
    ));
    if let Some(strip) = sources::render_login_state(bump, cx) {
        content = content.child(strip);
    }
    if panel_open {
        content = content.child(add_source::render_add_source_panel(session, bump, cx));
    }
    if let Some(target) = force_target {
        content = content.child(render_force_confirm(target, bump, cx));
    }
    content = content
        .child(render_accounts_card(session, &accounts, bump, cx))
        .child(sources::render_sources_card(
            session,
            &harness,
            now_unix_secs,
            bump,
            cx,
        ))
        .child(pins::render_pins(session, &harness, &accounts, bump, cx));
    page_scroll("pools-detail-scroll", frame::PAGE_W, content).into_any_element()
}

fn account_rank(label: &str) -> usize {
    ["North", "Team", "Studio"]
        .iter()
        .position(|known| *known == label)
        .unwrap_or(3)
}

fn render_header(
    session: &DesktopSession,
    harness: &str,
    account_count: usize,
    panel_open: bool,
    confirm_open: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let login_harness = normalize_account_harness(harness);
    let sign_in = components::secondary_button("unified-sources-add-local-cli", "Sign in via CLI")
        .tooltip(components::text_tooltip(
            "Opens the provider's own sign-in on this machine",
        ))
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            trigger_local_account_login(s, "", &login_harness, None, None, cx);
        }));
    let add = if panel_open {
        components::secondary_button("pools-add-source", "Close form")
    } else if confirm_open {
        components::secondary_button("pools-add-source", "Add account")
    } else {
        components::primary_button("pools-add-source", "Add account")
    }
    .on_click(cx.listener(|_s, _: &ClickEvent, _, cx| toggle_add_source_panel(cx)));
    let count = match account_count {
        0 => "No accounts yet".to_owned(),
        1 => "1 account".to_owned(),
        n => format!("{n} accounts"),
    };
    row()
        .justify_between()
        .gap(px(16.0))
        .child(
            col()
                .flex_1()
                .gap(px(3.0))
                .child(
                    components::heading(
                        theme::size::HEADING + bump,
                        providers::provider_label(&session.snapshot, harness),
                    )
                    .truncate(),
                )
                .child(components::metadata(
                    theme::size::CHROME_SMALL + bump,
                    count,
                )),
        )
        .child(row().flex_none().gap(px(8.0)).child(sign_in).child(add))
}

fn render_accounts_card(
    session: &DesktopSession,
    accounts: &[&v1::Account],
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    if accounts.is_empty() {
        return components::card().child(components::empty_state(
            "user-round",
            "No accounts connected",
            "Add an account so agents can run on this provider.",
        ));
    }
    let handoff_mode = ui_state().lock().handoff_mode;
    let mut rows: Vec<AnyElement> = accounts
        .iter()
        .map(|account| pool_account::render_account(session, account, bump, cx).into_any_element())
        .collect();
    rows.push(
        setting_row(
            "Agents stay on one account",
            Some("They move to another only when it runs out of quota.".into()),
            components::segmented(
                [
                    ("Handoff by headroom", "Most quota left"),
                    ("Handoff by reset time", "Resets soonest"),
                ]
                .into_iter()
                .map(|(mode, label)| {
                    components::segment(
                        SharedString::from(format!("handoff-mode-{mode}")),
                        label,
                        handoff_mode == mode,
                    )
                    .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                        ui_state().lock().handoff_mode = mode;
                        cx.notify();
                    }))
                }),
            ),
            bump,
        )
        .into_any_element(),
    );
    rows_card(rows)
}

fn render_force_confirm(
    (harness, account_id, label, pins): (String, String, String, usize),
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let agents = if pins == 1 {
        "1 agent".to_owned()
    } else {
        format!("{pins} agents")
    };
    components::card()
        .border_color(theme::DANGER)
        .child(
            row()
                .flex_wrap()
                .gap(px(16.0))
                .p(px(16.0))
                .child(title_block(
                    format!("Move {agents} off {label} now?"),
                    Some(
                        "They continue on another account and may lose their warm prompt cache, which makes the next turn cost more."
                            .into(),
                    ),
                    bump,
                ))
                .child(
                    row()
                        .flex_none()
                        .gap(px(8.0))
                        .child(
                            components::secondary_button("force-cancel", "Cancel").on_click(
                                cx.listener(|_s, _: &ClickEvent, _, cx| {
                                    ui_state().lock().force_migrate_target = None;
                                    cx.notify();
                                }),
                            ),
                        )
                        .child(
                            components::primary_button("force-confirm", "Move agents").on_click(
                                cx.listener(move |s, _: &ClickEvent, _, cx| {
                                    ui_state().lock().force_migrate_target = None;
                                    s.set_account_status(
                                        &harness,
                                        &account_id,
                                        v1::AccountLifecycleStatus::AccountStatusDraining,
                                        v1::AccountDrainPolicy::AccountDrainForceMigratePins,
                                        cx,
                                    );
                                }),
                            ),
                        ),
                ),
        )
}
