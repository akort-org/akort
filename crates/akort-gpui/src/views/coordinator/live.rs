//! Conversation rows built only from the snapshot: transcript, workers, batches and handoffs.

use gpui::list;

use super::live_index::{LiveRow, ShownRows};
use super::live_scroll::{LiveConversations, LiveView};
use super::phase::{conversation_phase, render_phase_placeholder};
use super::transcript_row::{CitationJump, ThreadScope, render_transcript_row};
use super::*;

/// Progress of a batch; a batch may finish before every member does.
fn batch_status(wave: &v1::Wave) -> Option<String> {
    let (done, required) = (wave.finished_count, wave.required_count);
    if required == 0 {
        None
    } else if wave.wake_receipt.is_some() && done < required {
        Some(format!("{done}/{required} leads done"))
    } else {
        Some(batch_progress_label(done, required))
    }
}

fn render_hidden_workers(
    batch: Option<&str>,
    hidden: usize,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    components::ghost_button(
        SharedString::from(format!(
            "conversation-more-workers-{}",
            batch.unwrap_or_default()
        )),
        format!("{hidden} more in the tree"),
    )
    .h(px(28.0))
    .px(px(8.0))
    .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.set_tab(PanelTab::Tree, cx)))
    .into_any_element()
}

fn row_box(selector: String, row: AnyElement) -> AnyElement {
    div()
        .w_full()
        .min_w_0()
        .debug_selector(|| selector)
        .child(row)
        .into_any_element()
}

/// `None` when the row has nothing to show.
fn render_row(
    scope: ThreadScope<'_>,
    row: &LiveRow,
    position: usize,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let ThreadScope { session, bump, .. } = scope;
    let snapshot = &session.snapshot;
    match row {
        LiveRow::Batch(wave_id) => {
            let wave = snapshot.waves.get(wave_id)?;
            Some(row_box(
                format!("conversation-batch-{wave_id}"),
                render_batch_divider(
                    format!("Batch {}", wave.generation),
                    batch_status(wave),
                    bump,
                ),
            ))
        }
        LiveRow::Worker {
            agent_id,
            notice_key,
        } => {
            let notice = notice_key
                .as_ref()
                .and_then(|key| snapshot.transcript.get(key))
                .and_then(|item| match &item.body {
                    Some(v1::transcript_item::Body::Spawn(notice)) => Some(notice),
                    _ => None,
                });
            Some(message::inset(render_spawn_card(
                session, agent_id, notice, bump, cx,
            )))
        }
        LiveRow::OlderNotLoaded => Some(agent_chat::older_notice::render_older_notice(bump)),
        LiveRow::MoreWorkers { batch, hidden } => Some(message::inset(render_hidden_workers(
            batch.as_deref(),
            *hidden,
            bump,
            cx,
        ))),
        LiveRow::Outgoing(request_id) => Some(agent_chat::outgoing_row::render_outgoing_row(
            session,
            session.outgoing(request_id)?,
            TurnScope {
                target: None,
                agent: None,
                thread_id: scope.thread_id,
                window_id: session.main_window_id,
                view: None,
            },
            bump,
            cx,
        )),
        LiveRow::Entry(entry) => {
            let (key, el) = match entry {
                CoordinatorTimelineEntry::Transcript { key } => (
                    key,
                    render_transcript_row(
                        scope,
                        key,
                        position,
                        None,
                        &mut CitationJump::default(),
                        cx,
                    ),
                ),
                CoordinatorTimelineEntry::FallbackHandoff { key, .. } => {
                    (key, render_fallback_handoff(session, entry, bump, cx))
                }
            };
            Some(row_box(format!("conversation-row-{key}"), el?))
        }
    }
}

/// The conversation as a virtualised list, or the placeholder that replaces it when it has no rows.
pub(super) fn render_live_conversation(
    scope: ThreadScope<'_>,
    item_keys: &[String],
    filter: JumpFilter,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let ThreadScope {
        session,
        root_id,
        thread_id,
        bump,
    } = scope;
    let snapshot = &session.snapshot;
    let outgoing: Vec<LiveRow> = if filter == JumpFilter::Errors {
        Vec::new()
    } else {
        let messages = session.outgoing_in(thread_id);
        messages
            .map(|message| LiveRow::Outgoing(message.request_id.clone()))
            .collect()
    };
    let has_rows = !item_keys.is_empty() || !outgoing.is_empty();
    let phase = conversation_phase(session, thread_id, has_rows);
    if let Some(placeholder) = render_phase_placeholder(phase) {
        return placeholder;
    }
    let conversations = cx.default_global::<LiveConversations>();
    let indexed = conversations
        .index
        .rows(snapshot, root_id, thread_id, item_keys, filter);
    if filter == JumpFilter::Errors && indexed.is_empty() {
        return components::empty_state("info", "Nothing went wrong", NO_ERRORS_COPY)
            .debug_selector(|| "conversation-no-errors".to_owned())
            .into_any_element();
    }
    let rows = ShownRows { indexed, outgoing };
    let LiveView {
        list: list_state,
        unread,
        at_tail,
    } = conversations.sync(thread_id, &rows, item_keys.len(), bump);

    if filter != JumpFilter::Errors {
        let mut jump = CitationJump::take(thread_id, cx);
        if let Some(position) = jump.resolve_in(&rows.indexed, snapshot) {
            list_state.scroll_to(gpui::ListOffset {
                item_ix: position,
                offset_in_item: px(0.0),
            });
        }
        jump.finish(thread_id, cx);
    }

    let row_root = root_id.to_owned();
    let row_thread = thread_id.to_owned();
    let render_item = cx.processor(move |session, position: usize, _, cx| {
        let Some(row) = rows.get(position) else {
            return div().into_any_element();
        };
        #[cfg(test)]
        {
            cx.default_global::<LiveConversations>().rows_built += 1;
            crate::views::scale_counters::built(crate::views::scale_counters::Surface::Coordinator);
        }
        let scope = ThreadScope {
            session,
            root_id: &row_root,
            thread_id: &row_thread,
            bump,
        };
        let previous = position.checked_sub(1).and_then(|ix| rows.get(ix));
        match render_row(scope, row, position, cx) {
            Some(el) => div()
                .w_full()
                .min_w_0()
                .pt(px(row.gap_after(previous)))
                .child(el)
                .into_any_element(),
            None => div().into_any_element(),
        }
    });
    let pill = (!at_tail).then(|| {
        let jump_list = list_state.clone();
        agent_chat::render_new_messages_pill(
            &format!("coordinator:{thread_id}"),
            unread,
            bump,
            move |_| jump_list.set_follow_mode(gpui::FollowMode::Tail),
            cx,
        )
    });
    div()
        .size_full()
        .debug_selector(|| "coordinator-thread".to_owned())
        .child(
            list(list_state, render_item)
                .size_full()
                .px(px(READING_PAD))
                .pt(px(COLUMN_PAD_TOP))
                .pb(px(COLUMN_PAD_BOTTOM)),
        )
        .children(pill)
        .into_any_element()
}

#[cfg(test)]
#[path = "live_tests.rs"]
mod tests;
