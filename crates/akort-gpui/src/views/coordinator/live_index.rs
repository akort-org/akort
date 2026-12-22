//! Row order of a live conversation, built once per snapshot change in one pass over items and batches.

use super::*;

/// Workers without a spawn notice are listed up to this many per group; the Tree has the rest.
pub(super) const UNANNOUNCED_WORKER_LIMIT: usize = 8;

#[derive(Clone, Debug, PartialEq)]
pub(super) enum LiveRow {
    Batch(String),
    Worker {
        agent_id: String,
        /// Transcript key of the spawn notice; `None` when only the agent row records the worker.
        notice_key: Option<String>,
    },
    /// Workers left out of the group listed under `batch`.
    MoreWorkers {
        batch: Option<String>,
        hidden: usize,
    },
    Entry(CoordinatorTimelineEntry),
    /// Stands above the first row while older messages are not loaded.
    OlderNotLoaded,
    /// A sent message by request ID; it follows the indexed rows and is never part of the index.
    Outgoing(String),
}

impl LiveRow {
    fn is_worker(&self) -> bool {
        matches!(self, Self::Worker { .. } | Self::MoreWorkers { .. })
    }

    /// Cards sit closer to each other and to the row they follow than two turns do.
    pub(super) fn gap_after(&self, previous: Option<&Self>) -> f32 {
        match previous {
            None => 0.0,
            Some(prev) if self.is_worker() && prev.is_worker() => GROUP_GAP,
            Some(_) if self.is_worker() => CARDS_AFTER_TURN,
            Some(_) => TURN_GAP,
        }
    }

    /// Identity that survives a change of the row's content; each occurs once per conversation.
    pub(super) fn id(&self) -> (u8, &str) {
        match self {
            Self::Batch(wave_id) => (0, wave_id),
            Self::Worker { agent_id, .. } => (1, agent_id),
            Self::MoreWorkers { batch, .. } => (2, batch.as_deref().unwrap_or_default()),
            Self::Entry(
                CoordinatorTimelineEntry::Transcript { key }
                | CoordinatorTimelineEntry::FallbackHandoff { key, .. },
            ) => (3, key),
            Self::OlderNotLoaded => (4, ""),
            Self::Outgoing(request_id) => (5, request_id),
        }
    }
}

/// The rows a conversation shows: the index, then the sent messages without a host row.
#[derive(Clone)]
pub(super) struct ShownRows {
    pub(super) indexed: Arc<Vec<LiveRow>>,
    pub(super) outgoing: Vec<LiveRow>,
}

impl ShownRows {
    pub(super) fn len(&self) -> usize {
        self.indexed.len() + self.outgoing.len()
    }

    pub(super) fn get(&self, position: usize) -> Option<&LiveRow> {
        let after = position.checked_sub(self.indexed.len());
        match after {
            Some(after) => self.outgoing.get(after),
            None => self.indexed.get(position),
        }
    }

    pub(super) fn iter(&self) -> impl DoubleEndedIterator<Item = &LiveRow> {
        self.indexed.iter().chain(&self.outgoing)
    }
}

/// Everything `live_rows` reads; holding the maps keeps their addresses from being reused.
struct IndexInputs {
    thread_id: String,
    root_id: String,
    filter: JumpFilter,
    older_not_loaded: bool,
    maps: SourceMaps,
}

struct SourceMaps {
    transcript: Arc<BTreeMap<String, v1::TranscriptItem>>,
    agents: Arc<BTreeMap<String, v1::Agent>>,
    waves: Arc<BTreeMap<String, v1::Wave>>,
    missions: Arc<BTreeMap<String, v1::Mission>>,
    route_events: Arc<BTreeMap<String, v1::RouteEvent>>,
}

impl SourceMaps {
    fn of(snapshot: &StoreSnapshot) -> Self {
        Self {
            transcript: Arc::clone(&snapshot.transcript),
            agents: Arc::clone(&snapshot.agents),
            waves: Arc::clone(&snapshot.waves),
            missions: Arc::clone(&snapshot.missions),
            route_events: Arc::clone(&snapshot.route_events),
        }
    }

    fn is_same(&self, snapshot: &StoreSnapshot) -> bool {
        Arc::ptr_eq(&self.transcript, &snapshot.transcript)
            && Arc::ptr_eq(&self.agents, &snapshot.agents)
            && Arc::ptr_eq(&self.waves, &snapshot.waves)
            && Arc::ptr_eq(&self.missions, &snapshot.missions)
            && Arc::ptr_eq(&self.route_events, &snapshot.route_events)
    }
}

/// The rows of the thread on screen, reused until something they are built from changes.
#[derive(Default)]
pub(super) struct LiveIndex {
    built: Option<(IndexInputs, Arc<Vec<LiveRow>>)>,
    #[cfg(test)]
    pub(super) rebuilds: usize,
}

impl LiveIndex {
    pub(super) fn rows(
        &mut self,
        snapshot: &StoreSnapshot,
        root_id: &str,
        thread_id: &str,
        item_keys: &[String],
        filter: JumpFilter,
    ) -> Arc<Vec<LiveRow>> {
        let older_not_loaded = filter == JumpFilter::Latest
            && agent_chat::older_notice::has_unloaded_history(snapshot, thread_id, 0);
        if let Some((inputs, rows)) = &self.built
            && inputs.thread_id == thread_id
            && inputs.root_id == root_id
            && inputs.filter == filter
            && inputs.older_not_loaded == older_not_loaded
            && inputs.maps.is_same(snapshot)
        {
            return Arc::clone(rows);
        }
        let mut rows = live_rows(snapshot, root_id, item_keys, filter);
        if older_not_loaded {
            rows.insert(0, LiveRow::OlderNotLoaded);
        }
        let rows = Arc::new(rows);
        let inputs = IndexInputs {
            thread_id: thread_id.to_owned(),
            root_id: root_id.to_owned(),
            filter,
            older_not_loaded,
            maps: SourceMaps::of(snapshot),
        };
        self.built = Some((inputs, Arc::clone(&rows)));
        #[cfg(test)]
        {
            self.rebuilds += 1;
        }
        rows
    }
}

fn is_error_item(item: &v1::TranscriptItem) -> bool {
    use v1::transcript_item::Body;
    match &item.body {
        Some(Body::Handoff(_)) => true,
        Some(Body::Tool(tool)) => {
            tool.outcome == Some(v1::ToolOutcome::Failed as i32)
                || tool.outcome == Some(v1::ToolOutcome::Ambiguous as i32)
        }
        _ => false,
    }
}

/// First position at which the conversation mentions each batch, wake result and worker.
#[derive(Default)]
struct Mentions<'a> {
    waves: HashMap<&'a str, usize>,
    continuations: HashMap<&'a str, usize>,
    spawned: HashSet<&'a str>,
}

impl<'a> Mentions<'a> {
    fn note(&mut self, snapshot: &'a StoreSnapshot, item: &'a v1::TranscriptItem, position: usize) {
        use v1::transcript_item::Body;
        self.waves.entry(&item.wave_id).or_insert(position);
        match &item.body {
            Some(Body::Spawn(notice)) => {
                self.spawned.insert(&notice.child_agent_id);
                if let Some(wave_id) = snapshot
                    .agents
                    .get(&notice.child_agent_id)
                    .and_then(|child| child.wave_id.as_deref())
                {
                    self.waves.entry(wave_id).or_insert(position);
                }
            }
            Some(Body::Text(seg)) => {
                if let Some(continuation) = &seg.continuation_ref {
                    self.continuations
                        .entry(&continuation.id)
                        .or_insert(position);
                }
            }
            _ => {}
        }
    }

    /// Position a batch divider precedes; waves carry no start time, so a batch with no trace goes last.
    fn anchor(&self, wave_id: &str, wave: &v1::Wave, end: usize) -> usize {
        let wake_result = wave
            .wake_receipt
            .as_ref()
            .and_then(|receipt| receipt.result.as_ref())
            .map(|result| result.id.as_str())
            .filter(|id| !id.is_empty());
        self.waves
            .get(wave_id)
            .or_else(|| self.continuations.get(wake_result?))
            .copied()
            .unwrap_or(end)
    }
}

/// The thread's batches in generation order with their anchors, never out of generation order.
fn anchored_batches<'a>(
    snapshot: &'a StoreSnapshot,
    root_id: &str,
    mentions: &Mentions<'_>,
    end: usize,
) -> Vec<(&'a str, usize)> {
    let mut waves: Vec<(&String, &v1::Wave)> = snapshot
        .waves
        .iter()
        .filter(|(_, wave)| wave.parent_id == root_id)
        .collect();
    waves.sort_by_key(|(id, wave)| (wave.generation, *id));
    let mut limit = end;
    let mut batches: Vec<(&str, usize)> = waves
        .into_iter()
        .rev()
        .map(|(id, wave)| {
            limit = limit.min(mentions.anchor(id, wave, end));
            (id.as_str(), limit)
        })
        .collect();
    batches.reverse();
    batches
}

/// Children of the coordinator that no spawn notice announced, by batch; unfinished work first.
fn unannounced_workers<'a>(
    snapshot: &'a StoreSnapshot,
    root_id: &str,
    batches: &[(&'a str, usize)],
    mentions: &Mentions<'_>,
) -> HashMap<Option<&'a str>, Vec<&'a str>> {
    let known: HashSet<&str> = batches.iter().map(|(id, _)| *id).collect();
    let mut workers: Vec<(bool, &str, Option<&str>)> = snapshot
        .agents
        .iter()
        .filter(|(id, agent)| {
            agent.parent_id.as_deref() == Some(root_id) && !mentions.spawned.contains(id.as_str())
        })
        .map(|(id, agent)| {
            let finished = matches!(
                DesktopSession::agent_state(agent),
                Some(AgentState::Done | AgentState::Failed | AgentState::Stopped)
            );
            let batch = agent.wave_id.as_deref().filter(|id| known.contains(id));
            (finished, id.as_str(), batch)
        })
        .collect();
    workers.sort_unstable();
    let mut groups: HashMap<Option<&str>, Vec<&str>> = HashMap::new();
    for (_, id, batch) in workers {
        groups.entry(batch).or_default().push(id);
    }
    groups
}

fn push_worker_group(rows: &mut Vec<LiveRow>, batch: Option<&str>, workers: &[&str]) {
    let listed = workers.iter().take(UNANNOUNCED_WORKER_LIMIT);
    rows.extend(listed.map(|id| LiveRow::Worker {
        agent_id: (*id).to_owned(),
        notice_key: None,
    }));
    let hidden = workers.len().saturating_sub(UNANNOUNCED_WORKER_LIMIT);
    if hidden > 0 {
        rows.push(LiveRow::MoreWorkers {
            batch: batch.map(str::to_owned),
            hidden,
        });
    }
}

pub(super) fn live_rows(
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
    let item_of = |entry: &CoordinatorTimelineEntry| match entry {
        CoordinatorTimelineEntry::Transcript { key } => transcript_item(snapshot, key),
        CoordinatorTimelineEntry::FallbackHandoff { .. } => None,
    };
    if filter == JumpFilter::Errors {
        return entries
            .into_iter()
            .filter(|entry| item_of(entry).is_none_or(is_error_item))
            .map(LiveRow::Entry)
            .collect();
    }

    let mut mentions = Mentions::default();
    let items: Vec<Option<&v1::TranscriptItem>> = entries.iter().map(item_of).collect();
    for (position, item) in items.iter().enumerate() {
        if let Some(item) = item {
            mentions.note(snapshot, item, position);
        }
    }
    let show_workers = filter == JumpFilter::Latest;
    let batches = anchored_batches(snapshot, root_id, &mentions, entries.len());
    let mut unannounced = if show_workers {
        unannounced_workers(snapshot, root_id, &batches, &mentions)
    } else {
        HashMap::new()
    };
    let loose = unannounced.remove(&None).unwrap_or_default();

    let mut rows: Vec<LiveRow> = Vec::with_capacity(entries.len() + batches.len() * 2);
    let mut pending = batches.iter().peekable();
    let mut push_batches = |rows: &mut Vec<LiveRow>, position: usize| {
        while let Some((wave_id, _)) = pending.next_if(|(_, anchor)| *anchor <= position) {
            rows.push(LiveRow::Batch((*wave_id).to_owned()));
            if let Some(members) = unannounced.get(&Some(*wave_id)) {
                push_worker_group(rows, Some(wave_id), members);
            }
        }
    };
    let total = entries.len();
    let mut shown: HashSet<&str> = HashSet::new();
    for (position, (entry, item)) in entries.into_iter().zip(items).enumerate() {
        push_batches(&mut rows, position);
        match (entry, item.and_then(|item| item.body.as_ref())) {
            (
                CoordinatorTimelineEntry::Transcript { key },
                Some(v1::transcript_item::Body::Spawn(notice)),
            ) => {
                if show_workers && shown.insert(&notice.child_agent_id) {
                    rows.push(LiveRow::Worker {
                        agent_id: notice.child_agent_id.clone(),
                        notice_key: Some(key),
                    });
                }
            }
            (entry, _) => rows.push(LiveRow::Entry(entry)),
        }
    }
    push_worker_group(&mut rows, None, &loose);
    push_batches(&mut rows, total);
    rows
}

#[cfg(test)]
#[path = "live_index_tests.rs"]
mod tests;
