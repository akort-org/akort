//! Agents pinned to a provider's accounts and its context handoffs.

use super::pools::PoolAccount;
use super::provider::{AGENTS, HANDOFFS, named};
use super::*;
use crate::views::settings::parts::anchor_target;

const COLLAPSED_PINS: usize = 3;

pub(super) fn render_pins(
    session: &DesktopSession,
    harness: &str,
    accounts: &[PoolAccount<'_>],
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let sub_tab = ui_state().lock().pools_sub_tab;
    let account_labels: HashMap<&str, &str> = accounts
        .iter()
        .map(|a| (a.row.id.as_str(), a.row.label.as_str()))
        .collect();
    let mut live_pins: Vec<&v1::Pin> = session
        .snapshot
        .pins
        .values()
        .filter(|pin| account_labels.contains_key(pin.account_key.as_str()))
        .collect();
    live_pins.sort_by(|a, b| {
        let rank = |id: &str| match id {
            AGENT_MAP_VIEW => 0,
            AGENT_EVENTS => 1,
            other if !other.starts_with("agent-w") => 2,
            _ => 3,
        };
        rank(&a.agent_id)
            .cmp(&rank(&b.agent_id))
            .then_with(|| a.agent_id.cmp(&b.agent_id))
    });
    let history = build_route_history_rows(&session.snapshot, Some(harness));

    let tabs = row().child(components::segmented(
        [
            (
                PoolsSubTab::PinnedSubagents,
                format!("Agents {}", live_pins.len()),
            ),
            (
                PoolsSubTab::HandoffLog,
                format!("Handoffs {}", history.len()),
            ),
        ]
        .into_iter()
        .map(|(target, label)| {
            let id = match target {
                PoolsSubTab::PinnedSubagents => "provider-tab-agents",
                PoolsSubTab::HandoffLog => "provider-tab-handoffs",
            };
            named(id, |id| components::segment(id, label, sub_tab == target)).on_click(cx.listener(
                move |_s, _: &ClickEvent, _, cx| {
                    ui_state().lock().pools_sub_tab = target;
                    cx.notify();
                },
            ))
        }),
    ));
    let body = match sub_tab {
        PoolsSubTab::PinnedSubagents => {
            render_pin_rows(session, &live_pins, &account_labels, bump, cx)
        }
        PoolsSubTab::HandoffLog if history.is_empty() => {
            components::card().child(components::empty_state(
                "arrow-left-right",
                "No handoffs yet",
                "When an agent moves to another account, it shows up here.",
            ))
        }
        PoolsSubTab::HandoffLog => rows_card(
            history
                .iter()
                .enumerate()
                .map(|(idx, entry)| render_history_row(entry, idx, bump, cx).into_any_element())
                .collect::<Vec<_>>(),
        ),
    };
    let anchor = match sub_tab {
        PoolsSubTab::PinnedSubagents => AGENTS,
        PoolsSubTab::HandoffLog => HANDOFFS,
    };
    let body = anchor_target(session, &anchor, body, cx);
    col().gap(px(12.0)).child(tabs).child(body)
}

/// Opens the agent inline, or reveals it in the tree when it has no conversation to show.
fn open_agent(s: &mut DesktopSession, agent_id: &str, cx: &mut Context<DesktopSession>) {
    if !s.open_agent_inline_by_id(agent_id, cx) {
        s.selected_agent_id = Some(agent_id.to_owned());
        s.active_management = None;
        s.set_tab(PanelTab::Tree, cx);
    }
}

fn agent_row(id: String) -> gpui::Stateful<Div> {
    named(id, |id| row().id(id))
        .gap(px(12.0))
        .min_h(px(40.0))
        .px(px(16.0))
        .py(px(6.0))
}

fn render_pin_rows(
    session: &DesktopSession,
    live_pins: &[&v1::Pin],
    accounts: &HashMap<&str, &str>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    if live_pins.is_empty() {
        return components::card().child(components::empty_state(
            "pin",
            "No agents on these accounts",
            "Agents appear here while they run on one of the accounts above.",
        ));
    }
    let show_all = ui_state().lock().pools_show_all_pins;
    let visible = if show_all {
        live_pins.len()
    } else {
        COLLAPSED_PINS
    };
    let mut rows: Vec<AnyElement> = Vec::new();
    for pin in live_pins.iter().take(visible) {
        let snapshot = &session.snapshot;
        let handed_off = snapshot.agent_route_state(&pin.agent_id).can_failback;
        let name = snapshot
            .agents
            .get(&pin.agent_id)
            .map_or_else(|| pin.agent_id.clone(), |a| a.title.clone());
        let key = pin.account_key.as_str();
        let label = accounts.get(key).copied().unwrap_or(key);
        let meta = if handed_off {
            format!("Moved to {label}")
        } else {
            label.to_owned()
        };
        let target_id = pin.agent_id.clone();
        let mut item = agent_row(format!("pinned-row-{}", pin.agent_id))
            .cursor_pointer()
            .hover(|s| s.bg(theme::RAISED))
            .child(
                components::title(theme::size::NODE_TITLE + bump, name)
                    .flex_1()
                    .min_w_0()
                    .truncate(),
            )
            .child(components::metadata(theme::size::CHROME_SMALL + bump, meta).flex_none());
        if handed_off {
            let agent_id = pin.agent_id.clone();
            item = item.child(
                named(format!("pin-switch-back-{}", pin.agent_id), |id| {
                    components::secondary_button(id, "Switch back")
                })
                .flex_none()
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    s.failback_agent(&agent_id, cx);
                })),
            );
        }
        rows.push(
            item.child(components::icon("chevron-right", 13.0, theme::TERTIARY))
                .on_click(
                    cx.listener(move |s, _: &ClickEvent, _, cx| open_agent(s, &target_id, cx)),
                )
                .into_any_element(),
        );
    }
    if live_pins.len() > COLLAPSED_PINS {
        rows.push(
            row()
                .px(px(5.0))
                .py(px(4.0))
                .child(
                    named("pools-toggle-all-pins", |id| {
                        let label = if show_all {
                            "Show fewer".to_owned()
                        } else {
                            format!("Show all {} agents", live_pins.len())
                        };
                        components::ghost_button(id, label)
                    })
                    .on_click(cx.listener(|_s, _: &ClickEvent, _, cx| {
                        let mut st = ui_state().lock();
                        st.pools_show_all_pins = !st.pools_show_all_pins;
                        cx.notify();
                    })),
                )
                .into_any_element(),
        );
    }
    rows_card(rows)
}

/// Splits a history summary into its sentence and a readable reason.
fn history_copy(entry: &RouteHistoryRow) -> (String, String) {
    let sentence = entry
        .summary
        .strip_suffix(&format!(" ({})", entry.badge))
        .unwrap_or(&entry.summary)
        .to_owned();
    let words = match entry.badge.as_str() {
        "five_hour_cap" => "5-hour limit reached".to_owned(),
        other => other.replace('_', " ").to_lowercase(),
    };
    let mut chars = words.chars();
    let reason = chars
        .next()
        .map_or_else(String::new, |c| c.to_uppercase().chain(chars).collect());
    (sentence, reason)
}

fn render_history_row(
    entry: &RouteHistoryRow,
    idx: usize,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<Div> {
    let (sentence, reason) = history_copy(entry);
    let item = agent_row(format!("pools-handoff-{}-{idx}", entry.event_id))
        .child(
            components::title(theme::size::NODE_TITLE + bump, sentence)
                .flex_1()
                .min_w_0()
                .truncate(),
        )
        .child(
            components::metadata(
                theme::size::CHROME_SMALL + bump,
                format!("{reason}, {}", entry.timestamp_label),
            )
            .flex_none(),
        );
    if entry.agent_id.is_empty() {
        return item;
    }
    let target = entry.agent_id.clone();
    item.cursor_pointer()
        .hover(|s| s.bg(theme::RAISED))
        .tooltip(components::text_tooltip(format!(
            "Open {}",
            entry.agent_label
        )))
        .child(components::icon("chevron-right", 13.0, theme::TERTIARY))
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| open_agent(s, &target, cx)))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteHistoryRow {
    pub event_id: String,
    pub agent_id: String,
    pub agent_label: String,
    pub kind_label: &'static str,
    pub timestamp_label: String,
    pub summary: String,
    pub badge: String,
}

pub fn build_route_history_rows(
    snapshot: &StoreSnapshot,
    harness_filter: Option<&str>,
) -> Vec<RouteHistoryRow> {
    let mut events: Vec<&v1::RouteEvent> = snapshot
        .route_events
        .values()
        .filter(|ev| match harness_filter {
            None => true,
            Some(harness) => {
                ev.from_route
                    .as_ref()
                    .is_some_and(|r| r.harness_key == harness)
                    || ev
                        .to_route
                        .as_ref()
                        .is_some_and(|r| r.harness_key == harness)
                    || snapshot
                        .accounts
                        .get(&ev.from_account_key)
                        .is_some_and(|a| a.harness_key == harness)
                    || snapshot
                        .accounts
                        .get(&ev.to_account_key)
                        .is_some_and(|a| a.harness_key == harness)
            }
        })
        .collect();
    events.sort_by(|a, b| {
        let ts_a = a
            .occurred_at
            .as_ref()
            .map_or((0i64, 0i32), |t| (t.seconds, t.nanos));
        let ts_b = b
            .occurred_at
            .as_ref()
            .map_or((0i64, 0i32), |t| (t.seconds, t.nanos));
        let id_a = a.r#ref.as_ref().map_or("", |r| r.id.as_str());
        let id_b = b.r#ref.as_ref().map_or("", |r| r.id.as_str());
        ts_b.cmp(&ts_a).then_with(|| id_b.cmp(id_a))
    });
    events
        .into_iter()
        .map(|ev| {
            let event_id = ev.r#ref.as_ref().map(|r| r.id.clone()).unwrap_or_default();
            let agent_label = snapshot
                .agents
                .get(&ev.agent_id)
                .map(|a| a.title.clone())
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| ev.agent_id.clone());
            let kind = ev
                .kind
                .and_then(|raw| v1::RouteEventKind::try_from(raw).ok());
            let kind_label = match kind {
                Some(v1::RouteEventKind::Rollover) => "CONTEXT HANDOFF",
                Some(v1::RouteEventKind::Failback) => "SWITCH BACK",
                Some(v1::RouteEventKind::ManualSwitch) => "MANUAL SWITCH",
                Some(v1::RouteEventKind::Pinned) => "PINNED",
                Some(v1::RouteEventKind::Stopped) => "STOPPED",
                Some(v1::RouteEventKind::Released) => "RELEASED",
                None => "ROUTE EVENT",
            };
            let timestamp_label = ev
                .occurred_at
                .as_ref()
                .and_then(|ts| DateTime::from_timestamp(ts.seconds, ts.nanos.max(0) as u32))
                .map(|dt| dt.format("%H:%M UTC").to_string())
                .unwrap_or_else(|| "—".to_owned());
            let from_label = if ev.from_account_key.is_empty() {
                String::new()
            } else {
                snapshot
                    .accounts
                    .get(&ev.from_account_key)
                    .map_or_else(|| ev.from_account_key.clone(), |a| a.label.clone())
            };
            let to_label = if ev.to_account_key.is_empty() {
                String::new()
            } else {
                snapshot
                    .accounts
                    .get(&ev.to_account_key)
                    .map_or_else(|| ev.to_account_key.clone(), |a| a.label.clone())
            };
            let mut summary = match (from_label.is_empty(), to_label.is_empty()) {
                (false, false) => format!("{agent_label}: {from_label} → {to_label}"),
                (true, false) => format!("{agent_label} → {to_label}"),
                (false, true) => format!("{agent_label} left {from_label}"),
                (true, true) => agent_label.clone(),
            };
            let reason = ev.reason_code.trim();
            if !reason.is_empty() {
                summary.push_str(&format!(" ({reason})"));
            }
            let badge = if !reason.is_empty() {
                reason.to_owned()
            } else {
                kind_label.to_owned()
            };
            RouteHistoryRow {
                event_id,
                agent_id: ev.agent_id.clone(),
                agent_label,
                kind_label,
                timestamp_label,
                summary,
                badge,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_copy_drops_raw_reason_codes() {
        let entry = RouteHistoryRow {
            event_id: "e".to_owned(),
            agent_id: "a".to_owned(),
            agent_label: "Map view".to_owned(),
            kind_label: "CONTEXT HANDOFF",
            timestamp_label: "10:42 UTC".to_owned(),
            summary: "Map view: Studio → North (five_hour_cap)".to_owned(),
            badge: "five_hour_cap".to_owned(),
        };
        assert_eq!(
            history_copy(&entry),
            (
                "Map view: Studio → North".to_owned(),
                "5-hour limit reached".to_owned()
            )
        );
        let plain = RouteHistoryRow {
            summary: "Map view → North".to_owned(),
            badge: "SWITCH BACK".to_owned(),
            ..entry
        };
        assert_eq!(history_copy(&plain).1, "Switch back");
    }
}
