//! Accounts of one provider: quota, lifecycle, sign-in sources and pinned agents.

use super::*;
use crate::session::SettingsAnchor;
use crate::views::settings::parts::{anchor_target, page_title};

pub(super) fn render_pools(
    session: &DesktopSession,
    target: &account_setup::AccountTarget,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let harness = &target.harness;
    let force_target = ui_state()
        .lock()
        .force_migrate_target
        .clone()
        .filter(|(owner, ..)| providers::same_provider(owner, harness));
    let snapshot = &session.snapshot;
    let mut accounts: Vec<&v1::Account> = snapshot
        .accounts
        .values()
        .filter(|a| providers::same_provider(&a.harness_key, harness))
        .collect();
    accounts.sort_by(|a, b| {
        account_rank(&a.label)
            .cmp(&account_rank(&b.label))
            .then_with(|| a.label.cmp(&b.label))
    });

    let now_unix_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let accounts_card = render_accounts_card(session, target, &accounts, bump, cx);
    let sources_card = sources::render_sources_card(
        session,
        &normalize_account_harness(harness),
        now_unix_secs,
        bump,
        cx,
    );
    let sources_card = anchor_target(session, &SettingsAnchor::SignInOrder, sources_card, cx);
    col()
        .gap(px(16.0))
        .child(render_header(
            session,
            target,
            accounts.len(),
            force_target.is_some(),
            bump,
            cx,
        ))
        .children(sources::render_login_state(bump, cx))
        .children(force_target.map(|target| render_force_confirm(target, bump, cx)))
        .child(accounts_card)
        .child(sources_card)
        .child(pins::render_pins(session, harness, &accounts, bump, cx))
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
            let add = if confirm_open {
                components::secondary_button("pools-add-source", "Add account")
            } else {
                components::primary_button("pools-add-source", "Add account")
            }
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                accounts::open_add_account(s, Some(binding.provider), cx);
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
    let actions = row()
        .gap(px(8.0))
        .child(sign_in)
        .child(add)
        .into_any_element();
    page_title(label, Some(count.into()), Some(actions), bump)
}

pub(super) fn unsupported_reason(label: &str) -> String {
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
        .map(|account| {
            let id = account.r#ref.as_ref().map_or("", |r| r.id.as_str());
            let row = pool_account::render_account(session, account, bump, cx);
            anchor_target(session, &SettingsAnchor::Account(id.to_owned()), row, cx)
                .into_any_element()
        })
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
