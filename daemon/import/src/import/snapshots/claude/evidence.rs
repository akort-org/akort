// SPDX-License-Identifier: AGPL-3.0-only
//! Finds which agent of a session launched which, from the transcripts of the possible parents.

use std::collections::{HashMap, HashSet};
use std::io::BufReader;

use serde_json::Value;

use super::head::message_of;
use super::sessions::{Agent, Session, Skipped, agent_key, root_file, root_key};
use crate::import::snapshots::MAX_JSONL_LINE_BYTES;
use crate::import::snapshots::dir::{Dir, read_bounded_line};
use crate::import::snapshots::header::ReadBudget;
use crate::import::snapshots::session::{SessionFile, non_empty_str};
use crate::import::source::content_text;

const MAX_TRANSCRIPT_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Above {
    Unknown,
    Root,
    Agent(usize),
    /// Two transcripts claim the launch.
    Conflict,
}

/// Names the parent of every agent; the session itself where the evidence is missing or conflicts.
pub(super) fn set_parents(
    dir: &Dir,
    session: &mut Session,
    budget: &ReadBudget,
    skipped: &mut Skipped,
) {
    let parents = find_parents(dir, session, budget, skipped);
    for agent in &mut session.agents {
        let parent = parents.get(&agent.head.identity.source_id);
        agent.head.parent = Some(match parent {
            Some(parent) => agent_key(&session.base, parent),
            None => root_key(&session.base),
        });
    }
}

/// The agents launched by another agent, with the id of that one.
fn find_parents(
    dir: &Dir,
    session: &Session,
    budget: &ReadBudget,
    skipped: &mut Skipped,
) -> HashMap<String, String> {
    let sought = Sought::new(&session.agents);
    let count = sought.ids.len();
    if count < 2 {
        return HashMap::new();
    }
    let mut above = vec![Above::Unknown; count];
    let agents = session.agents.iter().map(|agent| {
        let at = sought.by_id[agent.head.identity.source_id.as_str()];
        (Above::Agent(at), agent.rel_path.clone())
    });
    for (from, rel_path) in agents.chain([(Above::Root, root_file(&session.base))]) {
        let mut found = HashSet::new();
        let is_whole = read_launches(dir, &rel_path, &sought, budget, &mut found);
        skipped.transcripts_cut += usize::from(!is_whole);
        for child in found {
            // A forked agent replays its own launch.
            if from == Above::Agent(child) {
                continue;
            }
            above[child] = match above[child] {
                Above::Unknown => from,
                known if known == from => known,
                _ => Above::Conflict,
            };
        }
    }
    for child in cycle_members(&above) {
        above[child] = Above::Conflict;
    }
    let mut parents = HashMap::new();
    for (child, above) in above.into_iter().enumerate() {
        match above {
            Above::Root => {}
            Above::Agent(parent) => {
                parents.insert(sought.ids[child].to_owned(), sought.ids[parent].to_owned());
            }
            Above::Unknown | Above::Conflict => skipped.parents_unknown += 1,
        }
    }
    parents
}

/// The agents whose launch is looked for, by their place in `ids`.
struct Sought<'a> {
    ids: Vec<&'a str>,
    by_id: HashMap<&'a str, usize>,
    by_tool_use: HashMap<&'a str, Vec<usize>>,
}

impl<'a> Sought<'a> {
    fn new(agents: &'a [Agent]) -> Self {
        let mut sought = Self {
            ids: Vec::new(),
            by_id: HashMap::new(),
            by_tool_use: HashMap::new(),
        };
        for agent in agents {
            let id = agent.head.identity.source_id.as_str();
            let at = *sought.by_id.entry(id).or_insert_with(|| {
                sought.ids.push(id);
                sought.ids.len() - 1
            });
            if let Some(tool_use) = agent.tool_use_id.as_deref() {
                sought.by_tool_use.entry(tool_use).or_default().push(at);
            }
        }
        sought
    }
}

/// Adds the agents that this transcript launched, and tells whether all of it was read.
fn read_launches(
    dir: &Dir,
    rel_path: &str,
    sought: &Sought<'_>,
    budget: &ReadBudget,
    found: &mut HashSet<usize>,
) -> bool {
    let Ok(file) = SessionFile::open(dir, rel_path) else {
        return false;
    };
    let allowed = file.len().min(MAX_TRANSCRIPT_BYTES).min(budget.left());
    budget.charge(allowed);
    let Ok(start) = file.head(allowed) else {
        return false;
    };
    let mut is_whole = allowed == file.len();
    let mut reader = BufReader::new(start);
    let mut line = Vec::new();
    let mut launches = HashSet::new();
    loop {
        match read_bounded_line(&mut reader, &mut line, MAX_JSONL_LINE_BYTES) {
            Ok(Some(false)) => {}
            Ok(Some(true)) => {
                is_whole = false;
                continue;
            }
            Ok(None) => return is_whole,
            Err(_) => return false,
        }
        let Ok(text) = std::str::from_utf8(&line) else {
            is_whole = false;
            continue;
        };
        if text.contains("\"tool_use")
            && let Ok(record) = serde_json::from_str::<Value>(text)
        {
            add_launches(&record, sought, &mut launches, found);
        }
    }
}

fn add_launches(
    record: &Value,
    sought: &Sought<'_>,
    launches: &mut HashSet<String>,
    found: &mut HashSet<usize>,
) {
    let blocks = message_of(record).get("content").and_then(Value::as_array);
    let mut results = Vec::new();
    for block in blocks.into_iter().flatten() {
        match block.get("type").and_then(Value::as_str) {
            Some("tool_use") => {
                let Some(id) = non_empty_str(block.get("id")) else {
                    continue;
                };
                found.extend(sought.by_tool_use.get(id).into_iter().flatten());
                let tool = block.get("name").and_then(Value::as_str);
                if matches!(tool, Some("Agent" | "Task")) {
                    launches.insert(id.to_owned());
                }
            }
            Some("tool_result") => results.push(block),
            _ => {}
        }
    }
    // The structured result belongs to the record, so it names an agent only when there is one block.
    let structured = record.get("toolUseResult").filter(|_| results.len() == 1);
    let structured = structured.and_then(|result| non_empty_str(result.get("agentId")));
    for result in results {
        let launch = non_empty_str(result.get("tool_use_id"));
        if !launch.is_some_and(|id| launches.contains(id)) {
            continue;
        }
        let text = content_text(result.get("content"));
        let agent = structured.or_else(|| trailer_agent(&text));
        found.extend(agent.and_then(|id| sought.by_id.get(id)));
    }
}

/// The id in the closing `agentId: <id> (..)` line, which only usage notes may follow; the agent itself
/// may quote such a line anywhere else.
fn trailer_agent(text: &str) -> Option<&str> {
    let mut text = text.trim_end();
    if let Some(usage) = text.strip_suffix("</usage>") {
        text = usage[..usage.rfind("<usage>")?].trim_end();
    }
    let line = text.lines().next_back()?.trim();
    let rest = line.strip_prefix("agentId:")?.trim_start();
    let is_id = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_');
    let end = rest.find(|c: char| !is_id(c)).unwrap_or(rest.len());
    let after = rest[end..].trim_start();
    let is_trailer = end > 0 && (after.is_empty() || after.starts_with('('));
    is_trailer.then(|| &rest[..end])
}

/// The agents that are their own ancestors, which no session would reach.
fn cycle_members(above: &[Above]) -> Vec<usize> {
    let next = |at: usize| match above[at] {
        Above::Agent(parent) => Some(parent),
        _ => None,
    };
    let mut seen_from = vec![None; above.len()];
    let mut members = Vec::new();
    for start in 0..above.len() {
        let mut at = start;
        while seen_from[at].is_none() {
            seen_from[at] = Some(start);
            match next(at) {
                Some(parent) => at = parent,
                None => break,
            }
        }
        // A walk that ends on its own trail, and not at the session, closed a new cycle.
        if seen_from[at] == Some(start) && next(at).is_some() {
            let first = at;
            loop {
                members.push(at);
                match next(at) {
                    Some(parent) if parent != first => at = parent,
                    _ => break,
                }
            }
        }
    }
    members
}
