//! Sign-in sources in the order they are tried, with reorder, pause and removal.

use super::frame::quota_color;
use super::provider::named;
use super::*;
use akort_ui_kit::components::{Tone, switch, switch_locked};
use akort_ui_kit::format::shorten_home_path;

/// Outcome of the last CLI sign-in, shown until dismissed.
pub(super) fn render_login_state(bump: f32, cx: &mut Context<DesktopSession>) -> Option<Div> {
    let (tone, text, id) = match local_login_state(cx.entity_id()) {
        LocalLoginUiState::Idle => return None,
        LocalLoginUiState::Launching { target_label, .. } => (
            Tone::Info,
            format!("Opening sign-in for {target_label}…"),
            "local-login-dismiss-pending",
        ),
        LocalLoginUiState::Launched {
            target_label,
            session_id,
        } => (
            Tone::Positive,
            format!(
                "Sign-in opened for {target_label} ({session_id}). Finish it in your terminal or browser; the account appears once it is verified."
            ),
            "local-login-dismiss",
        ),
        LocalLoginUiState::Failed {
            target_label,
            message,
        } => (
            Tone::Danger,
            format!("Sign-in for {target_label} failed: {message}"),
            "local-login-dismiss-err",
        ),
        LocalLoginUiState::RenewalDismissed { target_label } => (
            Tone::Info,
            format!(
                "You stopped signing in to {target_label} again. The account {target_label} is still here."
            ),
            "local-login-dismiss",
        ),
    };
    Some(
        notice(tone, text.clone(), bump)
            .debug_selector(move || format!("local-login:{text}"))
            .child(
                components::ghost_button(id, "Dismiss").on_click(cx.listener(
                    |_, _: &ClickEvent, _, cx| {
                        clear_local_login_state(cx.entity_id());
                        cx.notify();
                    },
                )),
            ),
    )
}

/// The list behind "Sign-in order".
pub(super) fn render_sources(
    session: &DesktopSession,
    rows: &[UnifiedAccountRow],
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    ensure_cooldown_ticker(rows_have_active_countdown(rows), cx);
    let refresh = named("unified-sources-refresh", |id| {
        components::icon_button(id, "rotate-cw", false)
    })
    .tooltip(components::text_tooltip("Check sign-ins again"))
    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.refresh_account_sources(cx)));
    let note = if rows.is_empty() {
        "None added yet. Add an account to set the order."
    } else {
        "Used from top to bottom."
    };
    let header = row()
        .justify_between()
        .gap(px(12.0))
        .min_h(px(40.0))
        .px(px(16.0))
        .child(components::metadata(theme::size::CHROME_SMALL + bump, note).flex_1())
        .child(refresh.mr(px(-7.0)));
    let mut items = vec![header.into_any_element()];
    for (idx, source) in rows.iter().enumerate() {
        let item = render_source(session, source, idx > 0, idx + 1 < rows.len(), bump, cx);
        items.push(item.into_any_element());
    }
    divided(items)
}

fn source_order(s: &DesktopSession, harness: &str) -> Vec<String> {
    s.account_sources_for_harness(harness)
        .into_iter()
        .filter_map(|src| src.r#ref.as_ref().map(|r| r.id.clone()))
        .collect()
}

fn move_button(
    source: &UnifiedAccountRow,
    delta: isize,
    enabled: bool,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let (name, icon_name, tip) = if delta < 0 {
        ("up", "arrow-up", "Move up")
    } else {
        ("down", "arrow-down", "Move down")
    };
    let id = format!("source-move-{name}-{}", source.source_id);
    if !enabled {
        return named(id, |id| {
            frame::disabled_icon_button(id, icon_name, "Already at this end of the list")
        })
        .into_any_element();
    }
    let (harness, source_id) = (source.harness_key.clone(), source.source_id.clone());
    named(id, |id| components::icon_button(id, icon_name, false))
        .tooltip(components::text_tooltip(tip))
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            if let Some(next) = move_source_by_delta(&source_order(s, &harness), &source_id, delta)
            {
                s.reorder_account_sources(&harness, next, cx);
            }
        }))
        .into_any_element()
}

fn quota_cell(label: &'static str, model: &QuotaBarModel, bump: f32) -> Div {
    col()
        .w(px(150.0))
        .flex_none()
        .gap(px(6.0))
        .child(
            row()
                .justify_between()
                .gap(px(8.0))
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::BODY,
                    format!("{label}: {}", model.pct_label),
                ))
                .child(
                    components::metadata(
                        theme::size::CHROME_SMALL + bump,
                        model.resets_label.clone(),
                    )
                    .truncate(),
                ),
        )
        .child(components::progress_bar(
            model.used_fraction,
            quota_color(model.used_fraction),
        ))
}

fn source_meta(source: &UnifiedAccountRow) -> String {
    match account_rows::typed_identity(&source.source_id, &source.upstream_identity) {
        Some(identity) => format!("{}, {identity}", source.kind_label),
        None => source.kind_label.to_owned(),
    }
}

fn render_source(
    session: &DesktopSession,
    source: &UnifiedAccountRow,
    can_up: bool,
    can_down: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<Div> {
    let source_id = source.source_id.clone();
    let stored = session.snapshot.account_sources.get(&source_id);
    let address = source.endpoint_or_home.as_deref().map(shorten_home_path);
    let technical = format!(
        "Refreshed by {}, {}",
        source.refresh_owner_label,
        if source.secret_ref_configured {
            "secret reference set"
        } else {
            "no secret reference"
        }
    );
    let meta = source_meta(source);
    let pill = if source.in_cooldown {
        Some((
            source
                .cooldown_label
                .clone()
                .unwrap_or_else(|| "Cooling down".to_owned()),
            Tone::Warn,
        ))
    } else {
        (!source.enabled).then(|| ("Turned off".to_owned(), Tone::Neutral))
    };
    let handle = named(format!("source-drag-{source_id}"), |id| div().id(id))
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(24.0))
        .rounded(px(theme::radius::CHIP))
        .cursor(CursorStyle::OpenHand)
        .hover(|s| s.bg(theme::SURFACE_ACTIVE))
        .tooltip(components::text_tooltip("Drag to change the order"))
        .child(components::icon("grip-vertical", 13.0, theme::TERTIARY))
        .on_drag(
            SourceDragItem {
                source_id: source_id.clone(),
                harness_key: source.harness_key.clone(),
            },
            |_, _, _, cx| cx.new(|_| EmptyView),
        );
    let toggled = stored.cloned().map(|mut next| {
        next.enabled = !next.enabled;
        next
    });
    let own = cx.entity_id();
    let locked = stored.and_then(|stored| key_repair::lock_reason(own, stored, cx));
    let toggle = named(format!("source-toggle-{source_id}"), |id| match locked {
        Some(reason) => switch_locked(id, source.enabled, reason),
        None => {
            switch(id, source.enabled).on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                if let Some(next) = toggled.clone() {
                    s.update_account_source(next, cx);
                }
            }))
        }
    });
    let top = row()
        .gap(px(10.0))
        .child(handle)
        .child(
            components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::TERTIARY,
                (source.priority + 1).to_string(),
            )
            .flex_none(),
        )
        .child(
            title_block(source.label.clone(), Some(meta.into()), bump)
                .children(address.map(|address| {
                    components::mono(theme::size::MONO_COUNTER + bump, theme::MUTED, address)
                        .truncate()
                }))
                .id(SharedString::from(format!("source-title-{source_id}")))
                .tooltip(components::text_tooltip(technical)),
        )
        .children(pill.map(|(text, tone)| components::state_pill(text, tone.fg(), tone.fill())))
        .child(toggle);
    let quotas = row()
        .flex_1()
        .flex_wrap()
        .gap(px(20.0))
        .children(source.quota_5h.as_ref().map(|q| quota_cell("5 h", q, bump)))
        .children(source.quota_7d.as_ref().map(|q| quota_cell("7 d", q, bump)));
    let bottom = row()
        .flex_wrap()
        .gap(px(12.0))
        .pl(px(51.0))
        .child(quotas)
        .child(render_source_actions(session, source, can_up, can_down, cx));

    let drop_target = source_id.clone();
    let drop_harness = source.harness_key.clone();
    named(format!("unified-drop-{source_id}"), |id| col().id(id))
        .gap(px(8.0))
        .px(px(12.0))
        .py(px(12.0))
        .on_drop(cx.listener(move |s, item: &SourceDragItem, _, cx| {
            if item.harness_key != drop_harness {
                return;
            }
            let ids = source_order(s, &drop_harness);
            let position = |id: &str| ids.iter().position(|known| known == id);
            let (Some(from), Some(to)) = (position(&item.source_id), position(&drop_target)) else {
                return;
            };
            if let Some(next) = reorder_source_ids(&ids, from, to) {
                s.reorder_account_sources(&drop_harness, next, cx);
            }
        }))
        .child(top)
        .child(bottom)
}

fn render_source_actions(
    session: &DesktopSession,
    source: &UnifiedAccountRow,
    can_up: bool,
    can_down: bool,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let source_id = source.source_id.clone();
    let mut actions = row().flex_none().gap(px(4.0));
    if source.kind == v1::AccountSourceKind::Local {
        let (login_id, provider) = (source_id.clone(), source.harness_key.clone());
        actions = actions.child(
            named(format!("source-cli-login-{source_id}"), |id| {
                components::ghost_button(id, "Sign in again")
            })
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                trigger_local_account_login(s, &login_id, &provider, None, None, cx);
            })),
        );
    }
    let account = source
        .account_id
        .as_ref()
        .and_then(|id| Some((id, session.snapshot.accounts.get(id)?)));
    if let Some((account_id, account)) = account {
        let (harness, account_id) = (account.harness_key.clone(), account_id.clone());
        use v1::AccountLifecycleStatus as Status;
        let (next, label) = if source.account_status == Some(Status::AccountStatusDraining) {
            (Status::AccountStatusActive, "Resume")
        } else {
            (Status::AccountStatusDraining, "Stop new agents")
        };
        actions = actions.child(
            named(format!("source-drain-{source_id}"), |id| {
                components::ghost_button(id, label)
            })
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                s.set_account_status(
                    &harness,
                    &account_id,
                    next,
                    v1::AccountDrainPolicy::AccountDrainKeepPins,
                    cx,
                );
            })),
        );
    }
    let remove_id = source_id.clone();
    actions
        .child(move_button(source, -1, can_up, cx))
        .child(move_button(source, 1, can_down, cx))
        .child(
            named(format!("source-remove-{source_id}"), |id| {
                components::icon_button(id, "trash", false)
            })
            .tooltip(components::text_tooltip("Remove this sign-in"))
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                s.remove_account_source(&remove_id, cx);
            })),
        )
}

#[derive(Clone)]
struct SourceDragItem {
    source_id: String,
    harness_key: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sign_in_shows_a_typed_identity_and_no_machine_key() {
        let meta = |identity: &str| {
            let source = v1::AccountSource {
                kind: Some(v1::AccountSourceKind::Local as i32),
                upstream_identity: identity.to_owned(),
                ..Default::default()
            };
            let snapshot = StoreSnapshot::default();
            source_meta(&build_unified_account_row(&snapshot, &source, 0))
        };
        assert_eq!(meta("you@example.com"), "Local, you@example.com");
        assert_eq!(meta("local:claude:work"), "Local");
        assert_eq!(
            meta("claude-token:0123456789abcdef0123456789abcdef"),
            "Local"
        );
    }
}
