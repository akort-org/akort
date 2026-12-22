use std::time::{Duration, SystemTime, UNIX_EPOCH};

use akort_client::StoreSnapshot;
use gpui::{
    Anchor, Animation, AnimationExt as _, AnyElement, ClickEvent, Context, FontWeight,
    InteractiveElement, IntoElement, MouseButton, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, anchored, deferred, div, point,
    prelude::FluentBuilder as _, px,
};

use crate::components;
use crate::layout::LayoutRects;
use crate::perf::ease_out_quint;
use crate::session::{
    DesktopSession, EnvTab, ManagementView, RoutingTab, SettingsTab, sorted_account_sources,
};
use crate::theme::{self, AgentState, radius};
use crate::v1;
use crate::views::routing::{
    QuotaBarModel, UnifiedAccountRow, build_unified_account_row, ensure_cooldown_ticker,
    rows_have_active_countdown,
};

pub(super) const ACCOUNT_POPOVER_W: f32 = 324.0;
const MAX_COMPACT_UNIFIED_ACCOUNTS: usize = 4;

pub(super) fn compact_unified_account_rows(
    snapshot: &StoreSnapshot,
    now_unix_secs: i64,
) -> Vec<UnifiedAccountRow> {
    sorted_account_sources(snapshot)
        .into_iter()
        .take(MAX_COMPACT_UNIFIED_ACCOUNTS)
        .map(|source| build_unified_account_row(snapshot, source, now_unix_secs))
        .collect()
}

pub(super) fn format_compact_quota(model: Option<&QuotaBarModel>) -> String {
    match model {
        Some(model) => format!(
            "{} {} · {}",
            model.window_label, model.pct_label, model.resets_label
        ),
        None => "—".to_owned(),
    }
}

pub(super) fn open_remote_account_settings(
    session: &mut DesktopSession,
    cx: &mut Context<DesktopSession>,
) {
    session.set_settings_tab(SettingsTab::Remote, cx);
    session.open_management(None, cx);
    session.set_settings_open(true, cx);
    session.close_account_popover(cx);
}

pub(super) fn display_server_host(url: &str) -> String {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return "Not configured".to_owned();
    }
    trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed)
        .trim_end_matches('/')
        .to_owned()
}

fn sorted_environments(session: &DesktopSession) -> Vec<(&str, &v1::Environment)> {
    let local_id = session.snapshot.environment_id.as_str();
    let mut envs: Vec<(&str, &v1::Environment)> = session
        .snapshot
        .environments
        .iter()
        .map(|(id, env)| (id.as_str(), env))
        .collect();
    envs.sort_by(|(a_id, a), (b_id, b)| {
        let a_local = *a_id == local_id;
        let b_local = *b_id == local_id;
        let a_online = a.stale_since.is_none();
        let b_online = b.stale_since.is_none();
        b_local
            .cmp(&a_local)
            .then_with(|| b_online.cmp(&a_online))
            .then_with(|| {
                a.latency_ms
                    .unwrap_or(u32::MAX)
                    .cmp(&b.latency_ms.unwrap_or(u32::MAX))
            })
            .then_with(|| a.name.cmp(&b.name))
    });
    envs
}

pub(super) fn render_account_popover(
    session: &DesktopSession,
    layout: &LayoutRects,
    open_gen: u64,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let width = ACCOUNT_POPOVER_W.min((layout.window.w - 24.0).max(260.0));
    let anchor_x = 12.0;
    let anchor_y = if layout.rail.is_some() {
        (layout.window.h - 52.0).max(layout.chrome.bottom() + 48.0)
    } else {
        (layout.status.y - 12.0).max(layout.chrome.bottom() + 48.0)
    };

    // No client reaches a coordination service yet, so live users get no sync controls or claims.
    let sync_available = session.is_shadow();
    let account = &session.coordination_account;
    let initials = account
        .user_initials
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            account
                .user_email
                .as_deref()
                .and_then(|email| email.chars().next())
                .map(|c| c.to_ascii_uppercase().to_string())
        });

    let avatar = div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(32.0))
        .rounded_full()
        .bg(if account.signed_in {
            theme::TINT
        } else {
            theme::RAISED
        })
        .border_1()
        .border_color(if account.signed_in {
            theme::PRIMARY
        } else {
            theme::LIP
        })
        .child(if let Some(text) = initials.filter(|_| account.signed_in) {
            components::text(theme::size::CHROME + bump, theme::INK, text)
                .font_weight(FontWeight::SEMIBOLD)
                .into_any_element()
        } else {
            components::icon("user-round", 15.0, theme::MUTED).into_any_element()
        });

    let (header_title, header_subtitle) = if account.signed_in {
        (
            account
                .user_email
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "Signed in".to_owned()),
            "Syncing across your devices",
        )
    } else if sync_available {
        ("Signed out".to_owned(), "Local and direct connections only")
    } else {
        (
            "This device".to_owned(),
            "Local and direct connections only",
        )
    };

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(10.0))
        .px(px(12.0))
        .py(px(10.0))
        .child(avatar)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(components::title(theme::size::NODE_TITLE + bump, header_title).truncate())
                .child(
                    components::metadata(theme::size::TRAY_LABEL + bump, header_subtitle)
                        .truncate(),
                ),
        );

    let host_label = display_server_host(&account.server_url);
    let mut coord_section = div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .px(px(12.0))
        .py(px(10.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .min_w_0()
                        .child(
                            components::text(
                                theme::size::CHROME_SMALL + bump,
                                theme::INK,
                                "Device sync",
                            )
                            .font_weight(FontWeight::MEDIUM),
                        )
                        .child(
                            components::mono(
                                theme::size::MONO_COUNTER + bump,
                                theme::MUTED,
                                host_label,
                            )
                            .truncate(),
                        ),
                )
                .child(
                    components::pill_chip(
                        if account.enabled { "Enabled" } else { "Off" },
                        account.enabled,
                    )
                    .id("account-popover-coord-toggle")
                    .debug_selector(|| "account-popover-coord-toggle".into())
                    .cursor_pointer()
                    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        s.coordination_account.enabled = !s.coordination_account.enabled;
                        if !s.coordination_account.enabled {
                            s.coordination_account.sync_error = None;
                        }
                        cx.notify();
                    })),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .px(px(8.0))
                .py(px(5.0))
                .rounded(px(radius::BTN))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::HAIRLINE)
                .child(components::icon(
                    "shield-check",
                    13.0,
                    AgentState::Running.color(),
                ))
                .child(components::text(
                    theme::size::TRAY_LABEL + bump,
                    theme::BODY,
                    "End-to-end encrypted",
                )),
        );

    if let Some(err) = account.sync_error.clone() {
        coord_section = coord_section.child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .px(px(8.0))
                .py(px(7.0))
                .rounded(px(radius::BTN))
                .bg(theme::STATUS_WARN)
                .border_1()
                .border_color(theme::RECONNECT.alpha(0.5))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .min_w_0()
                        .child(components::icon("info", 13.0, theme::RECONNECT))
                        .child(
                            components::text(theme::size::TRAY_LABEL + bump, theme::INK, err)
                                .truncate(),
                        ),
                )
                .child(
                    div().flex().flex_row().justify_end().child(
                        components::secondary_button("account-retry-sync", "Retry sync")
                            .h(px(24.0))
                            .px(px(8.0))
                            .border_color(theme::RECONNECT)
                            .text_color(theme::RECONNECT)
                            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                                cx.stop_propagation();
                                s.coordination_account.enabled = true;
                                s.coordination_account.sync_error = None;
                                s.push_info_toast(
                                    "Retrying coordination sync",
                                    Some(SharedString::from(display_server_host(
                                        &s.coordination_account.server_url,
                                    ))),
                                    cx,
                                );
                            })),
                    ),
                ),
        );
    }

    let envs = sorted_environments(session);
    let online_count = envs.iter().filter(|(_, e)| e.stale_since.is_none()).count();
    let total_envs = envs.len();
    let mut devices_section = div()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .px(px(12.0))
        .py(px(8.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .pb(px(2.0))
                .child(components::section_label("LINKED DEVICES"))
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::TERTIARY,
                    if total_envs == 0 {
                        "Local only".to_owned()
                    } else {
                        format!("{online_count}/{total_envs} online")
                    },
                )),
        );

    let local_id = session.snapshot.environment_id.as_str();
    for (env_id, env) in envs.iter().take(4) {
        let online = env.stale_since.is_none();
        let dot = if online {
            AgentState::Running.color()
        } else {
            theme::TERTIARY
        };
        let metric = if !online {
            "Offline".to_owned()
        } else if *env_id == local_id {
            "Local".to_owned()
        } else if let Some(ms) = env.latency_ms {
            format!("{ms}ms")
        } else {
            "Connected".to_owned()
        };
        devices_section = devices_section.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .h(px(22.0))
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(7.0))
                        .min_w_0()
                        .child(div().size(px(6.0)).rounded_full().flex_none().bg(dot))
                        .child(
                            components::text(
                                theme::size::CHROME_SMALL + bump,
                                if online { theme::BODY } else { theme::MUTED },
                                env.name.clone(),
                            )
                            .truncate(),
                        ),
                )
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::TERTIARY,
                    metric,
                )),
        );
    }
    if total_envs > 4 {
        devices_section = devices_section.child(components::text(
            theme::size::TRAY_LABEL + bump,
            theme::TERTIARY,
            format!("+{} more", total_envs - 4),
        ));
    }

    let now_unix_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let unified_rows = compact_unified_account_rows(&session.snapshot, now_unix_secs);
    let any_countdown = rows_have_active_countdown(&unified_rows);
    ensure_cooldown_ticker(any_countdown, cx);

    let mut unified_section = div()
        .flex()
        .flex_col()
        .gap(px(5.0))
        .px(px(12.0))
        .py(px(8.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .pb(px(2.0))
                .child(components::section_label("ACCOUNTS"))
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::TERTIARY,
                    session.account_sources().len().to_string(),
                )),
        );

    if unified_rows.is_empty() {
        unified_section = unified_section.child(components::metadata(
            theme::size::TRAY_LABEL + bump,
            "No accounts added yet",
        ));
    } else {
        for row in &unified_rows {
            let quota_5h = format_compact_quota(row.quota_5h.as_ref());
            let quota_7d = format_compact_quota(row.quota_7d.as_ref());
            let mut badges = div().flex().flex_row().items_center().gap(px(4.0));
            if row.in_cooldown {
                badges = badges.child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .h(px(18.0))
                        .px(px(6.0))
                        .rounded_full()
                        .bg(theme::STATUS_WARN)
                        .child(components::mono(
                            theme::size::TRAY_LABEL + bump,
                            theme::NEEDS_YOU_DOT,
                            row.cooldown_label
                                .clone()
                                .unwrap_or_else(|| "Cooldown".to_owned()),
                        )),
                );
            }
            if !row.enabled {
                badges = badges.child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .h(px(18.0))
                        .px(px(6.0))
                        .rounded_full()
                        .bg(theme::STATUS_RED)
                        .child(components::mono(
                            theme::size::TRAY_LABEL + bump,
                            theme::DANGER,
                            "Disabled",
                        )),
                );
            }
            unified_section = unified_section.child(
                div()
                    .id(SharedString::from(format!(
                        "popover-unified-source-{}",
                        row.source_id
                    )))
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .rounded(px(radius::BTN))
                    .bg(theme::PANEL)
                    .border_1()
                    .border_color(theme::HAIRLINE)
                    .px(px(8.0))
                    .py(px(6.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .min_w_0()
                                    .child(components::mono(
                                        theme::size::MONO_COUNTER + bump,
                                        theme::ACCENT,
                                        row.kind_label,
                                    ))
                                    .child(
                                        components::text(
                                            theme::size::TRAY_LABEL + bump,
                                            theme::INK,
                                            row.label.clone(),
                                        )
                                        .font_weight(FontWeight::MEDIUM)
                                        .truncate(),
                                    ),
                            )
                            .child(badges),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(components::mono(
                                theme::size::MONO_COUNTER + bump,
                                theme::TERTIARY,
                                quota_5h,
                            ))
                            .child(components::mono(
                                theme::size::MONO_COUNTER + bump,
                                theme::TERTIARY,
                                quota_7d,
                            )),
                    ),
            );
        }
    }

    let quick_links = div()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .p(px(6.0))
        .child(
            popover_action_row(
                "account-manage-unified-accounts",
                "sliders-horizontal",
                "Manage accounts",
                bump,
            )
            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                s.close_account_popover(cx);
                s.open_management(Some(ManagementView::Routing(RoutingTab::Pools)), cx);
            })),
        )
        .child(
            popover_action_row(
                "account-open-remote-settings",
                "settings",
                "Account settings",
                bump,
            )
            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                open_remote_account_settings(s, cx);
            })),
        )
        .child(
            popover_action_row(
                "account-manage-environments",
                "monitor",
                "Manage devices",
                bump,
            )
            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                s.close_account_popover(cx);
                s.open_management(Some(ManagementView::Environments(EnvTab::Machines)), cx);
            })),
        );

    let auth_footer = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_end()
        .px(px(12.0))
        .py(px(8.0))
        .child(if account.signed_in {
            components::secondary_button("account-sign-out", "Sign out")
                .h(px(26.0))
                .px(px(10.0))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    s.coordination_account.signed_in = false;
                    s.coordination_account.user_email = None;
                    s.coordination_account.user_initials = None;
                    s.coordination_account.sync_error = None;
                    s.push_info_toast("Signed out", Some("Switched to local-only mode".into()), cx);
                    s.close_account_popover(cx);
                }))
        } else {
            components::primary_button("account-sign-in", "Sign in")
                .debug_selector(|| "account-sign-in".into())
                .h(px(26.0))
                .px(px(12.0))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    open_remote_account_settings(s, cx);
                }))
        });

    let card_inner = components::l5_surface()
        .rounded(px(radius::CARD))
        .id("account-popover-card")
        .debug_selector(|| "account-popover-card".into())
        .w(px(width))
        .occlude()
        .flex()
        .flex_col()
        .overflow_hidden()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .child(header)
        .child(components::hairline_h())
        .when(sync_available, |card| {
            card.child(coord_section).child(components::hairline_h())
        })
        .child(unified_section)
        .child(components::hairline_h())
        .child(devices_section)
        .child(components::hairline_h())
        .child(quick_links)
        .when(sync_available, |card| {
            card.child(components::hairline_h()).child(auth_footer)
        });

    // Keep zero margin on direct anchored() child so GPUI measures bounds cleanly.
    let card_element = if cx.reduce_motion() {
        card_inner.into_any_element()
    } else {
        card_inner
            .with_animation(
                SharedString::from(format!("account-popover-anim-{open_gen}")),
                Animation::new(Duration::from_millis(120)).with_easing(ease_out_quint),
                |el, delta| el.opacity(0.2 + 0.8 * delta),
            )
            .into_any_element()
    };

    div()
        .absolute()
        .inset_0()
        .child(
            div()
                .id("account-popover-backdrop")
                .absolute()
                .inset_0()
                .occlude()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    s.close_account_popover(cx);
                })),
        )
        .child(
            deferred(
                anchored()
                    .anchor(Anchor::BottomLeft)
                    .position(point(px(anchor_x), px(anchor_y)))
                    .snap_to_window_with_margin(px(12.0))
                    .child(card_element),
            )
            .with_priority(10),
        )
        .into_any_element()
}

fn popover_action_row(
    id: &'static str,
    icon_name: &'static str,
    label: &'static str,
    bump: f32,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .h(px(32.0))
        .px(px(8.0))
        .rounded(px(radius::BTN))
        .cursor_pointer()
        .hover(|s| s.bg(theme::HIGHLIGHT))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(components::icon(icon_name, 14.0, theme::MUTED))
                .child(
                    components::text(theme::size::CHROME + bump, theme::BODY, label)
                        .font_weight(FontWeight::MEDIUM),
                ),
        )
        .child(components::icon("chevron-right", 12.0, theme::TERTIARY))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use super::*;

    fn source(id: &str, priority: u32, kind: v1::AccountSourceKind) -> v1::AccountSource {
        let local = kind == v1::AccountSourceKind::Local;
        v1::AccountSource {
            r#ref: Some(v1::Ref {
                kind: "account_sources".to_owned(),
                id: id.to_owned(),
                revision: 1,
                environment_id: String::new(),
            }),
            kind: Some(kind as i32),
            harness_key: "claude".to_owned(),
            label: format!("Source {id}"),
            priority,
            enabled: true,
            base_url: (!local).then(|| "https://proxy.example".to_owned()),
            secret_ref: (kind == v1::AccountSourceKind::Cliproxy)
                .then(|| format!("keychain:akort/account/claude/{id}/api-key")),
            upstream_identity: format!("up-{id}"),
            refresh_owner: Some(match kind {
                v1::AccountSourceKind::Local => v1::AccountRefreshOwner::LocalHarness,
                v1::AccountSourceKind::Cliproxy => v1::AccountRefreshOwner::Cliproxy,
                v1::AccountSourceKind::Custom => v1::AccountRefreshOwner::None,
            } as i32),
            home_path: local.then(|| format!("/var/lib/akort/accounts/claude/{id}")),
            generation: 1,
        }
    }

    #[test]
    fn compact_unified_accounts_cap_at_four_in_priority_order() {
        let sources: BTreeMap<String, v1::AccountSource> = [
            source("a", 2, v1::AccountSourceKind::Local),
            source("b", 0, v1::AccountSourceKind::Cliproxy),
            source("c", 1, v1::AccountSourceKind::Custom),
            source("d", 3, v1::AccountSourceKind::Local),
            source("e", 4, v1::AccountSourceKind::Custom),
        ]
        .into_iter()
        .map(|s| (s.r#ref.as_ref().unwrap().id.clone(), s))
        .collect();
        let snapshot = StoreSnapshot {
            account_sources: Arc::new(sources),
            ..Default::default()
        };
        let rows = compact_unified_account_rows(&snapshot, 1_000);
        assert_eq!(rows.len(), MAX_COMPACT_UNIFIED_ACCOUNTS);
        assert_eq!(
            rows.iter()
                .map(|r| r.source_id.as_str())
                .collect::<Vec<_>>(),
            ["b", "c", "a", "d"]
        );
    }

    #[test]
    fn compact_quota_formatting_is_honest_and_deterministic() {
        assert_eq!(format_compact_quota(None), "—");
        let model = QuotaBarModel {
            window_label: "5h",
            used_fraction: 0.42,
            pct_label: "42%".to_owned(),
            resets_label: "2h 00m".to_owned(),
        };
        assert_eq!(format_compact_quota(Some(&model)), "5h 42% · 2h 00m");
    }
}
