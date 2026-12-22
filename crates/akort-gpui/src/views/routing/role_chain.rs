//! Role header, ordered fallback routes and the dev-only fault simulator.

use super::*;
use crate::components::Tone;
use crate::views::settings::widgets::disclosure;

const ROLE_RULES_CHANGED: &str =
    "These rules changed while you were editing. Discard your changes to see them.";

pub(super) fn render_role_header(
    session: &DesktopSession,
    role: &str,
    role_key: &str,
    draft: &PolicyDraft,
    fetching: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let snapshot = &session.snapshot;
    let ready = chain_edits_ready(snapshot, role_key, draft);
    let policy = find_policy_for_role(snapshot, role_key);
    let saveable = !draft.chain.is_empty() || policy.and_then(|p| p.primary.as_ref()).is_some();

    let add = if ready && next_snapshot_fallback_candidate(snapshot, draft).is_some() {
        let key = role_key.to_owned();
        components::secondary_button("chain-add", "Add route")
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                let mut st = ui_state().lock();
                let d = st
                    .role_drafts
                    .entry((cx.entity_id(), key.clone()))
                    .or_default();
                if try_add_fallback_entry(&s.snapshot, &key, d) {
                    cx.notify();
                }
            }))
            .into_any_element()
    } else {
        let reason = if ready {
            "No other models are available to add"
        } else {
            chain_disabled_tooltip(fetching)
        };
        components::disabled_cta("chain-add-loading", "Add route", reason).into_any_element()
    };
    let outdated = draft.outdated(&role_policy_base(snapshot, role_key));
    let reload = outdated.then(|| {
        let key = role_key.to_owned();
        components::secondary_button("chain-reload", "Discard my changes")
            .debug_selector(|| "chain-reload".to_owned())
            .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                let draft_key = (cx.entity_id(), key.clone());
                ui_state().lock().role_drafts.remove(&draft_key);
                cx.notify();
            }))
    });
    let save = if outdated {
        components::disabled_cta("chain-save", "Save", ROLE_RULES_CHANGED).into_any_element()
    } else if let Some(reason) = draft.save_wait() {
        components::disabled_cta("chain-save", "Save", reason).into_any_element()
    } else if saveable {
        let (name, key) = (role.to_owned(), role_key.to_owned());
        components::primary_button("chain-save", "Save")
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                role_save::save_role(s, &name, &key, cx);
            }))
            .into_any_element()
    } else {
        components::disabled_cta("chain-save-empty", "Save", "Add a route before saving")
            .into_any_element()
    };
    let detail = if outdated {
        ROLE_RULES_CHANGED
    } else if let Some(waiting) = draft.save_wait() {
        waiting
    } else if draft.dirty || draft.chain_dirty {
        "Unsaved changes"
    } else if policy.is_some() {
        "How agents in this role pick a model"
    } else {
        "No rules saved for this role yet"
    };
    row()
        .justify_between()
        .gap(px(16.0))
        .child(
            row()
                .flex_1()
                .gap(px(12.0))
                .child(components::role_tile(role_key).size(px(32.0)))
                .child(
                    col()
                        .gap(px(3.0))
                        .child(components::heading(
                            theme::size::HEADING + bump,
                            role.to_owned(),
                        ))
                        .child(components::metadata(
                            theme::size::CHROME_SMALL + bump,
                            detail,
                        )),
                ),
        )
        .child(
            row()
                .flex_none()
                .gap(px(8.0))
                .children(reload)
                .child(add)
                .child(div().debug_selector(|| "chain-save".to_owned()).child(save)),
        )
}

type ChainEdit = fn(&StoreSnapshot, &str, &mut PolicyDraft, usize) -> bool;

fn chain_action(
    (name, icon_name, tip): (&'static str, &'static str, &'static str),
    edit: ChainEdit,
    idx: usize,
    role_key: &str,
    blocked: Option<&'static str>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    if let Some(reason) = blocked {
        return frame::disabled_icon_button(
            SharedString::from(format!("chain-{name}-loading-{idx}")),
            icon_name,
            reason,
        )
        .into_any_element();
    }
    let key = role_key.to_owned();
    components::icon_button(
        SharedString::from(format!("chain-{name}-{idx}")),
        icon_name,
        false,
    )
    .tooltip(components::text_tooltip(tip))
    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
        let mut st = ui_state().lock();
        let d = st
            .role_drafts
            .entry((cx.entity_id(), key.clone()))
            .or_default();
        if edit(&s.snapshot, &key, d, idx) {
            cx.notify();
        }
    }))
    .into_any_element()
}

pub(super) fn render_chain_card(
    session: &DesktopSession,
    role_key: &str,
    draft: &PolicyDraft,
    fetching: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    if draft.chain.is_empty() {
        return components::card().child(components::empty_state(
            "shuffle",
            "No fallback routes yet",
            "Add a route so this role keeps working when its first choice is unavailable.",
        ));
    }
    let ready = chain_edits_ready(&session.snapshot, role_key, draft);
    let blocked = (!ready).then(|| chain_disabled_tooltip(fetching));
    let rows: Vec<AnyElement> = draft
        .chain
        .iter()
        .enumerate()
        .map(|(idx, entry)| {
            let place = match entry.execution_mode {
                v1::RouteExecutionMode::LocalExecution => "Runs on this machine",
                v1::RouteExecutionMode::RemoteInferenceLocalExecution => {
                    "Remote model, runs on this machine"
                }
            };
            let used = entry
                .health_meter
                .strip_suffix('%')
                .and_then(|raw| raw.parse::<u32>().ok())
                .map(|pct| {
                    let color = match frame::quota_color(pct as f32 / 100.0) {
                        theme::RUNNING_DOT => theme::MUTED,
                        other => other,
                    };
                    components::text(
                        theme::size::CHROME_SMALL + bump,
                        color,
                        format!("{pct}% used"),
                    )
                    .flex_none()
                });
            row()
                .gap(px(12.0))
                .min_h(px(56.0))
                .px(px(16.0))
                .py(px(8.0))
                .child(
                    components::mono(
                        theme::size::MONO_COUNTER + bump,
                        theme::TERTIARY,
                        (idx + 1).to_string(),
                    )
                    .flex_none()
                    .w(px(16.0)),
                )
                .child(title_block(
                    entry.display_label.clone(),
                    Some(format!("{}. {place}", entry.pool_badge).into()),
                    bump,
                ))
                .children(used)
                .child(
                    row()
                        .flex_none()
                        .child(chain_action(
                            ("up", "arrow-up", "Move up"),
                            try_move_fallback_up,
                            idx,
                            role_key,
                            blocked,
                            cx,
                        ))
                        .child(chain_action(
                            ("down", "arrow-down", "Move down"),
                            try_move_fallback_down,
                            idx,
                            role_key,
                            blocked,
                            cx,
                        ))
                        .child(chain_action(
                            ("remove", "x", "Remove route"),
                            try_remove_fallback_entry,
                            idx,
                            role_key,
                            blocked,
                            cx,
                        )),
                )
                .into_any_element()
        })
        .collect();
    components::card()
        .child(card_header(
            "Route order",
            Some("Tried from top to bottom".into()),
            bump,
        ))
        .child(divided(rows))
}

pub(super) fn render_fault_simulator(bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let north = || ACCOUNT_NORTH.to_owned();
    let faults = [
        (
            "sim-outage",
            "Outage",
            ScenarioInput::ProviderOutage {
                account_key: north(),
            },
        ),
        (
            "sim-429",
            "Brief rate limit",
            ScenarioInput::MicroRateLimit {
                account_key: north(),
                retry_after_ms: 4_000,
            },
        ),
        (
            "sim-macro",
            "Quota exhausted",
            ScenarioInput::MacroQuotaExhausted {
                account_key: north(),
            },
        ),
        (
            "sim-restore",
            "Restore",
            ScenarioInput::ProviderRecovered {
                account_key: north(),
            },
        ),
    ];
    components::card().child(disclosure(
        "dev-sim-disclosure",
        "Dev fault simulator",
        bump,
        cx,
        |cx| {
            col()
                .child(notice(
                    Tone::Warn,
                    "Injects faults into the simulated backend.",
                    bump,
                ))
                .child(
                    row()
                        .flex_wrap()
                        .gap(px(8.0))
                        .children(faults.map(|(id, label, input)| {
                            components::secondary_button(id, label).on_click(cx.listener(
                                move |s, _: &ClickEvent, _, cx| {
                                    s.inject_scenario(input.clone(), cx);
                                },
                            ))
                        })),
                )
        },
    ))
}

fn next_snapshot_fallback_candidate(
    snapshot: &StoreSnapshot,
    draft: &PolicyDraft,
) -> Option<ChainDraft> {
    let mut models: Vec<&v1::Model> = snapshot.models.values().collect();
    models.sort_by(|a, b| {
        a.harness_key
            .cmp(&b.harness_key)
            .then_with(|| a.model_key.cmp(&b.model_key))
    });
    for model in models {
        let pool_key = snapshot
            .pools
            .values()
            .find(|p| p.harness_key == model.harness_key)
            .map(|p| p.pool_key.clone())
            .unwrap_or_default();
        let env_id = if !model.host_environment_id.is_empty() {
            model.host_environment_id.clone()
        } else if !snapshot.environment_id.is_empty() {
            snapshot.environment_id.clone()
        } else {
            ENV_LOCAL.to_owned()
        };
        let execution_mode =
            if env_id != snapshot.environment_id && !snapshot.environment_id.is_empty() {
                v1::RouteExecutionMode::RemoteInferenceLocalExecution
            } else {
                v1::RouteExecutionMode::LocalExecution
            };
        let dup = draft.chain.iter().any(|c| {
            c.harness_key == model.harness_key
                && c.model_key == model.model_key
                && c.pool_key == pool_key
                && c.environment_id == env_id
        });
        if dup {
            continue;
        }
        let route = v1::RouteTarget {
            environment_id: env_id,
            harness_key: model.harness_key.clone(),
            model_key: model.model_key.clone(),
            pool_key,
            effort_key: None,
            execution_mode: Some(execution_mode as i32),
        };
        return Some(route_to_chain_draft(&route, snapshot, None));
    }
    None
}

pub(super) fn try_add_fallback_entry(
    snapshot: &StoreSnapshot,
    role_key: &str,
    draft: &mut PolicyDraft,
) -> bool {
    if !chain_edits_ready(snapshot, role_key, draft) || draft.chain.len() >= 6 {
        return false;
    }
    let Some(candidate) = next_snapshot_fallback_candidate(snapshot, draft) else {
        return false;
    };
    draft.chain.push(candidate);
    draft.mark_chain_edited();
    true
}

pub(super) fn try_move_fallback_up(
    snapshot: &StoreSnapshot,
    role_key: &str,
    draft: &mut PolicyDraft,
    idx: usize,
) -> bool {
    if !chain_edits_ready(snapshot, role_key, draft) || idx == 0 || idx >= draft.chain.len() {
        return false;
    }
    draft.chain.swap(idx, idx - 1);
    draft.mark_chain_edited();
    true
}

pub(super) fn try_move_fallback_down(
    snapshot: &StoreSnapshot,
    role_key: &str,
    draft: &mut PolicyDraft,
    idx: usize,
) -> bool {
    if !chain_edits_ready(snapshot, role_key, draft) || idx + 1 >= draft.chain.len() {
        return false;
    }
    draft.chain.swap(idx, idx + 1);
    draft.mark_chain_edited();
    true
}

pub(super) fn try_remove_fallback_entry(
    snapshot: &StoreSnapshot,
    role_key: &str,
    draft: &mut PolicyDraft,
    idx: usize,
) -> bool {
    if !chain_edits_ready(snapshot, role_key, draft)
        || draft.chain.len() <= 1
        || idx >= draft.chain.len()
    {
        return false;
    }
    draft.chain.remove(idx);
    draft.mark_chain_edited();
    true
}
