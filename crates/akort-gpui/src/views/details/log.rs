//! Read-only activity log.

use super::*;

#[derive(Clone)]
pub(super) struct LogEntry {
    pub(super) prefix: String,
    pub(super) text: String,
    pub(super) color: theme::Token,
}

pub(super) fn format_log_timestamp(item: &v1::TranscriptItem) -> String {
    if let Some(ts) = item.occurred_at.as_ref()
        && ts.seconds >= 0
    {
        let secs = ts.seconds % 86_400;
        let hours = secs / 3_600;
        let minutes = (secs % 3_600) / 60;
        let seconds = secs % 60;
        return format!("{hours:02}:{minutes:02}:{seconds:02}");
    }
    format!("#{:03}", item.ordinal)
}

pub(super) fn format_transcript_log_entry(item: &v1::TranscriptItem) -> Option<LogEntry> {
    let prefix = format_log_timestamp(item);
    match item.body.as_ref()? {
        v1::transcript_item::Body::Tool(tool) => {
            let outcome = tool
                .outcome
                .and_then(|code| v1::ToolOutcome::try_from(code).ok());
            let (tag, color) = match outcome {
                Some(v1::ToolOutcome::Succeeded) => ("ok", AgentState::Running.color()),
                Some(v1::ToolOutcome::Failed) => ("err", AgentState::Failed.color()),
                Some(v1::ToolOutcome::Ambiguous) => ("warn", AgentState::NeedsYou.color()),
                Some(v1::ToolOutcome::Pending) | None => ("run", theme::INK),
            };
            let detail = if tool.summary.is_empty() {
                tool.tool_key.clone()
            } else {
                format!("{}: {}", tool.tool_key, tool.summary)
            };
            Some(LogEntry {
                prefix,
                text: format!("[tool/{tag}] {detail}"),
                color,
            })
        }
        v1::transcript_item::Body::Text(seg) => {
            let trimmed = seg.text.trim();
            if trimmed.is_empty() {
                return None;
            }
            let text = if seg.author_id.is_empty() {
                trimmed.to_owned()
            } else {
                format!("[{}] {trimmed}", seg.author_id)
            };
            Some(LogEntry {
                prefix,
                text,
                color: theme::BODY,
            })
        }
        v1::transcript_item::Body::Spawn(spawn) => Some(LogEntry {
            prefix,
            text: format!(
                "[spawn] {} ({}) · {}",
                spawn.title, spawn.role_key, spawn.child_agent_id
            ),
            color: theme::ACCENT,
        }),
        v1::transcript_item::Body::Approval(approval) => Some(LogEntry {
            prefix,
            text: format!("[approval] {}", approval.summary),
            color: AgentState::NeedsYou.color(),
        }),
        v1::transcript_item::Body::Marker(marker) => Some(LogEntry {
            prefix,
            text: format!("[marker] {}", marker.label),
            color: theme::MUTED,
        }),
        v1::transcript_item::Body::Evidence(ev) => Some(LogEntry {
            prefix,
            text: format!("[evidence] {}", ev.id),
            color: theme::MUTED,
        }),
        v1::transcript_item::Body::Handoff(notice) => Some(LogEntry {
            prefix,
            text: format!(
                "[context handoff] {} -> {}",
                notice
                    .from_route
                    .as_ref()
                    .map(|r| r.model_key.as_str())
                    .unwrap_or("unknown"),
                notice
                    .to_route
                    .as_ref()
                    .map(|r| r.model_key.as_str())
                    .unwrap_or("unknown"),
            ),
            color: theme::MUTED,
        }),
    }
}

pub(super) fn filter_log_entries(entries: Vec<LogEntry>, query: &str) -> Vec<LogEntry> {
    let needle = query.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return entries;
    }
    entries
        .into_iter()
        .filter(|e| {
            e.text.to_ascii_lowercase().contains(&needle)
                || e.prefix.to_ascii_lowercase().contains(&needle)
        })
        .collect()
}

pub(super) fn sync_log_list_state(
    ui: &mut DetailsUiState,
    stream_key: String,
    count: usize,
    follow: bool,
) -> ListState {
    let mode = if follow {
        FollowMode::Tail
    } else {
        FollowMode::Normal
    };
    let state = ui.log_list_state.get_or_insert_with(|| {
        let s = ListState::new(count, ListAlignment::Top, px(240.0));
        s.set_follow_mode(mode);
        s
    });
    state.set_follow_mode(mode);

    if ui.log_list_stream_key != stream_key {
        state.reset(count);
        if follow && count > 0 {
            state.scroll_to_end();
        }
        ui.log_list_stream_key = stream_key;
        ui.log_list_count = count;
    } else if ui.log_list_count != count {
        if count > ui.log_list_count {
            state.splice(
                ui.log_list_count..ui.log_list_count,
                count - ui.log_list_count,
            );
        } else {
            state.reset(count);
        }
        ui.log_list_count = count;
    }
    state.clone()
}

pub(super) fn render_log(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let (find_open, follow) = cx
        .try_global::<DetailsUiState>()
        .map(|s| (s.log_find_open, s.log_follow))
        .unwrap_or((false, true));
    let find_input = ensure_log_find_input(cx);
    let find_query = if find_open {
        find_input.read(cx).text().to_owned()
    } else {
        String::new()
    };

    let store_snap = session.store.snapshot();
    let target_id = session.composer_target_agent_id();
    let target = target_id
        .as_deref()
        .and_then(|id| session.resolve_agent_target(id));
    let agent = target_id.as_deref().and_then(|id| {
        session
            .snapshot
            .agents
            .get(id)
            .or_else(|| store_snap.agents.get(id))
    });

    let agent_title = agent
        .map(|a| a.title.clone())
        .or_else(|| target_id.clone())
        .unwrap_or_else(|| "No agent selected".to_owned());
    let thread_id = target
        .as_ref()
        .map(|t| t.thread_id.clone())
        .or_else(|| agent.map(|a| a.thread_id.clone()));

    let mut raw_items: Vec<&v1::TranscriptItem> = match thread_id.as_deref() {
        Some(tid) => {
            let from_session: Vec<&v1::TranscriptItem> = session
                .snapshot
                .transcript
                .values()
                .filter(|item| item.thread_id == tid)
                .collect();
            if from_session.is_empty() {
                store_snap
                    .transcript
                    .values()
                    .filter(|item| item.thread_id == tid)
                    .collect()
            } else {
                from_session
            }
        }
        None => Vec::new(),
    };
    raw_items.sort_by(|a, b| {
        a.ordinal
            .cmp(&b.ordinal)
            .then_with(|| a.turn_id.cmp(&b.turn_id))
    });

    let all_entries: Vec<LogEntry> = raw_items
        .into_iter()
        .filter_map(format_transcript_log_entry)
        .collect();
    let total_count = all_entries.len();
    let entries = Arc::new(filter_log_entries(all_entries, &find_query));
    let matched_count = entries.len();

    let subtitle = if find_query.trim().is_empty() {
        format!("{total_count} entries")
    } else {
        format!("{matched_count} of {total_count} entries")
    };
    let stop_target = target.clone();

    let title_row = components::text(theme::size::CHROME_SMALL + bump, theme::MUTED, subtitle)
        .min_w_0()
        .truncate();

    let find_input_for_toggle = find_input.clone();
    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(title_row)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(
                    components::secondary_button("log-find", "Find")
                        .border_color(if find_open {
                            theme::PRIMARY
                        } else {
                            theme::CARD_EDGE
                        })
                        .on_click(cx.listener(move |_, _: &ClickEvent, window, cx| {
                            let ui = cx.default_global::<DetailsUiState>();
                            ui.log_find_open = !ui.log_find_open;
                            if ui.log_find_open {
                                find_input_for_toggle.update(cx, |i, cx| i.focus(window, cx));
                            }
                            cx.notify();
                        })),
                )
                .child(
                    components::pill_chip("Follow output", follow)
                        .id("log-follow")
                        .cursor_pointer()
                        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                            let ui = cx.default_global::<DetailsUiState>();
                            ui.log_follow = !ui.log_follow;
                            if let Some(state) = ui.log_list_state.as_ref() {
                                state.set_follow_mode(if ui.log_follow {
                                    FollowMode::Tail
                                } else {
                                    FollowMode::Normal
                                });
                                if ui.log_follow && ui.log_list_count > 0 {
                                    state.scroll_to_end();
                                }
                            }
                            cx.notify();
                        })),
                )
                .child(
                    components::danger_button("log-kill-command", "Stop agent").on_click(
                        cx.listener(move |s, _: &ClickEvent, _, cx| {
                            if let Some(target) = stop_target.clone() {
                                s.stop_thread(&target, false, cx);
                            } else {
                                set_error(s, "No agent selected to stop", cx);
                            }
                        }),
                    ),
                ),
        );

    let mut container = div()
        .flex_1()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .p(px(20.0))
        .overflow_hidden()
        .child(header);

    if find_open {
        let count_copy = if find_query.trim().is_empty() {
            format!("{total_count} entries")
        } else {
            format!("{matched_count} / {total_count} matches")
        };
        let mut find_right =
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::TERTIARY,
                    count_copy,
                ));
        if !find_query.is_empty() {
            let input_to_clear = find_input.clone();
            find_right = find_right.child(
                div()
                    .id("details-log-find-clear")
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(20.0))
                    .rounded(px(theme::radius::CHIP))
                    .hover(|s| s.bg(theme::RAISED))
                    .cursor_pointer()
                    .tooltip(components::text_tooltip("Clear filter"))
                    .child(components::icon("x", 12.0, theme::MUTED))
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        input_to_clear.update(cx, |i, cx| i.clear(cx));
                        cx.notify();
                    })),
            );
        }
        container = container.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .min_h(px(32.0))
                .px(px(10.0))
                .py(px(4.0))
                .rounded(px(theme::radius::INPUT))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(components::icon("search", 12.0, theme::MUTED))
                        .child(div().flex_1().min_w_0().child(find_input.clone())),
                )
                .child(find_right),
        );
    }

    let log_surface = if entries.is_empty() {
        let empty_copy = if !find_query.trim().is_empty() {
            format!("No log entries matching \"{}\".", find_query.trim())
        } else if target_id.is_some() {
            format!("No transcript or tool activity recorded yet for {agent_title}.")
        } else {
            "Select an agent to inspect its live activity log.".to_owned()
        };
        div()
            .id("details-log-output")
            .flex_1()
            .flex()
            .flex_col()
            .rounded(px(theme::radius::CARD))
            .bg(theme::PANEL)
            .border_1()
            .border_color(theme::CARD_EDGE)
            .child(components::empty_state(
                "logs",
                "Nothing logged",
                empty_copy,
            ))
            .into_any_element()
    } else {
        let stream_key = format!(
            "{}::{}",
            thread_id.as_deref().unwrap_or(""),
            find_query.trim().to_ascii_lowercase()
        );
        let list_state = sync_log_list_state(
            cx.default_global::<DetailsUiState>(),
            stream_key,
            entries.len(),
            follow,
        );
        let entries_for_list = entries.clone();
        div()
            .id("details-log-output")
            .flex_1()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .p(px(12.0))
            .rounded(px(theme::radius::CARD))
            .bg(theme::PANEL)
            .border_1()
            .border_color(theme::CARD_EDGE)
            .overflow_hidden()
            .child(
                list(list_state, move |ix, _window, _cx| {
                    let Some(entry) = entries_for_list.get(ix) else {
                        return div().into_any_element();
                    };
                    div()
                        .flex()
                        .flex_row()
                        .items_start()
                        .gap(px(10.0))
                        .pb(px(4.0))
                        .font_family(theme::FONT_MONO)
                        .text_size(theme::type_px(theme::size::MONO_LOG, bump))
                        .line_height(px(theme::size::MONO_LOG_LINE + bump))
                        .child(
                            div()
                                .flex_none()
                                .text_color(theme::TERTIARY)
                                .child(entry.prefix.clone()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_color(entry.color)
                                .child(entry.text.clone()),
                        )
                        .into_any_element()
                })
                .size_full(),
            )
            .into_any_element()
    };

    container
        .child(log_surface)
        .child(components::text(
            theme::size::TRAY_LABEL + bump,
            theme::TERTIARY,
            "Read-only. Closing the log does not stop the agent.",
        ))
        .into_any_element()
}
