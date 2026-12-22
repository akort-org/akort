//! Per-role routing: fallback order, triggers, switch-back and pool rules, guidelines.

use super::*;
use crate::views::settings::widgets::switch;

const ROLES: [&str; 12] = [
    "Coordinator",
    "Lead",
    "Implementer",
    "Reviewer",
    "Tester",
    "Watcher",
    "Probe",
    "Research",
    "Architect",
    "Release",
    "Docs",
    "Security",
];
const COLUMN_W: f32 = 860.0;

pub(super) fn render_roles(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let role = ui_state().lock().selected_role.clone();
    let role_key = role.to_ascii_lowercase();
    if let Some(policy) = find_policy_for_role(&session.snapshot, &role_key) {
        ensure_fallback_entries_fetched(session, policy, cx);
    }
    let (draft, fetching) = hydrated_draft(session, &role_key, cx.entity_id());

    let content = col()
        .gap(px(16.0))
        .child(role_chain::render_role_header(
            session, &role, &role_key, &draft, fetching, bump, cx,
        ))
        .children(role_save::render_outcome(&draft, &role_key, bump, cx))
        .child(role_chain::render_chain_card(
            session, &role_key, &draft, fetching, bump, cx,
        ))
        .child(render_triggers(&role_key, &draft, bump, cx))
        .child(render_switch_back(
            &role_key,
            draft.failback_policy,
            bump,
            cx,
        ))
        .children(session.is_shadow().then(|| render_pool_rules(bump, cx)))
        .child(render_guidelines(session.is_shadow(), bump, cx))
        .children(
            (session.dev_mode && session.is_shadow())
                .then(|| role_chain::render_fault_simulator(bump, cx)),
        );
    div()
        .flex()
        .flex_row()
        .flex_1()
        .min_h_0()
        .child(render_role_list(&role, bump, cx))
        .child(
            col()
                .flex_1()
                .h_full()
                .child(page_scroll("roles-editor-scroll", COLUMN_W, content)),
        )
        .into_any_element()
}

/// The role's draft, refreshed from the snapshot unless it has unsaved edits.
fn hydrated_draft(
    session: &DesktopSession,
    role_key: &str,
    session_id: EntityId,
) -> (PolicyDraft, bool) {
    let snapshot = &session.snapshot;
    let mut st = ui_state().lock();
    let policy = find_policy_for_role(snapshot, role_key);
    let policy_ref = policy.and_then(|p| p.r#ref.as_ref());
    let revision = policy_ref.map_or(0, |r| r.revision);
    let policy_id = policy_ref.map(|r| r.id.clone());
    let fetching = policy_id.as_ref().is_some_and(|id| {
        st.fallback_entries_fetching
            .contains(&(id.clone(), revision))
    });
    let cached = policy_id
        .as_deref()
        .and_then(|id| st.fallback_entries_cache.get(id))
        .filter(|c| c.revision == revision)
        .cloned();
    let base = role_policy_base(snapshot, role_key);
    let draft_key = (session_id, role_key.to_owned());
    let needs_hydrate = match st.role_drafts.get_mut(&draft_key) {
        None => true,
        Some(d) => {
            d.settle(&base);
            d.needs_hydrate(&base)
        }
    };
    if needs_hydrate {
        st.role_drafts.insert(
            draft_key.clone(),
            hydrate_policy_draft_with_entries(snapshot, role_key, cached.as_ref()),
        );
    } else if let (Some(policy), Some(cached)) = (policy, cached.as_ref())
        && let Some(d) = st.role_drafts.get_mut(&draft_key)
        && d.base == base
        && !d.chain_dirty
        && d.entries_loaded_revision != Some(cached.revision)
    {
        apply_cached_fallback_entries(snapshot, policy, cached, d);
    }
    let draft = st.role_drafts.get(&draft_key).cloned().unwrap_or_default();
    (draft, fetching)
}

fn render_role_list(
    selected: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<Div> {
    list_column("role-list")
        .child(list_label("Roles", ROLES.len()))
        .children(ROLES.into_iter().map(|role| {
            let active = selected == role;
            list_row(SharedString::from(format!("role-item-{role}")), active)
                .gap(px(10.0))
                .child(components::icon(
                    theme::role_icon_name(&role.to_ascii_lowercase()),
                    14.0,
                    if active { theme::INK } else { theme::TERTIARY },
                ))
                .child(components::text(
                    theme::size::NODE_TITLE + bump,
                    if active { theme::INK } else { theme::BODY },
                    role,
                ))
                .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                    ui_state().lock().selected_role = role.to_owned();
                    cx.notify();
                }))
        }))
}

/// Edits the role's draft and marks it unsaved.
fn on_click_edit(
    control: gpui::Stateful<Div>,
    role_key: &str,
    edit: impl Fn(&mut PolicyDraft) + 'static,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<Div> {
    let role_key = role_key.to_owned();
    control.on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
        let mut st = ui_state().lock();
        let draft = st
            .role_drafts
            .entry((cx.entity_id(), role_key.clone()))
            .or_default();
        edit(draft);
        draft.mark_edited();
        cx.notify();
    }))
}

fn titled_card(title: &'static str, rows: Vec<AnyElement>, bump: f32) -> Div {
    components::card()
        .child(card_header(title, None, bump))
        .child(divided(rows))
}

fn render_triggers(
    role_key: &str,
    draft: &PolicyDraft,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let quota = on_click_edit(
        switch("trig-macro", draft.on_macro_quota).debug_selector(|| "trig-macro".to_owned()),
        role_key,
        |d| d.on_macro_quota = !d.on_macro_quota,
        cx,
    );
    let outage_label = draft
        .outage_after_secs
        .map_or_else(|| "Off".to_owned(), |secs| format!("After {secs} s"));
    let outage = on_click_edit(
        components::secondary_button("trig-outage", outage_label)
            .tooltip(components::text_tooltip("Click to change the delay")),
        role_key,
        |d| d.outage_after_secs = next_outage_secs(d.outage_after_secs),
        cx,
    );
    let model_error = on_click_edit(
        switch("trig-model-err", draft.on_model_error)
            .debug_selector(|| "trig-model-err".to_owned()),
        role_key,
        |d| d.on_model_error = !d.on_model_error,
        cx,
    );
    let offline = on_click_edit(
        switch("trig-offline", draft.on_offline_use_local),
        role_key,
        |d| d.on_offline_use_local = !d.on_offline_use_local,
        cx,
    );
    titled_card(
        "Move to the next route when",
        [
            setting_row("Quota runs out", None, quota, bump),
            setting_row("The provider is down", None, outage, bump),
            setting_row("The model returns errors", None, model_error, bump),
            setting_row(
                "You are offline",
                Some("Uses your local model instead.".into()),
                offline,
                bump,
            ),
        ]
        .map(IntoElement::into_any_element)
        .into(),
        bump,
    )
}

fn render_switch_back(
    role_key: &str,
    policy: v1::FailbackPolicy,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let options = [
        (
            v1::FailbackPolicy::FailbackNewAgentsImmediately,
            "New agents only",
        ),
        (v1::FailbackPolicy::FailbackNextTurn, "Next turn"),
        (v1::FailbackPolicy::FailbackManual, "When I say so"),
    ];
    let detail = match policy {
        v1::FailbackPolicy::FailbackNewAgentsImmediately => {
            "New agents use the first route again. Running agents stay where they are."
        }
        v1::FailbackPolicy::FailbackNextTurn => {
            "Running agents move back after their current turn."
        }
        v1::FailbackPolicy::FailbackManual => {
            "Agents stay on the fallback until you switch them back."
        }
    };
    let control = components::segmented(options.into_iter().map(|(target, label)| {
        on_click_edit(
            components::segment(
                SharedString::from(format!("switch-back-{label}")),
                label,
                policy == target,
            ),
            role_key,
            move |d| d.failback_policy = target,
            cx,
        )
    }));
    components::card().child(setting_row(
        "When the first route recovers",
        Some(detail.into()),
        control,
        bump,
    ))
}

/// Prototype rules: no host setting stores them yet, so only the shadow build shows them.
fn render_pool_rules(bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let (sticky, brief, tier1) = {
        let st = ui_state().lock();
        (
            st.pool_sticky_cache,
            st.pool_keep_brief_rate_limit,
            st.pool_exhaust_tier1,
        )
    };
    let rule = |id: &'static str,
                title: &'static str,
                detail: Option<&'static str>,
                on: bool,
                pick: fn(&mut RoutingUiState) -> &mut bool| {
        setting_row(
            title,
            detail.map(Into::into),
            switch(id, on).on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                let mut st = ui_state().lock();
                let value = pick(&mut st);
                *value = !*value;
                cx.notify();
            })),
            bump,
        )
        .into_any_element()
    };
    let rows = vec![
        rule(
            "pool-rule-sticky",
            "Keep each agent on one account",
            Some("Keeps its prompt cache warm."),
            sticky,
            |st| &mut st.pool_sticky_cache,
        ),
        rule(
            "pool-rule-brief-limit",
            "Wait out short rate limits",
            None,
            brief,
            |st| &mut st.pool_keep_brief_rate_limit,
        ),
        rule(
            "pool-rule-tier1",
            "Try every account before the next route",
            None,
            tier1,
            |st| &mut st.pool_exhaust_tier1,
        ),
    ];
    titled_card("Accounts", rows, bump).debug_selector(|| "roles-pool-rules".to_owned())
}

const GUIDELINES_UNAVAILABLE: &str = "Viewing and editing them here is not available yet.";

/// The scope switch only picks which guidelines would be shown, so live users get the note alone.
fn render_guidelines(shadow: bool, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    if !shadow {
        return components::card().child(setting_row(
            "Guidelines",
            Some(GUIDELINES_UNAVAILABLE.into()),
            div(),
            bump,
        ));
    }
    let scope = ui_state().lock().guidelines_scope;
    let detail = match scope {
        GuidelinesScope::Global => "Apply to this role in every project.",
        GuidelinesScope::Repository => "Apply to this role in one project.",
        GuidelinesScope::RootTree => "Apply to this role in one thread only.",
    };
    let control = components::segmented(
        [
            (GuidelinesScope::Global, "Everywhere"),
            (GuidelinesScope::Repository, "Project"),
            (GuidelinesScope::RootTree, "Thread"),
        ]
        .map(|(target, label)| {
            components::segment(
                SharedString::from(format!("guide-scope-{label}")),
                label,
                scope == target,
            )
            .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                ui_state().lock().guidelines_scope = target;
                cx.notify();
            }))
        }),
    );
    let control = control.debug_selector(|| "roles-guideline-scope".to_owned());
    components::card().child(setting_row(
        "Guidelines",
        Some(format!("{detail} {GUIDELINES_UNAVAILABLE}").into()),
        control,
        bump,
    ))
}

fn next_outage_secs(current: Option<u64>) -> Option<u64> {
    match current {
        None => Some(MIN_OUTAGE_FAILOVER_SECS),
        Some(s) if s < 60 => Some(60),
        Some(s) if s < 120 => Some(120),
        Some(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outage_cycle_never_drops_below_minimum_delay() {
        let mut cur = None;
        for _ in 0..8 {
            cur = next_outage_secs(cur);
            if let Some(secs) = cur {
                assert!(secs >= MIN_OUTAGE_FAILOVER_SECS);
            }
        }
        assert!(PolicyDraft::default().outage_after_secs.unwrap() >= MIN_OUTAGE_FAILOVER_SECS);
    }
}
