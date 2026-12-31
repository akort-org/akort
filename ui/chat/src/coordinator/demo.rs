//! Scripted conversation of the seeded Atlas demo thread; every other thread renders `live`.

use akort_client::shadow::atlas::{
    AGENT_EVENTS, AGENT_LOCATION_STREAM, AGENT_MAP_VIEW, AGENT_ROUTE_REPLAY, MISSION_LIVE,
    THREAD_COORDINATOR, WAVE_01, WAVE_02, WAVE_03,
};

use akort_client::ThreadWindow;
use gpui::ScrollHandle;

use super::timeline::UnrecordedSwitch;
use super::transcript_row::{ThreadScope, item_time, render_transcript_row};
use super::*;
use crate::chat_view::registry::{self, Surface};
use crate::chat_view::{ChatView, switch_index};

/// The one gate for demo copy: a shadow session showing the seeded Atlas coordinator thread.
pub(super) fn is_demo_thread(session: &DesktopSession, thread_id: &str) -> bool {
    session.is_shadow()
        && session.active_mission_id == MISSION_LIVE
        && thread_id == THREAD_COORDINATOR
}

fn timeline_spawn_agent_ids(snapshot: &StoreSnapshot, window: &ThreadWindow) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for item in window.rows().filter(|item| item.wave_id == WAVE_03) {
        if let Some(v1::transcript_item::Body::Spawn(notice)) = &item.body
            && snapshot.agents.contains_key(&notice.child_agent_id)
            && !ids.contains(&notice.child_agent_id)
        {
            ids.push(notice.child_agent_id.clone());
        }
    }
    if ids.is_empty() {
        for fallback in [
            AGENT_LOCATION_STREAM,
            AGENT_MAP_VIEW,
            AGENT_EVENTS,
            AGENT_ROUTE_REPLAY,
        ] {
            if snapshot.agents.contains_key(fallback) && !ids.iter().any(|id| id == fallback) {
                ids.push(fallback.to_owned());
            }
        }
    } else if snapshot.agents.contains_key(AGENT_LOCATION_STREAM)
        && !ids.iter().any(|id| id == AGENT_LOCATION_STREAM)
    {
        ids.insert(0, AGENT_LOCATION_STREAM.to_owned());
    }
    ids.truncate(4);
    ids
}

/// The seeded summary turn, rewritten in product language.
fn summary_turn(
    item: &v1::TranscriptItem,
    done: u64,
    required: u64,
    bump: f32,
) -> Option<AnyElement> {
    let Some(v1::transcript_item::Body::Text(seg)) = &item.body else {
        return None;
    };
    if !seg.text.starts_with("Wave 03 · Live updates") {
        return None;
    }
    let time = item_time(item);
    let evidence = div()
        .flex()
        .pt(px(6.0))
        .child(rows::evidence_chip("Replay evidence · 8 cases", bump));
    Some(message::render_plain_turn(
        &AuthorIdentity::Coordinator("Coordinator"),
        if time.is_empty() { "10:47" } else { &time },
        &format!(
            "Batch 3 · {}. Map view handed off cleanly to North; Location stream is waiting on the refresh cadence.",
            batch_progress_label(done, required)
        ),
        Some(evidence.into_any_element()),
        bump,
    ))
}

/// The thread's latest route switch, as its last handoff message or else as a route event records it.
fn render_latest_handoff(
    scope: ThreadScope<'_>,
    window: &ThreadWindow,
    switch: Option<&UnrecordedSwitch>,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let ThreadScope { session, bump, .. } = scope;
    let Some((key, item)) = window.latest_handoff() else {
        return Some(switch?.render(session, bump, cx));
    };
    let Some(v1::transcript_item::Body::Handoff(notice)) = &item.body else {
        tracing::error!(%key, "the latest handoff of the window is another kind of message");
        return None;
    };
    Some(agent_chat::render_handoff_divider_concise(
        session,
        scope.root_id,
        key,
        notice,
        &item_time(item),
        bump,
        cx,
    ))
}

fn render_demo_rows(
    scope: ThreadScope<'_>,
    view: &Entity<ChatView>,
    window: &ThreadWindow,
    jump_filter: JumpFilter,
    expanded_waves: &HashSet<String>,
    ui: Option<&Entity<CoordinatorUiState>>,
    cx: &mut Context<DesktopSession>,
) -> Vec<AnyElement> {
    let ThreadScope {
        session,
        root_id,
        thread_id,
        bump,
    } = scope;
    let switch = UnrecordedSwitch::latest(&session.snapshot, root_id, cx);
    let mut out = Vec::new();
    if jump_filter != JumpFilter::Errors {
        let folded = [
            (WAVE_01, "Batch 1 · Location events · 38 turns", "3/3 done"),
            (WAVE_02, "Batch 2 · Map prototype · 62 turns", "4/4 done"),
        ]
        .map(|(wave_id, title, status)| {
            render_folded_wave(
                session,
                thread_id,
                wave_id,
                title,
                status,
                expanded_waves.contains(wave_id),
                ui,
                bump,
                cx,
            )
        });
        out.push(
            div()
                .flex()
                .flex_col()
                .w_full()
                .min_w_0()
                .gap(px(GROUP_GAP))
                .debug_selector(|| "conversation-demo".to_owned())
                .children(folded)
                .into_any_element(),
        );
    }

    let (done, required) = session
        .snapshot
        .waves
        .get(WAVE_03)
        .map_or((4, 6), |w| (w.finished_count, w.required_count));
    out.push(render_batch_divider(
        "Batch 3 · Live updates",
        Some(batch_progress_label(done, required)),
        bump,
    ));

    if jump_filter == JumpFilter::Errors {
        out.push(
            render_latest_handoff(scope, window, switch.as_deref(), cx).unwrap_or_else(|| {
                components::metadata(theme::size::CHROME + bump, NO_ERRORS_COPY).into_any_element()
            }),
        );
        return out;
    }

    out.push(message::render_plain_turn(
        &AuthorIdentity::Owner,
        "10:23",
        "Ship live courier tracking on iOS and Android without breaking offline replay. Keep the map responsive when pings spike.",
        None,
        bump,
    ));
    out.push(message::render_plain_turn(
        &AuthorIdentity::Coordinator("Coordinator"),
        "10:24",
        "Splitting into Batch 3: Location stream, Map view, Client, Events, and Replay tests. I'll wait for all leads to report back and flag any API contract questions.",
        None,
        bump,
    ));

    if jump_filter != JumpFilter::Decisions {
        let cards: Vec<AnyElement> = timeline_spawn_agent_ids(&session.snapshot, window)
            .iter()
            .map(|agent_id| render_spawn_card(session, agent_id, None, bump, cx))
            .collect();
        if !cards.is_empty() {
            out.push(render_worker_group(cards, true));
        }
    }

    // The folded batches above stand for their own messages.
    let is_listed = |item: &v1::TranscriptItem| item.wave_id != WAVE_01 && item.wave_id != WAVE_02;
    let is_handoff = |item: &v1::TranscriptItem| {
        matches!(item.body, Some(v1::transcript_item::Body::Handoff(_)))
    };
    let shows_switch = jump_filter != JumpFilter::Decisions
        && !window
            .rows()
            .any(|item| is_listed(item) && is_handoff(item));
    let mut switch = switch
        .filter(|_| shows_switch)
        .map(|switch| (switch_index(window, switch.row.occurred_at), switch));
    highlight_jump_target(thread_id, window, cx);
    for (index, (key, item)) in window.ids().zip(window.rows()).enumerate() {
        if let Some((_, switch)) = switch.take_if(|(at, _)| *at <= index) {
            out.push(switch.render(session, bump, cx));
        }
        if is_listed(item) {
            let summary = summary_turn(item, done, required, bump);
            out.extend(render_transcript_row(
                scope, view, None, key, item, summary, cx,
            ));
        }
    }
    if let Some((_, switch)) = switch {
        out.push(switch.render(session, bump, cx));
    }
    out
}

/// The demo draws every row, so a citation only highlights the message it quotes.
fn highlight_jump_target(thread_id: &str, window: &ThreadWindow, cx: &mut App) {
    use agent_chat::citations::{TranscriptCitationUiState, schedule_highlight_expiry_refresh};
    if !cx.has_global::<TranscriptCitationUiState>() {
        return;
    }
    let ui = cx.global_mut::<TranscriptCitationUiState>();
    let Some(source) = ui.take_pending_jump(thread_id) else {
        return;
    };
    if window.index_of(&source.item).is_none() {
        tracing::warn!(%thread_id, item_id = %source.item, "the quoted message is not in the demo thread");
        return;
    }
    ui.mark_highlighted(thread_id, &source.item);
    schedule_highlight_expiry_refresh(cx);
}

/// Distance from the end that still counts as the end; any more is a scroll away from it.
const TAIL_TOLERANCE: f32 = 1.0;

/// Where the demo conversation is scrolled to; it draws all its rows, so it has no virtual list.
#[derive(Default)]
struct DemoScroll {
    handle: ScrollHandle,
    /// Set by the jump pill until the next frame, because the offset only moves at layout.
    jump_to_end: bool,
    messages: usize,
    unread: usize,
    /// Request IDs of the sent messages in the last frame.
    outgoing: Vec<String>,
}

impl Global for DemoScroll {}

impl DemoScroll {
    /// Pins the next layout to the end unless the reader scrolled away; true when the pill shows.
    fn sync(&mut self, messages: usize, outgoing: Vec<String>) -> bool {
        let max = f32::from(self.handle.max_offset().y);
        let from_end = max + f32::from(self.handle.offset().y);
        let is_sent_now = outgoing.iter().any(|id| !self.outgoing.contains(id));
        let is_at_end = self.jump_to_end || is_sent_now || from_end <= TAIL_TOLERANCE;
        self.jump_to_end = false;
        if is_at_end {
            self.handle.scroll_to_bottom();
            self.unread = 0;
        } else {
            self.unread += messages.saturating_sub(self.messages);
        }
        self.messages = messages;
        self.outgoing = outgoing;
        !is_at_end && max > 0.0
    }
}

/// The scripted conversation, its sent messages and the pill that jumps to its end.
pub(super) fn render_demo_conversation(
    scope: ThreadScope<'_>,
    jump_filter: JumpFilter,
    expanded_waves: &HashSet<String>,
    ui: Option<&Entity<CoordinatorUiState>>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let ThreadScope {
        session,
        thread_id,
        bump,
        ..
    } = scope;
    // It holds the selection and the scroll of code blocks here, and no rows.
    let view = registry::open(
        Surface::Coordinator,
        session.main_window_id,
        thread_id,
        live::row_gap,
        cx,
    );
    let window = session.snapshot.transcript.thread(thread_id);
    let window = window.map(Arc::clone).unwrap_or_default();
    let mut rows = render_demo_rows(scope, &view, &window, jump_filter, expanded_waves, ui, cx);
    rows.extend(agent_chat::outgoing_row::render_outgoing_rows(
        session,
        scope.turns(&view),
        bump,
        cx,
    ));
    let col = div()
        .flex()
        .flex_col()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .gap(px(TURN_GAP))
        .px(px(READING_PAD))
        .pt(px(COLUMN_PAD_TOP))
        .pb(px(COLUMN_PAD_BOTTOM))
        .children(rows);

    let sent = session.outgoing_in(thread_id);
    let sent = sent.map(|message| message.request_id.clone()).collect();
    let scroll = cx.default_global::<DemoScroll>();
    let shows_pill = scroll.sync(window.len(), sent);
    let (handle, unread) = (scroll.handle.clone(), scroll.unread);
    let pill = shows_pill.then(|| {
        agent_chat::render_new_messages_pill(
            &format!("coordinator:{thread_id}"),
            unread,
            bump,
            |cx| cx.default_global::<DemoScroll>().jump_to_end = true,
            cx,
        )
    });
    div()
        .size_full()
        .children(live::follow_reader(view, session.main_window_id))
        .child(
            div()
                .id("coordinator-thread")
                .size_full()
                .min_w_0()
                .overflow_hidden()
                .overflow_y_scroll()
                .track_scroll(&handle)
                .child(col),
        )
        .children(pill)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawn_cards_render_once_in_timeline_order_with_no_leading_strip() {
        let mut snapshot = StoreSnapshot::default();
        let agents = std::sync::Arc::make_mut(&mut snapshot.agents);
        for (id, title) in [
            (AGENT_LOCATION_STREAM, "Location stream"),
            (AGENT_MAP_VIEW, "Map view"),
            (AGENT_EVENTS, "Events"),
        ] {
            agents.insert(
                id.to_owned(),
                v1::Agent {
                    title: title.to_owned(),
                    ..Default::default()
                },
            );
        }

        let transcript = std::sync::Arc::make_mut(&mut snapshot.transcript);
        let spawns = [
            ("item-3", 30_u64, AGENT_EVENTS),
            ("item-1", 10_u64, AGENT_LOCATION_STREAM),
            ("item-2", 20_u64, AGENT_MAP_VIEW),
            ("item-dup", 25_u64, AGENT_MAP_VIEW),
        ];
        for (item_id, ordinal, child_id) in spawns {
            transcript.insert(
                item_id.to_owned(),
                v1::TranscriptItem {
                    thread_id: "thread-coord".to_owned(),
                    wave_id: WAVE_03.to_owned(),
                    ordinal,
                    body: Some(v1::transcript_item::Body::Spawn(v1::SpawnNotice {
                        child_agent_id: child_id.to_owned(),
                        ..Default::default()
                    })),
                    ..Default::default()
                },
            );
        }

        let window = snapshot.transcript.thread("thread-coord").expect("filled");
        let ordered = timeline_spawn_agent_ids(&snapshot, window);
        assert_eq!(
            ordered,
            vec![
                AGENT_LOCATION_STREAM.to_owned(),
                AGENT_MAP_VIEW.to_owned(),
                AGENT_EVENTS.to_owned(),
            ]
        );
    }
}
