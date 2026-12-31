//! Conversation rows built only from the snapshot: transcript, workers, batches and handoffs.

use gpui::{Edges, WindowId};

use super::phase::{
    ConversationPhase, conversation_phase, render_outdated_marker, render_phase_placeholder,
    render_updating_marker,
};
use super::timeline::UnrecordedSwitch;
use super::transcript_row::{ThreadScope, render_transcript_row};
use super::*;
use crate::chat_view::registry::{self, Surface};
use crate::chat_view::{
    ChatModel, ChatRows, ChatStyle, ChatView, CoordinatorModel, RowId, RowScope, follow_citation,
    load_ahead, render_search,
};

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

/// Cards sit closer to each other and to the row they follow than two turns do.
pub(super) fn row_gap(rows: &ChatRows, position: usize, _: ChatStyle) -> f32 {
    if rows.goes_on_from_above(position) {
        return 0.0;
    }
    let is_worker = |position: usize| {
        let row = rows.row(position);
        row.is_some_and(|row| matches!(row.id, RowId::Worker(_) | RowId::MoreWorkers(_)))
    };
    match position.checked_sub(1) {
        None => 0.0,
        Some(previous) if is_worker(position) && is_worker(previous) => GROUP_GAP,
        Some(_) if is_worker(position) => CARDS_AFTER_TURN,
        Some(_) => TURN_GAP,
    }
}

/// What the conversation of `thread_id` is drawn from.
fn chat_model(
    snapshot: &StoreSnapshot,
    root_id: &str,
    thread_id: &str,
    filter: JumpFilter,
    switch: Option<&UnrecordedSwitch>,
    outgoing: Vec<SharedString>,
    bump: f32,
) -> ChatModel {
    let style = ChatStyle {
        bump,
        compact: false,
        padding: Edges {
            top: px(COLUMN_PAD_TOP),
            right: px(READING_PAD),
            bottom: px(COLUMN_PAD_BOTTOM),
            left: px(READING_PAD),
        },
    };
    let mut model = ChatModel::of(snapshot, thread_id, style);
    model.outgoing = outgoing;
    model.coordinator = Some(CoordinatorModel {
        root_id: root_id.to_owned().into(),
        filter,
        agents: Arc::clone(&snapshot.agents),
        waves: Arc::clone(&snapshot.waves),
        route_switch: switch.map(|switch| switch.row.clone()),
    });
    model
}

/// `None` when the row has nothing to show.
fn render_row(
    scope: ThreadScope<'_>,
    view: &Entity<ChatView>,
    switch: Option<&UnrecordedSwitch>,
    row: &RowScope,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let ThreadScope { session, bump, .. } = scope;
    let item = row
        .row
        .item
        .and_then(|index| row.rows.window().row(index))
        .map(|item| &**item);
    match &row.row.id {
        RowId::Item(key) => {
            let el = render_transcript_row(scope, view, Some(row), key, item?, None, cx)?;
            Some(row_box(format!("conversation-row-{key}"), el))
        }
        RowId::RouteSwitch(key) => {
            let switch = switch.filter(|switch| switch.row.key == *key);
            let Some(switch) = switch else {
                tracing::error!(%key, "the conversation lists a route switch it was not given");
                return None;
            };
            let el = switch.render(session, bump, cx);
            Some(row_box(format!("conversation-row-{key}"), el))
        }
        RowId::Batch(wave_id) => {
            let wave = session.snapshot.waves.get(&**wave_id)?;
            Some(row_box(
                format!("conversation-batch-{wave_id}"),
                render_batch_divider(
                    format!("Batch {}", wave.generation),
                    batch_status(wave),
                    bump,
                ),
            ))
        }
        RowId::Worker(agent_id) => {
            let notice = item.and_then(|item| match &item.body {
                Some(v1::transcript_item::Body::Spawn(notice)) => Some(notice),
                _ => None,
            });
            Some(message::inset(render_spawn_card(
                session, agent_id, notice, bump, cx,
            )))
        }
        RowId::MoreWorkers(batch) => Some(message::inset(render_hidden_workers(
            batch.as_deref(),
            row.row.hidden_workers,
            bump,
            cx,
        ))),
        RowId::Older => Some(agent_chat::older_notice::render_older_row(
            session,
            scope.thread_id,
            row.rows.reply_start(),
            bump,
            cx,
        )),
        RowId::Outgoing(request_id) => {
            let Some(message) = session.outgoing(request_id) else {
                tracing::error!(%request_id, "a sent message left the session before its row");
                return None;
            };
            Some(agent_chat::outgoing_row::render_outgoing_row(
                session,
                message,
                scope.turns(view),
                bump,
                cx,
            ))
        }
        RowId::Verification(agent_id) => {
            tracing::error!(%agent_id, "the Coordinator conversation has no verification card");
            None
        }
    }
}

/// The conversation as a virtualised list, or the placeholder that replaces it when it has no rows.
pub(super) fn render_live_conversation(
    scope: ThreadScope<'_>,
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
    let outgoing: Vec<SharedString> = session
        .outgoing_in(thread_id)
        .map(|message| message.request_id.clone().into())
        .collect();
    let shows_outgoing = filter != JumpFilter::Errors && !outgoing.is_empty();
    let switch = UnrecordedSwitch::latest(snapshot, root_id, cx);
    let model = chat_model(
        snapshot,
        root_id,
        thread_id,
        filter,
        switch.as_deref(),
        outgoing,
        bump,
    );
    let has_rows = !model.window.is_empty() || shows_outgoing || model.shows_older();
    let phase = conversation_phase(session, thread_id, has_rows);
    if let Some(placeholder) = render_phase_placeholder(&phase, cx) {
        return placeholder;
    }
    let marker = match &phase {
        ConversationPhase::Outdated(reason) => Some(render_outdated_marker(reason, bump, cx)),
        _ => snapshot
            .transcript
            .thread(thread_id)
            .is_some_and(|window| window.is_stale() && !window.is_empty())
            .then(|| render_updating_marker(bump)),
    };
    div()
        .relative()
        .size_full()
        .child(render_rows(scope, filter, &model, switch, cx))
        .children(marker)
        .into_any_element()
}

fn render_rows(
    scope: ThreadScope<'_>,
    filter: JumpFilter,
    model: &ChatModel,
    switch: Option<Arc<UnrecordedSwitch>>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let ThreadScope {
        session,
        root_id,
        thread_id,
        bump,
    } = scope;
    let view = registry::open(
        Surface::Coordinator,
        session.main_window_id,
        thread_id,
        row_gap,
        cx,
    );
    let tail = view.update(cx, |view, _| view.sync(model));
    let mut has_jumped = false;
    if filter == JumpFilter::Errors {
        view.update(cx, ChatView::cancel_search);
        let held = view.read(cx);
        if held.filter() != JumpFilter::Errors || held.rows().is_empty() {
            let empty = components::empty_state("info", "Nothing went wrong", NO_ERRORS_COPY)
                .debug_selector(|| "conversation-no-errors".to_owned());
            return div()
                .size_full()
                .children(follow_reader(view, session.main_window_id))
                .child(empty)
                .into_any_element();
        }
    } else {
        has_jumped = follow_citation(session, thread_id, &view, cx);
    }

    let (row_root, row_thread) = (root_id.to_owned(), thread_id.to_owned());
    let row_view = view.clone();
    let render_item = cx.processor(move |session: &mut DesktopSession, row: RowScope, _, cx| {
        let scope = ThreadScope {
            session,
            root_id: &row_root,
            thread_id: &row_thread,
            bump,
        };
        render_row(scope, &row_view, switch.as_deref(), &row, cx)
    });
    let list = view.read(cx).render_rows(render_item);
    let load_ahead = load_ahead(thread_id, &view, cx);
    let search = render_search(&view, bump, cx);
    let pill_view = view.clone();
    let pill = (!tail.is_at_end && !has_jumped).then(|| {
        agent_chat::render_new_messages_pill(
            &format!("coordinator:{thread_id}"),
            tail.unread,
            bump,
            move |cx| pill_view.read(cx).scroll_to_end(),
            cx,
        )
    });
    div()
        .size_full()
        .debug_selector(|| "coordinator-thread".to_owned())
        .children(follow_reader(view, session.main_window_id))
        .child(list)
        .child(load_ahead)
        .children(pill)
        .children(search)
        .into_any_element()
}

/// Children that keep a drag alive while its text is scrolled away, and the view registered while it is drawn.
/// They come before the rows, so that they hear of a mouse button after them.
pub(super) fn follow_reader(
    view: Entity<ChatView>,
    window_id: Option<WindowId>,
) -> [AnyElement; 2] {
    let surface = Surface::Coordinator;
    [
        agent_chat::selectable_text::track_drag(view.clone()).into_any_element(),
        agent_chat::on_screen::keep_on_screen(view, surface, window_id).into_any_element(),
    ]
}

#[cfg(test)]
#[path = "live_rows_tests.rs"]
mod rows_tests;
#[cfg(test)]
#[path = "live_tests.rs"]
mod tests;
