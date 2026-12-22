//! Conversation rows built only from the snapshot: transcript, workers, batches and handoffs.

use super::phase::{conversation_phase, render_phase_placeholder};
use super::transcript_row::{CitationJump, ThreadScope, render_transcript_row};
use super::*;

/// Workers without a spawn notice are listed up to this many per group; the Tree has the rest.
const UNANNOUNCED_WORKER_LIMIT: usize = 8;

#[derive(Clone, Debug, PartialEq)]
struct WorkerRef {
    agent_id: String,
    /// Transcript key of the spawn notice; `None` when only the agent row records the worker.
    notice_key: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
enum LiveRow {
    Batch(String),
    Workers {
        workers: Vec<WorkerRef>,
        hidden: usize,
    },
    Entry(CoordinatorTimelineEntry),
}

fn entry_item<'a>(
    snapshot: &'a StoreSnapshot,
    entry: &CoordinatorTimelineEntry,
) -> Option<&'a v1::TranscriptItem> {
    match entry {
        CoordinatorTimelineEntry::Transcript { key, .. } => snapshot.transcript.get(key),
        CoordinatorTimelineEntry::FallbackHandoff { .. } => None,
    }
}

fn spawned_agent(item: &v1::TranscriptItem) -> Option<&str> {
    match &item.body {
        Some(v1::transcript_item::Body::Spawn(notice)) => Some(notice.child_agent_id.as_str()),
        _ => None,
    }
}

fn is_error_entry(snapshot: &StoreSnapshot, entry: &CoordinatorTimelineEntry) -> bool {
    use v1::transcript_item::Body;
    let Some(item) = entry_item(snapshot, entry) else {
        return true;
    };
    match &item.body {
        Some(Body::Handoff(_)) => true,
        Some(Body::Tool(tool)) => {
            tool.outcome == Some(v1::ToolOutcome::Failed as i32)
                || tool.outcome == Some(v1::ToolOutcome::Ambiguous as i32)
        }
        _ => false,
    }
}

/// Index of the entry a batch divider precedes; waves carry no start time, so a batch with no trace goes last.
fn batch_anchor(
    snapshot: &StoreSnapshot,
    wave_id: &str,
    wave: &v1::Wave,
    entries: &[CoordinatorTimelineEntry],
) -> usize {
    let in_wave = |item: &v1::TranscriptItem| {
        item.wave_id == wave_id
            || spawned_agent(item)
                .and_then(|id| snapshot.agents.get(id))
                .is_some_and(|child| child.wave_id.as_deref() == Some(wave_id))
    };
    let position = |pred: &dyn Fn(&v1::TranscriptItem) -> bool| {
        entries
            .iter()
            .position(|entry| entry_item(snapshot, entry).is_some_and(pred))
    };
    let results = wave
        .wake_receipt
        .as_ref()
        .and_then(|r| r.result.as_ref())
        .map(|r| r.id.as_str())
        .filter(|id| !id.is_empty());
    let is_wake_notice = |item: &v1::TranscriptItem| {
        matches!(
            &item.body,
            Some(v1::transcript_item::Body::Text(seg))
                if seg.continuation_ref.as_ref().map(|r| r.id.as_str()) == results
        )
    };
    position(&in_wave)
        .or_else(|| results.and_then(|_| position(&is_wake_notice)))
        .unwrap_or(entries.len())
}

/// The thread's batches in generation order with their anchors, never out of generation order.
fn anchored_batches<'a>(
    snapshot: &'a StoreSnapshot,
    root_id: &str,
    entries: &[CoordinatorTimelineEntry],
) -> Vec<(&'a str, usize)> {
    let mut waves: Vec<(&String, &v1::Wave)> = snapshot
        .waves
        .iter()
        .filter(|(_, wave)| wave.parent_id == root_id)
        .collect();
    waves.sort_by_key(|(id, wave)| (wave.generation, *id));
    let mut limit = entries.len();
    let mut batches: Vec<(&str, usize)> = waves
        .into_iter()
        .rev()
        .map(|(id, wave)| {
            limit = limit.min(batch_anchor(snapshot, id, wave, entries));
            (id.as_str(), limit)
        })
        .collect();
    batches.reverse();
    batches
}

/// Children of the coordinator that no spawn notice announced; unfinished work first.
fn unannounced_workers<'a>(
    snapshot: &'a StoreSnapshot,
    root_id: &str,
    entries: &[CoordinatorTimelineEntry],
) -> Vec<(&'a str, &'a v1::Agent)> {
    let announced: HashSet<&str> = entries
        .iter()
        .filter_map(|entry| entry_item(snapshot, entry).and_then(spawned_agent))
        .collect();
    let mut workers: Vec<(&str, &v1::Agent)> = snapshot
        .agents
        .iter()
        .filter(|(id, agent)| {
            agent.parent_id.as_deref() == Some(root_id) && !announced.contains(id.as_str())
        })
        .map(|(id, agent)| (id.as_str(), agent))
        .collect();
    workers.sort_by_key(|(id, agent)| {
        let finished = matches!(
            DesktopSession::agent_state(agent),
            Some(AgentState::Done | AgentState::Failed | AgentState::Stopped)
        );
        (finished, *id)
    });
    workers
}

fn worker_group<'a>(workers: impl Iterator<Item = &'a str>) -> Option<LiveRow> {
    let mut workers: Vec<WorkerRef> = workers
        .map(|id| WorkerRef {
            agent_id: id.to_owned(),
            notice_key: None,
        })
        .collect();
    let hidden = workers.len().saturating_sub(UNANNOUNCED_WORKER_LIMIT);
    workers.truncate(UNANNOUNCED_WORKER_LIMIT);
    (!workers.is_empty()).then_some(LiveRow::Workers { workers, hidden })
}

fn live_rows(
    snapshot: &StoreSnapshot,
    root_id: &str,
    item_keys: &[String],
    filter: JumpFilter,
) -> Vec<LiveRow> {
    let entries = ordered_coordinator_timeline(
        snapshot,
        root_id,
        item_keys,
        filter != JumpFilter::Decisions,
    );
    if filter == JumpFilter::Errors {
        return entries
            .into_iter()
            .filter(|entry| is_error_entry(snapshot, entry))
            .map(LiveRow::Entry)
            .collect();
    }

    let show_workers = filter == JumpFilter::Latest;
    let batches = anchored_batches(snapshot, root_id, &entries);
    let unannounced = if show_workers {
        unannounced_workers(snapshot, root_id, &entries)
    } else {
        Vec::new()
    };
    let batch_of = |agent: &v1::Agent| {
        let wave_id = agent.wave_id.as_deref()?;
        batches.iter().map(|(id, _)| *id).find(|id| *id == wave_id)
    };
    let batch_rows = |position: usize| {
        batches
            .iter()
            .filter(move |(_, anchor)| *anchor == position)
            .flat_map(|(wave_id, _)| {
                let members = unannounced
                    .iter()
                    .filter(|(_, agent)| batch_of(agent) == Some(*wave_id))
                    .map(|(id, _)| *id);
                [
                    Some(LiveRow::Batch((*wave_id).to_owned())),
                    worker_group(members),
                ]
            })
            .flatten()
            .collect::<Vec<_>>()
    };

    let total = entries.len();
    let mut shown: HashSet<String> = HashSet::new();
    let mut rows: Vec<LiveRow> = Vec::with_capacity(total + batches.len() * 2);
    for (position, entry) in entries.into_iter().enumerate() {
        rows.extend(batch_rows(position));
        let spawn = match &entry {
            CoordinatorTimelineEntry::Transcript { key, .. } => snapshot
                .transcript
                .get(key)
                .and_then(spawned_agent)
                .map(|id| WorkerRef {
                    agent_id: id.to_owned(),
                    notice_key: Some(key.clone()),
                }),
            CoordinatorTimelineEntry::FallbackHandoff { .. } => None,
        };
        let Some(worker) = spawn else {
            rows.push(LiveRow::Entry(entry));
            continue;
        };
        if !show_workers || !shown.insert(worker.agent_id.clone()) {
            continue;
        }
        if let Some(LiveRow::Workers { workers, hidden: 0 }) = rows.last_mut() {
            workers.push(worker);
        } else {
            rows.push(LiveRow::Workers {
                workers: vec![worker],
                hidden: 0,
            });
        }
    }
    rows.extend(worker_group(
        unannounced
            .iter()
            .filter(|(_, agent)| batch_of(agent).is_none())
            .map(|(id, _)| *id),
    ));
    rows.extend(batch_rows(total));
    rows
}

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
    hidden: usize,
    position: usize,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    components::ghost_button(
        SharedString::from(format!("conversation-more-workers-{position}")),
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

/// `Err` is the placeholder that replaces the whole conversation when it has no rows.
pub(super) fn render_live_rows(
    scope: ThreadScope<'_>,
    item_keys: &[String],
    filter: JumpFilter,
    cx: &mut Context<DesktopSession>,
) -> Result<Vec<AnyElement>, AnyElement> {
    let ThreadScope {
        session,
        root_id,
        thread_id,
        bump,
    } = scope;
    let snapshot = &session.snapshot;
    let phase = conversation_phase(session, thread_id, !item_keys.is_empty());
    if let Some(placeholder) = render_phase_placeholder(phase) {
        return Err(placeholder);
    }
    let rows = live_rows(snapshot, root_id, item_keys, filter);
    if filter == JumpFilter::Errors && rows.is_empty() {
        return Err(
            components::empty_state("info", "Nothing went wrong", NO_ERRORS_COPY)
                .debug_selector(|| "conversation-no-errors".to_owned())
                .into_any_element(),
        );
    }

    let mut jump = if filter == JumpFilter::Errors {
        CitationJump::default()
    } else {
        CitationJump::take(thread_id, cx)
    };
    let mut out = Vec::with_capacity(rows.len());
    for (position, row) in rows.iter().enumerate() {
        match row {
            LiveRow::Batch(wave_id) => {
                let Some(wave) = snapshot.waves.get(wave_id) else {
                    continue;
                };
                out.push(row_box(
                    format!("conversation-batch-{wave_id}"),
                    render_batch_divider(
                        format!("Batch {}", wave.generation),
                        batch_status(wave),
                        bump,
                    ),
                ));
            }
            LiveRow::Workers { workers, hidden } => {
                let mut cards: Vec<AnyElement> = workers
                    .iter()
                    .map(|worker| {
                        let notice = worker
                            .notice_key
                            .as_ref()
                            .and_then(|key| snapshot.transcript.get(key))
                            .and_then(|item| match &item.body {
                                Some(v1::transcript_item::Body::Spawn(notice)) => Some(notice),
                                _ => None,
                            });
                        render_spawn_card(session, &worker.agent_id, notice, bump, cx)
                    })
                    .collect();
                if *hidden > 0 {
                    cards.push(render_hidden_workers(*hidden, position, bump, cx));
                }
                out.push(render_worker_group(cards, !out.is_empty()));
            }
            LiveRow::Entry(entry) => {
                let (key, el) = match entry {
                    CoordinatorTimelineEntry::Transcript { key, .. } => (
                        key,
                        render_transcript_row(scope, key, position, None, &mut jump, cx),
                    ),
                    CoordinatorTimelineEntry::FallbackHandoff { key, .. } => {
                        (key, render_fallback_handoff(session, entry, bump, cx))
                    }
                };
                out.extend(el.map(|el| row_box(format!("conversation-row-{key}"), el)));
            }
        }
    }
    jump.finish(thread_id, cx);
    Ok(out)
}

#[cfg(test)]
#[path = "live_tests.rs"]
mod tests;
