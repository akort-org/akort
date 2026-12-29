//! What a node says about its agent, taken only from the snapshot.

use std::collections::BTreeMap;

use akort_client::{StoreSnapshot, ThreadSummary, ThreadWindow};

use super::*;
use akort_ui_session::session::resolve_agent_route_view;

static FACTS: LazyLock<Mutex<Option<FactsCache>>> = LazyLock::new(|| Mutex::new(None));

/// What a card says about its agent's thread. The Tree draws again when this changes.
#[derive(Clone)]
#[doc(hidden)]
pub struct ThreadFacts {
    window: Option<Arc<ThreadWindow>>,
    /// Read only for what the loaded rows do not say.
    summary: Option<ThreadSummary>,
}

impl ThreadFacts {
    pub(crate) fn of(snapshot: &StoreSnapshot, thread_id: &str) -> Self {
        let window = snapshot.transcript.thread(thread_id).cloned();
        let says_all = window
            .as_ref()
            .is_some_and(|window| window.latest_at().is_some() && window.latest_line().is_some());
        let summary = (!says_all)
            .then(|| snapshot.thread_summaries.get(thread_id).cloned())
            .flatten();
        Self { window, summary }
    }

    fn latest_at(&self) -> Option<i64> {
        let loaded = self.window.as_ref().and_then(|window| window.latest_at());
        loaded
            .or_else(|| self.summary.as_ref()?.latest_at())
            .map(|at| at.seconds)
    }

    /// The first line with text of the latest row that has one.
    fn latest_line(&self) -> Option<String> {
        let loaded = self.window.as_ref().and_then(|window| window.latest_line());
        let line = loaded.or_else(|| self.summary.as_ref()?.latest_line())?;
        let first = line.lines().map(str::trim).find(|line| !line.is_empty());
        first.map(str::to_owned)
    }
}

impl PartialEq for ThreadFacts {
    fn eq(&self, other: &Self) -> bool {
        let same_window = match (&self.window, &other.window) {
            (Some(one), Some(two)) => Arc::ptr_eq(one, two),
            (None, None) => true,
            _ => false,
        };
        same_window && self.summary == other.summary
    }
}

/// The facts of every agent below `roots`, folded cards included, in agent order.
#[doc(hidden)]
pub fn thread_facts_below(snapshot: &StoreSnapshot, roots: &[&str]) -> Vec<ThreadFacts> {
    let mut is_below: HashMap<&str, bool> = HashMap::new();
    let mut facts = Vec::new();
    for (id, agent) in snapshot.agents.iter() {
        let mut path = Vec::new();
        let mut on_path = HashSet::new();
        let mut cursor = Some(id.as_str());
        let below = loop {
            let Some(at) = cursor.filter(|at| on_path.insert(*at)) else {
                break false;
            };
            if let Some(known) = is_below.get(at) {
                break *known;
            }
            path.push(at);
            if roots.contains(&at) {
                break true;
            }
            cursor = snapshot
                .agents
                .get(at)
                .and_then(|agent| agent.parent_id.as_deref());
        };
        is_below.extend(path.into_iter().map(|at| (at, below)));
        if below {
            facts.push(ThreadFacts::of(snapshot, &agent.thread_id));
        }
    }
    facts
}

/// Agent and usage rows folded per agent.
#[derive(Debug, Clone, Default, PartialEq)]
struct AgentFacts {
    team_size: usize,
    team_done: usize,
    team_running: usize,
    tokens: u64,
    last_used_at: Option<i64>,
}

struct FactsCache {
    agents: Arc<BTreeMap<String, v1::Agent>>,
    usage: Arc<BTreeMap<String, v1::UsageSample>>,
    facts: Arc<HashMap<String, AgentFacts>>,
}

fn build_facts(
    agents: &BTreeMap<String, v1::Agent>,
    usage: &BTreeMap<String, v1::UsageSample>,
) -> HashMap<String, AgentFacts> {
    let mut facts: HashMap<String, AgentFacts> = HashMap::new();
    for (id, agent) in agents {
        let state = AgentState::from_wire(agent.state);
        let mut seen: HashSet<&str> = HashSet::from([id.as_str()]);
        let mut parent = agent.parent_id.as_deref();
        while let Some(parent_id) = parent.filter(|p| seen.insert(p)) {
            let entry = facts.entry(parent_id.to_owned()).or_default();
            entry.team_size += 1;
            entry.team_done += usize::from(state == Some(AgentState::Done));
            entry.team_running += usize::from(state == Some(AgentState::Running));
            parent = agents.get(parent_id).and_then(|a| a.parent_id.as_deref());
        }
    }
    for sample in usage.values() {
        let entry = facts.entry(sample.agent_id.clone()).or_default();
        entry.tokens = entry
            .tokens
            .saturating_add(sample.input_tokens)
            .saturating_add(sample.cached_tokens)
            .saturating_add(sample.output_tokens);
        entry.last_used_at = entry
            .last_used_at
            .max(sample.occurred_at.as_ref().map(|at| at.seconds));
    }
    facts
}

fn facts_for(session: &DesktopSession) -> Arc<HashMap<String, AgentFacts>> {
    let snapshot = &session.snapshot;
    let mut cache = FACTS.lock();
    if let Some(hit) = cache.as_ref()
        && Arc::ptr_eq(&hit.agents, &snapshot.agents)
        && Arc::ptr_eq(&hit.usage, &snapshot.usage_samples)
    {
        return Arc::clone(&hit.facts);
    }
    let facts = Arc::new(build_facts(&snapshot.agents, &snapshot.usage_samples));
    *cache = Some(FactsCache {
        agents: Arc::clone(&snapshot.agents),
        usage: Arc::clone(&snapshot.usage_samples),
        facts: Arc::clone(&facts),
    });
    facts
}

/// When the thread last saw a message, and its latest line.
fn thread_activity(session: &DesktopSession, thread_id: &str) -> (Option<i64>, Option<String>) {
    if thread_id.is_empty() {
        return (None, None);
    }
    let read = || {
        let facts = ThreadFacts::of(&session.snapshot, thread_id);
        (facts.latest_at(), facts.latest_line())
    };
    #[cfg(any(test, feature = "test-support"))]
    {
        use akort_ui_kit::scale_counters::{Surface, visited};
        let (activity, cost) = akort_client::transcripts::measure(read);
        visited(Surface::Tree, cost.rows_visited);
        activity
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        read()
    }
}

pub(super) struct AgentDisplay {
    pub(super) title: String,
    pub(super) role: String,
    pub(super) summary: String,
    pub(super) model: Option<String>,
    pub(super) tokens: Option<String>,
    pub(super) age: Option<String>,
    pub(super) progress: Option<f32>,
}

impl AgentDisplay {
    /// `model · tokens · age`, skipping whatever the snapshot does not know.
    pub(super) fn meta(&self) -> Option<String> {
        let parts: Vec<&str> = [&self.model, &self.tokens, &self.age]
            .into_iter()
            .filter_map(|part| part.as_deref())
            .collect();
        (!parts.is_empty()).then(|| parts.join(" · "))
    }
}

pub(super) fn agent_display(
    agent_id: &str,
    agent: &v1::Agent,
    session: &DesktopSession,
    compact: bool,
) -> AgentDisplay {
    let facts = facts_for(session)
        .get(agent_id)
        .cloned()
        .unwrap_or_default();
    let (last_active_at, latest_line) = thread_activity(session, &agent.thread_id);
    let role = role_label(&agent.role_key);
    let wave = latest_wave(session, agent_id);
    let route = resolve_agent_route_view(&session.snapshot, agent_id);

    AgentDisplay {
        title: agent.title.clone(),
        summary: agent_task(
            agent_id,
            agent,
            session,
            &facts,
            latest_line,
            wave.is_some(),
            compact,
        )
        .unwrap_or_else(|| role.clone()),
        role,
        model: (!route.model_key.is_empty()).then_some(route.display_pill),
        tokens: (facts.tokens > 0).then(|| compact_tokens(facts.tokens)),
        age: facts
            .last_used_at
            .max(last_active_at)
            .and_then(|at| age_label(at, chrono::Utc::now().timestamp())),
        progress: match wave {
            Some(w) if w.required_count > 0 => {
                Some((w.finished_count as f32 / w.required_count as f32).clamp(0.0, 1.0))
            }
            _ if facts.team_size > 0 => Some(facts.team_done as f32 / facts.team_size as f32),
            _ => None,
        },
    }
}

fn agent_task(
    agent_id: &str,
    agent: &v1::Agent,
    session: &DesktopSession,
    facts: &AgentFacts,
    latest_line: Option<String>,
    has_wave: bool,
    compact: bool,
) -> Option<String> {
    let snapshot = &session.snapshot;
    let request = snapshot
        .requests
        .values()
        .find(|req| req.source_id == agent_id && req.resolution.is_none());
    if let Some(req) = request {
        return Some(match &req.body {
            Some(v1::owner_request::Body::Decision(d)) if !d.question.is_empty() => {
                d.question.clone()
            }
            Some(v1::owner_request::Body::Approval(a)) if !a.summary.is_empty() => {
                a.summary.clone()
            }
            Some(v1::owner_request::Body::ActionPrompt(prompt))
                if !prompt.title.trim().is_empty() =>
            {
                prompt.title.clone()
            }
            _ => "Waiting for your answer".to_owned(),
        });
    }
    if has_wave {
        return Some(if compact {
            compact_wave_status_label(session, agent_id)
        } else {
            wave_status_label(session, agent_id)
        });
    }
    let planned = snapshot
        .plan_nodes
        .values()
        .filter(|node| node.owner == agent_id)
        .filter_map(|node| node.title.as_deref().map(str::trim))
        .find(|title| !title.is_empty() && *title != agent.title);
    if let Some(title) = planned {
        return Some(title.to_owned());
    }
    if latest_line.is_some() {
        return latest_line;
    }
    (facts.team_size > 0).then(|| {
        let noun = if facts.team_size == 1 {
            "agent"
        } else {
            "agents"
        };
        if facts.team_running > 0 {
            format!(
                "{} {noun} · {} running",
                facts.team_size, facts.team_running
            )
        } else {
            format!("{} {noun} · {} done", facts.team_size, facts.team_done)
        }
    })
}

fn role_label(role_key: &str) -> String {
    let words = role_key.trim().replace(['_', '-'], " ");
    let mut chars = words.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => "Agent".to_owned(),
    }
}

fn compact_tokens(tokens: u64) -> String {
    match tokens {
        1_000_000.. => format!("{:.1}M tok", tokens as f64 / 1_000_000.0),
        1_000.. => format!("{}k tok", (tokens + 500) / 1_000),
        _ => format!("{tokens} tok"),
    }
}

/// Time since `at`; a clock behind the host yields nothing rather than a made-up age.
fn age_label(at: i64, now: i64) -> Option<String> {
    let elapsed = now.checked_sub(at).filter(|s| *s >= 0)?;
    Some(match elapsed {
        0..60 => "now".to_owned(),
        60..3_600 => format!("{}m", elapsed / 60),
        3_600..86_400 => format!("{}h", elapsed / 3_600),
        _ => format!("{}d", elapsed / 86_400),
    })
}

fn latest_wave<'a>(session: &'a DesktopSession, root_id: &str) -> Option<&'a v1::Wave> {
    session
        .snapshot
        .waves
        .values()
        .filter(|w| root_id.is_empty() || w.parent_id == root_id)
        .max_by_key(|w| w.generation)
}

pub(super) fn wave_status_label(session: &DesktopSession, root_id: &str) -> String {
    match latest_wave(session, root_id) {
        Some(w) if w.wake_receipt.is_some() => {
            format!(
                "Batch {} · All {} leads done",
                w.generation, w.required_count
            )
        }
        Some(w) => format!(
            "Batch {} · Waiting on {}/{} leads",
            w.generation, w.finished_count, w.required_count
        ),
        None => "No batches".to_owned(),
    }
}

fn compact_wave_status_label(session: &DesktopSession, root_id: &str) -> String {
    match latest_wave(session, root_id) {
        Some(w) if w.wake_receipt.is_some() => {
            format!("{}/{} done", w.required_count, w.required_count)
        }
        Some(w) => format!("{}/{} leads", w.finished_count, w.required_count),
        None => "Ready".to_owned(),
    }
}

pub(super) fn machine_badge_label(session: &DesktopSession) -> String {
    let mut labels: Vec<String> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for agent in session.snapshot.agents.values() {
        let env_id = agent.execution_environment_id.as_str();
        if env_id.is_empty() || !seen.insert(env_id) {
            continue;
        }
        let short = match env_id {
            "env-local" => "Local".to_owned(),
            other => session
                .snapshot
                .environments
                .get(other)
                .map_or_else(|| other.to_owned(), |e| e.name.clone()),
        };
        if !labels.contains(&short) {
            labels.push(short);
        }
    }
    if labels.is_empty() {
        "Local".to_owned()
    } else {
        labels.sort_by_key(|l| if l == "Local" { 0 } else { 1 });
        labels.join(" + ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(id: &str, parent: Option<&str>, state: v1::AgentState) -> (String, v1::Agent) {
        let row = v1::Agent {
            parent_id: parent.map(str::to_owned),
            thread_id: format!("thread-{id}"),
            state: Some(state as i32),
            ..Default::default()
        };
        (id.to_owned(), row)
    }

    #[test]
    fn facts_fold_team_tokens_and_activity_and_survive_parent_cycles() {
        let agents = BTreeMap::from([
            agent("root", None, v1::AgentState::Waiting),
            agent("lead", Some("root"), v1::AgentState::Running),
            agent("worker", Some("lead"), v1::AgentState::Done),
            agent("a", Some("b"), v1::AgentState::Running),
            agent("b", Some("a"), v1::AgentState::Running),
        ]);
        let usage = BTreeMap::from([(
            "u".to_owned(),
            v1::UsageSample {
                agent_id: "lead".to_owned(),
                input_tokens: 1_000,
                cached_tokens: 2_000,
                output_tokens: 500,
                occurred_at: Some(Default::default()),
                ..Default::default()
            },
        )]);
        let facts = build_facts(&agents, &usage);
        assert_eq!((facts["root"].team_size, facts["root"].team_done), (2, 1));
        assert_eq!(facts["root"].team_running, 1);
        assert_eq!(facts["lead"].tokens, 3_500);
        assert_eq!(facts["lead"].last_used_at, Some(0));
        assert_eq!(facts["a"].team_size, 1);
        assert!(!facts.contains_key("worker"));
    }

    #[test]
    fn a_thread_that_is_not_loaded_keeps_its_latest_line_and_time() {
        let row = |ordinal, text: &str, seconds| v1::TranscriptItem {
            thread_id: "thread".to_owned(),
            ordinal,
            occurred_at: chrono::DateTime::from_timestamp(seconds, 0)
                .map(akort_proto::utc_to_timestamp),
            body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                text: text.to_owned(),
                ..Default::default()
            })),
            ..Default::default()
        };
        let mut snapshot = StoreSnapshot {
            transcript: Arc::new(akort_client::Transcripts::from_iter([
                ("a".to_owned(), row(1, "\n  Ran the tests\nAll green", 9)),
                ("b".to_owned(), row(2, "  ", 5)),
            ])),
            ..Default::default()
        };
        let read = |snapshot: &StoreSnapshot| {
            let facts = ThreadFacts::of(snapshot, "thread");
            (facts.latest_at(), facts.latest_line())
        };
        let expected = (Some(9), Some("Ran the tests".to_owned()));
        assert_eq!(read(&snapshot), expected);
        akort_ui_session::test_support::scale::summarize_threads(&mut snapshot);
        snapshot.transcript = Arc::default();
        assert_eq!(read(&snapshot), expected);
    }

    #[test]
    fn labels_never_invent_values() {
        assert_eq!(age_label(100, 40), None);
        assert_eq!(age_label(0, 240).as_deref(), Some("4m"));
        assert_eq!(age_label(0, 7_300).as_deref(), Some("2h"));
        assert_eq!(compact_tokens(42_300), "42k tok");
        assert_eq!(role_label("tech_lead"), "Tech lead");
        assert_eq!(role_label(""), "Agent");
    }
}
