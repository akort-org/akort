//! What a pane shows about its agent, read from the snapshot.

use std::borrow::Cow;

use akort_client::{StoreSnapshot, ThreadWindow};

use super::*;
use akort_ui_session::mission_lookup::MissionLookup;

pub(super) struct PaneModel {
    pub(super) id: String,
    pub(super) thread_id: String,
    pub(super) title: String,
    pub(super) role_key: String,
    pub(super) harness_account: String,
    pub(super) steer_label: &'static str,
    pub(super) state: AgentState,
    pub(super) reconnecting_attempt: Option<u32>,
    pub(super) stage: String,
    pub(super) snippet: Option<String>,
    pub(super) thoughts: Option<String>,
    pub(super) command_chip: Option<String>,
}

/// `DesktopSession::mission_id_for_agent` for many agents: the missions are indexed once.
struct AgentMissions<'a> {
    shown: MissionLookup<'a>,
    store: &'a StoreSnapshot,
    /// Built for the first agent that `shown` cannot place.
    newest: Option<MissionLookup<'a>>,
    active: &'a str,
}

impl<'a> AgentMissions<'a> {
    fn new(session: &'a DesktopSession, store: &'a StoreSnapshot) -> Self {
        Self {
            shown: MissionLookup::new(&session.snapshot),
            store,
            newest: None,
            active: &session.active_mission_id,
        }
    }

    fn of(&mut self, agent_id: &'a str) -> &'a str {
        if let Some(mission) = self.shown.mission_of(agent_id) {
            return mission;
        }
        let store = self.store;
        let newest = self.newest.get_or_insert_with(|| MissionLookup::new(store));
        newest.mission_of(agent_id).unwrap_or(self.active)
    }
}

pub(super) fn steer_mode_label(state: AgentState) -> &'static str {
    match state {
        AgentState::Running | AgentState::NeedsYou | AgentState::Waiting => "Live steer",
        AgentState::Queued | AgentState::Done | AgentState::Stopped | AgentState::Failed => {
            "Restart & steer"
        }
    }
}

fn resolve_harness_account(session: &DesktopSession, agent: &v1::Agent, agent_id: &str) -> String {
    let pin = agent
        .pin_ref
        .as_ref()
        .and_then(|r| session.snapshot.pins.get(&r.id))
        .or_else(|| session.snapshot.pins.get(agent_id))
        .or_else(|| {
            session
                .snapshot
                .pins
                .values()
                .find(|pin| pin.agent_id == agent_id)
        });
    if let Some(pin) = pin {
        if let Some(account) = session.snapshot.accounts.get(&pin.account_key) {
            let harness = session
                .snapshot
                .harnesses
                .get(&account.harness_key)
                .map(|h| h.label.as_str())
                .filter(|label| !label.is_empty())
                .unwrap_or_else(|| display_harness(&account.harness_key, &pin.account_key));
            if !account.label.trim().is_empty() {
                return format!("{harness} · {}", account.label);
            }
            return harness.to_owned();
        }
        if !pin.account_key.trim().is_empty() {
            return pin.account_key.clone();
        }
        if let Some(route) = pin.route.as_ref() {
            if !route.model_key.trim().is_empty() {
                return route.model_key.clone();
            }
            if !route.harness_key.trim().is_empty() {
                return route.harness_key.clone();
            }
        }
    }
    "Unassigned route".to_owned()
}

fn display_harness<'a>(harness_key: &'a str, account_key: &'a str) -> &'a str {
    let key = if !harness_key.trim().is_empty() {
        harness_key
    } else {
        account_key
    };
    if key.starts_with("claude") {
        "Claude"
    } else if key.starts_with("opencode") {
        "OpenCode"
    } else if key.starts_with("antigravity") {
        "Antigravity"
    } else if key.starts_with("local") {
        "Local /v1"
    } else if key.starts_with("codex") {
        "Codex"
    } else if !key.trim().is_empty() {
        key
    } else {
        "Unassigned"
    }
}

fn stage_label(stage_ref: Option<&v1::Ref>) -> String {
    let Some(r) = stage_ref else {
        return "Unstaged".to_owned();
    };
    let tail = r.id.rsplit('-').next().unwrap_or("");
    let mut chars = tail.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => "Unstaged".to_owned(),
    }
}

/// Activity notes older than this many rows from the end of the thread are not worth a pane's space.
pub(super) const THOUGHT_NOTE_ROWS: usize = 64;

pub(super) fn latest_thought_notes(window: &ThreadWindow) -> Option<String> {
    let newest = window.rows().rev().take(THOUGHT_NOTE_ROWS);
    newest
        .filter_map(|item| item.body.as_ref())
        .find_map(|body| match body {
            v1::transcript_item::Body::Marker(marker) if !marker.label.trim().is_empty() => {
                Some(marker.label.clone())
            }
            v1::transcript_item::Body::Tool(tool) if !tool.summary.trim().is_empty() => {
                Some(format!("{} · {}", tool.tool_key, tool.summary))
            }
            _ => None,
        })
}

fn pane_activity_chip(session: &DesktopSession, thread_id: &str, tools: usize) -> Option<String> {
    let queued_count = session
        .snapshot
        .queue
        .values()
        .filter(|item| item.thread_id == thread_id)
        .count();
    let tool_word = if tools == 1 { "tool" } else { "tools" };
    match (tools, queued_count) {
        (0, 0) => None,
        (t, 0) => Some(format!("{t} {tool_word}")),
        (0, q) => Some(format!("{q} queued")),
        (t, q) => Some(format!("{t} {tool_word} · {q} queued")),
    }
}

pub(super) fn filter_pinned_ids_for_thread<'a>(
    pinned_ids: &'a [String],
    mission_id: &str,
    mut mission_of: impl FnMut(&'a str) -> String,
) -> Vec<String> {
    pinned_ids
        .iter()
        .filter(|id| mission_of(id.as_str()) == mission_id)
        .take(MAX_GRID_PINS)
        .cloned()
        .collect()
}

pub(super) fn build_pane_models(session: &DesktopSession, mission_id: &str) -> Vec<PaneModel> {
    if mission_id.is_empty() || session.snapshot.agents.is_empty() {
        return Vec::new();
    }
    let store = session.store.snapshot();
    let mut missions = AgentMissions::new(session, &store);
    let ids = filter_pinned_ids_for_thread(&session.pinned_grid_ids, mission_id, |id| {
        missions.of(id).to_owned()
    });
    ids.into_iter()
        .filter_map(|id| {
            let agent = session.agent(&id)?;
            let title = if agent.title.trim().is_empty() {
                id.clone()
            } else {
                agent.title.clone()
            };
            let role_key = if agent.role_key.trim().is_empty() {
                "worker".to_owned()
            } else {
                agent.role_key.clone()
            };
            let state = DesktopSession::agent_state(agent).unwrap_or(AgentState::Waiting);
            let reconnecting_attempt = theme::reconnecting_overlay(state, agent.overlay.as_ref())
                .map(|_| agent.overlay.as_ref().map_or(1, |o| o.attempt));
            let thread_id = agent.thread_id.clone();
            let window = session.snapshot.transcript.thread(&thread_id);
            let snippet = window
                .and_then(|window| window.latest_line())
                .map(Cow::into_owned);
            let thoughts = window.and_then(|window| latest_thought_notes(window));
            let tools = window.map_or(0, |window| window.tool_count());
            let command_chip = pane_activity_chip(session, &thread_id, tools);
            let steer_label = steer_mode_label(state);
            Some(PaneModel {
                harness_account: resolve_harness_account(session, agent, &id),
                stage: stage_label(agent.stage_ref.as_ref()),
                snippet,
                thoughts,
                command_chip,
                id,
                thread_id,
                title,
                role_key,
                steer_label,
                state,
                reconnecting_attempt,
            })
        })
        .collect()
}

pub(super) fn next_unpinned_agent(session: &DesktopSession, mission_id: &str) -> Option<String> {
    if mission_id.is_empty() {
        return None;
    }
    let store = session.store.snapshot();
    let mut missions = AgentMissions::new(session, &store);
    let mut ids = session.snapshot.agents.keys();
    ids.find(|id| !session.pinned_grid_ids.contains(*id) && missions.of(id) == mission_id)
        .cloned()
}

pub(super) fn thread_agent_ids(session: &DesktopSession, mission_id: &str) -> Vec<String> {
    if mission_id.is_empty() {
        return Vec::new();
    }
    let store = session.store.snapshot();
    let mut missions = AgentMissions::new(session, &store);
    let ids = session.snapshot.agents.keys();
    ids.filter(|id| missions.of(id) == mission_id)
        .take(MAX_GRID_PINS)
        .cloned()
        .collect()
}
