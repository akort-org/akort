//! Agents pinned to a provider's accounts and its context handoffs.

use super::*;

const COLLAPSED_PINS: usize = 4;

pub(super) fn render_pins(
    session: &DesktopSession,
    harness: &str,
    accounts: &[&v1::Account],
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let sub_tab = ui_state().lock().pools_sub_tab;
    let account_labels: HashMap<&str, &v1::Account> = accounts
        .iter()
        .map(|a| {
            let id = a.r#ref.as_ref().map_or(a.label.as_str(), |r| r.id.as_str());
            (id, *a)
        })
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
            components::segment(
                SharedString::from(format!("pools-subtab-{target:?}")),
                label,
                sub_tab == target,
            )
            .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                ui_state().lock().pools_sub_tab = target;
                cx.notify();
            }))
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
    col().gap(px(12.0)).pt(px(8.0)).child(tabs).child(body)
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
    row()
        .id(SharedString::from(id))
        .gap(px(12.0))
        .min_h(px(44.0))
        .px(px(16.0))
        .py(px(8.0))
}

fn render_pin_rows(
    session: &DesktopSession,
    live_pins: &[&v1::Pin],
    accounts: &HashMap<&str, &v1::Account>,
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
        let account = accounts.get(pin.account_key.as_str());
        let label = account.map_or(pin.account_key.as_str(), |a| a.label.as_str());
        let mut meta = if handed_off {
            format!("Moved to {label}")
        } else {
            label.to_owned()
        };
        if let Some(rate) = account.and_then(|a| a.cache_rate) {
            meta = format!("{meta}, {}% cached", (rate * 100.0).round() as u32);
        }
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
                components::secondary_button(
                    SharedString::from(format!("pin-switch-back-{}", pin.agent_id)),
                    "Switch back",
                )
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
                .px(px(6.0))
                .py(px(6.0))
                .child(
                    components::ghost_button(
                        "pools-toggle-all-pins",
                        if show_all {
                            "Show fewer".to_owned()
                        } else {
                            format!("Show all {} agents", live_pins.len())
                        },
                    )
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
