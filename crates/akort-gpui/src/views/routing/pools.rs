//! Accounts of one provider: quota, lifecycle, sign-in sources and pinned agents.

use super::*;

/// First-time setup: the user picks a provider, so nothing is preselected for them.
fn render_first_account(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let snapshot = &session.snapshot;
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
                add_source::open_form(s, choice, cx);
            }))
        });
    let choices = row()
        .flex_wrap()
        .justify_center()
        .gap(px(8.0))
        .mt(px(8.0))
        .children(choices);
    let mut empty = components::empty_state(
        "user-round",
        "Add your first account",
        "Pick a provider to connect an account for. You can add others later.",
    )
    .child(choices);
    if !snapshot.harnesses.is_empty() {
        empty = empty.child(
            components::ghost_button("pools-open-registry", "See all providers")
                .debug_selector(|| "pools-open-registry".to_owned())
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| providers::open_registry(s, cx))),
        );
    }
    col()
        .flex_1()
        .children(sources::render_login_state(bump, cx))
        .child(empty)
        .into_any_element()
}

pub(super) fn render_pools(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let session_id = cx.entity_id();
    let force_target = ui_state().lock().force_migrate_target.clone();
    let snapshot = &session.snapshot;
    let Some(target) = account_setup::page_target(snapshot, session_id) else {
        return render_first_account(session, bump, cx);
    };
    let panel_open = add_source::is_open(session_id);
    let harness = target.harness.clone();
    let mut accounts: Vec<&v1::Account> = snapshot
        .accounts
        .values()
        .filter(|a| providers::same_provider(&a.harness_key, &harness))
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
        &target,
        accounts.len(),
        panel_open,
        force_target.is_some(),
        bump,
        cx,
    ));
    if let Some(strip) = sources::render_login_state(bump, cx) {
        content = content.child(strip);
    }
    if let Some(binding) = target.binding.filter(|_| panel_open) {
        content = content.child(add_source::render_add_source_panel(
            session, binding, bump, cx,
        ));
    }
    if let Some(target) = force_target {
        content = content.child(render_force_confirm(target, bump, cx));
    }
    content = content
        .child(render_accounts_card(session, &target, &accounts, bump, cx))
        .child(sources::render_sources_card(
            session,
            &normalize_account_harness(&harness),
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
    target: &account_setup::AccountTarget,
    account_count: usize,
    panel_open: bool,
    confirm_open: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let label = providers::provider_label(&session.snapshot, &target.harness);
    let (sign_in, add) = match target.binding {
        Some(binding) => {
            let sign_in = match binding.refusal(&session.snapshot) {
                Some(reason) => components::disabled_cta(
                    "unified-sources-add-local-cli",
                    "Sign in via CLI",
                    reason,
                ),
                None => {
                    components::secondary_button("unified-sources-add-local-cli", "Sign in via CLI")
                        .tooltip(components::text_tooltip(
                            "Opens the provider's own sign-in on this machine",
                        ))
                        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                            account_setup::sign_in(s, binding, "", None, cx);
                        }))
                }
            };
            let add = if panel_open {
                components::secondary_button("pools-add-source", "Close form")
            } else if confirm_open {
                components::secondary_button("pools-add-source", "Add account")
            } else {
                components::primary_button("pools-add-source", "Add account")
            }
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                if panel_open {
                    add_source::close_form(cx);
                } else {
                    add_source::open_form(s, binding, cx);
                }
            }));
            (sign_in, add)
        }
        None => {
            let reason = unsupported_reason(&label);
            (
                components::disabled_cta(
                    "unified-sources-add-local-cli",
                    "Sign in via CLI",
                    reason.clone(),
                ),
                components::disabled_cta("pools-add-source", "Add account", reason),
            )
        }
    };
    let sign_in = sign_in.debug_selector(|| "unified-sources-add-local-cli".to_owned());
    let add = add.debug_selector(|| "pools-add-source".to_owned());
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
                .child(components::heading(theme::size::HEADING + bump, label).truncate())
                .child(components::metadata(
                    theme::size::CHROME_SMALL + bump,
                    count,
                )),
        )
        .child(row().flex_none().gap(px(8.0)).child(sign_in).child(add))
}

fn unsupported_reason(label: &str) -> String {
    format!("Accounts for {label} cannot be added from Akort")
}

fn render_accounts_card(
    session: &DesktopSession,
    target: &account_setup::AccountTarget,
    accounts: &[&v1::Account],
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    if accounts.is_empty() {
        let body = if target.binding.is_some() {
            "Add an account so agents can run on this provider.".to_owned()
        } else {
            let label = providers::provider_label(&session.snapshot, &target.harness);
            format!("{}.", unsupported_reason(&label))
        };
        return components::card().child(components::empty_state(
            "user-round",
            "No accounts connected",
            body,
        ));
    }
    let mut rows: Vec<AnyElement> = accounts
        .iter()
        .map(|account| pool_account::render_account(session, account, bump, cx).into_any_element())
        .collect();
    if session.is_shadow() {
        rows.push(render_handoff_preference(bump, cx).into_any_element());
    }
    rows_card(rows)
}

/// Prototype preference: no host setting stores it yet, so only the shadow build shows it.
fn render_handoff_preference(bump: f32, cx: &mut Context<DesktopSession>) -> gpui::Stateful<Div> {
    let handoff_mode = ui_state().lock().handoff_mode;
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
    .id("pools-handoff-preference")
    .debug_selector(|| "pools-handoff-preference".to_owned())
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
