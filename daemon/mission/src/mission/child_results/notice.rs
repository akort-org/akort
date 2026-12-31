//! What a parent is told about an ended child.

use std::fmt::Write;

use akort_daemon_kernel::redact::redact_bearers;
use akort_daemon_kernel::session::SESSION_PROCESS_PREFIX;
use akort_proto::v1;
use akort_proto::v1::AgentState;

use crate::authz::{BuiltInTool, capability_allowed, effective_role_class, role_allowlist};
use crate::error::Rejection;
use crate::mission::completion::rule;
use crate::mission::truncate_utf8;
use crate::state::{TerminalResult, ref_id};
use crate::storage::Tx;

const MAX_TEXT_BYTES: usize = 4 * 1024;
const MAX_WAVE_TEXT_BYTES: usize = 32 * 1024;
const MAX_NAMED: usize = 8;

/// One notice for every result a barrier consumed.
pub(in crate::mission) fn of_wave(
    tx: &Tx,
    parent_id: &str,
    headline: &str,
    results: &[(String, TerminalResult)],
) -> Result<String, Rejection> {
    let limit = MAX_TEXT_BYTES.min(MAX_WAVE_TEXT_BYTES / results.len().max(1));
    let mut notice = headline.to_owned();
    for (agent_id, result) in results {
        notice.push_str("\n\n");
        notice.push_str(&entry(tx, parent_id, agent_id, result, limit)?);
    }
    Ok(notice)
}

/// The notice for a result no barrier delivers.
pub(super) fn direct(
    tx: &Tx,
    parent_id: &str,
    agent_id: &str,
    result: &TerminalResult,
) -> Result<String, Rejection> {
    entry(tx, parent_id, agent_id, result, MAX_TEXT_BYTES)
}

fn entry(
    tx: &Tx,
    parent_id: &str,
    agent_id: &str,
    result: &TerminalResult,
    limit: usize,
) -> Result<String, Rejection> {
    let head = head(tx, agent_id, result)?;
    let mut entry = redact_bearers(&head).into_owned();
    let text = super::stored_text(tx, result);
    if text.is_empty() {
        entry.push_str("\nIt left no closing text.");
        return Ok(entry);
    }
    let shown = truncate_utf8(&text, limit);
    entry.push_str("\nIts closing text:\n");
    entry.push_str(shown);
    if shown.len() < text.len() {
        entry.push_str("\n[The text was cut.");
        if can_read_transcripts(tx, parent_id) {
            let _ = write!(
                entry,
                " Read the rest with akort.subtree_read(action=\"read_transcript\", agent_id=\"{agent_id}\", tail=64)."
            );
        }
        entry.push(']');
    }
    Ok(entry)
}

fn head(tx: &Tx, agent_id: &str, result: &TerminalResult) -> Result<String, Rejection> {
    let agent = tx.get::<v1::Agent>(agent_id).cloned().unwrap_or_default();
    let state = match AgentState::try_from(result.state) {
        Ok(AgentState::Done) => "Done",
        Ok(AgentState::Failed) => "Failed",
        Ok(AgentState::Stopped) => "Stopped",
        _ => "Ended",
    };
    let mut head = format!(
        "{} ({}, agent {agent_id}): {state}",
        agent.title, agent.role_key
    );
    if !rule::has_ended(tx, agent_id) {
        head.push_str(" (earlier result, working again)");
    }
    if let Some(reason) = &result.reason {
        let _ = write!(head, "\nReason: {reason}");
    }
    let meta = tx.internal_ref().agents.get(agent_id);
    let checkout = meta.and_then(|meta| meta.checkout.as_ref());
    if let Some(checkout) = checkout.filter(|checkout| !checkout.branch.is_empty()) {
        let base = checkout.base_sha.as_deref().unwrap_or("not resolved");
        let _ = write!(head, "\nBranch: {}, base commit {base}", checkout.branch);
    }
    let lanes = tx.rows::<v1::PlanNode>().iter();
    for (node_id, node) in lanes
        .filter(|(_, node)| node.owner == agent_id)
        .take(MAX_NAMED)
    {
        let node_meta = tx.internal_ref().nodes.get(node_id);
        let done = match node_meta.is_some_and(|meta| meta.done) {
            true => "done",
            false => "not done",
        };
        let title = node.title.as_deref().unwrap_or_default();
        let _ = write!(head, "\nLane {node_id} {title}: {done}");
    }
    if let Some(running) = still_running(tx, agent_id)? {
        let _ = write!(head, "\nStill running under it: {running}");
    }
    Ok(head)
}

/// The agent's background commands and working descendants; its own session's process is neither.
fn still_running(tx: &Tx, agent_id: &str) -> Result<Option<String>, Rejection> {
    let commands = tx
        .rows::<v1::OwnedProcess>()
        .values()
        .filter(|process| process.agent_id == agent_id)
        .filter(|process| !ref_id(&process.r#ref).starts_with(SESSION_PROCESS_PREFIX))
        .count();
    let mut working = Vec::new();
    for (id, _) in crate::ledger::descendants(tx.state(), agent_id) {
        if id != agent_id && rule::works(tx, &id)? {
            working.push(id);
        }
    }
    let mut running = Vec::new();
    if commands > 0 {
        running.push(format!("{commands} background command(s)"));
    }
    if !working.is_empty() {
        let named = working[..working.len().min(MAX_NAMED)].join(", ");
        let more = match working.len() > MAX_NAMED {
            true => ", ...",
            false => "",
        };
        running.push(format!("{} agent(s): {named}{more}", working.len()));
    }
    Ok((!running.is_empty()).then(|| running.join("; ")))
}

fn can_read_transcripts(tx: &Tx, agent_id: &str) -> bool {
    let Some(agent) = tx.get::<v1::Agent>(agent_id) else {
        return false;
    };
    let allowed = role_allowlist(tx.sql, &agent.role_key);
    effective_role_class(tx.sql, &agent.role_key)
        .is_some_and(|role| capability_allowed(role, allowed.as_deref(), BuiltInTool::SubtreeRead))
}
