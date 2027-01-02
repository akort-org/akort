//! What Akort decides about an ask without the owner, in the order that makes the stricter rule win.

use std::path::Path;

use akort_proto::v1::{self, AgentState, RuntimeMode};
use akort_providers::permission::{AskKey, PermissionAsk, ToolEffect, Verdict};
use rusqlite::Connection;

use super::card;
use crate::authz::effective_role_class;
use crate::mission::control::effective_runtime_mode;
use crate::pool::role_is_read_only;
use crate::session::{HandleState, SessionKey, StoreError, load};
use crate::state::{AttemptKey, DaemonState, agent_state, ref_id};
use crate::turn_attachments;

pub(super) const TURN_OVER: &str = "this turn is over";
pub(super) const READ_ONLY: &str = "this role is read-only";
const UNKNOWN_ROLE: &str = "this agent's role cannot be resolved, so it may only read";

pub(super) enum Ruling {
    Settled(Outcome),
    /// Only the owner can decide; the ask came from this session.
    AskOwner(AttemptKey),
}

pub(super) enum Outcome {
    Decided(Verdict),
    /// The ask waits on this open card.
    Card(String),
}

pub(super) fn deny(reason: &str) -> Verdict {
    Verdict::Deny {
        reason: reason.to_owned(),
    }
}

/// Whether every file the ask reads is an attachment Akort wrote for this agent; an ask that names none never is.
pub(super) fn reads_own_files(state_dir: &Path, ask: &PermissionAsk) -> bool {
    ask.effect == ToolEffect::Read
        && !ask.paths.is_empty()
        && ask
            .paths
            .iter()
            .all(|path| turn_attachments::is_own_file(state_dir, &ask.key.agent_id, path))
}

pub(super) fn rule(
    state: &DaemonState,
    sql: &Connection,
    ask: &PermissionAsk,
    own_files: bool,
) -> Result<Ruling, StoreError> {
    let decided = |verdict| Ok(Ruling::Settled(Outcome::Decided(verdict)));
    let Some(session) = fence(state, sql, &ask.key)? else {
        return decided(deny(TURN_OVER));
    };
    if let Some((request, card)) = card::find(state, &ask.key) {
        return Ok(Ruling::Settled(match card::decision(request, &card) {
            Some(verdict) => Outcome::Decided(verdict),
            None => Outcome::Card(ref_id(&request.r#ref)),
        }));
    }
    if ask.effect == ToolEffect::AkortTool {
        return decided(Verdict::Allow);
    }
    if ask.effect != ToolEffect::Read {
        let role = state
            .get::<v1::Agent>(&ask.key.agent_id)
            .and_then(|agent| effective_role_class(sql, &agent.role_key));
        match role {
            None => return decided(deny(UNKNOWN_ROLE)),
            Some(role) if role_is_read_only(role) => return decided(deny(READ_ONLY)),
            Some(_) => {}
        }
    }
    if own_files {
        return decided(Verdict::Allow);
    }
    match effective_runtime_mode(state, &ask.key.agent_id) {
        None | Some(RuntimeMode::FullAccess) => return decided(Verdict::Allow),
        Some(RuntimeMode::ApprovalRequired) => {}
    }
    if card::scope_allowed(state, &ask.key, &session, &ask.tool) {
        return decided(Verdict::Allow);
    }
    Ok(Ruling::AskOwner(session))
}

/// The session the ask came from, if it is live and still runs the ask's attempt for the agent's current turn.
pub(super) fn fence(
    state: &DaemonState,
    sql: &Connection,
    key: &AskKey,
) -> Result<Option<AttemptKey>, StoreError> {
    let ended = matches!(
        state.get::<v1::Agent>(&key.agent_id).and_then(agent_state),
        None | Some(AgentState::Done | AgentState::Failed | AgentState::Stopped)
    );
    let meta = state.internal.agents.get(&key.agent_id);
    // A delivered message becomes the agent's turn only once its row settles, so its attempt may be ahead; after a Stop and a Resume it is behind, or has the generation of another turn.
    let asked = &key.attempt;
    let over = meta.is_none_or(|meta| {
        asked.turn_generation < meta.turn_generation
            || asked.turn_generation == meta.turn_generation && asked.turn_id != meta.turn_id
    });
    let active = meta.and_then(|meta| meta.active_attempt.as_ref());
    let Some(active) = active.filter(|active| !ended && !over && card::is_attempt(active, key))
    else {
        return Ok(None);
    };
    let session = SessionKey {
        agent_id: key.agent_id.clone(),
        harness_key: active.key.harness_key.clone(),
        provider_key: active.key.provider_key.clone(),
        account_key: active.key.account_key.clone(),
    };
    let live = load(sql, &session)?.is_some_and(|handle| {
        handle.state == HandleState::Warm && handle.session_gen == key.session_gen
    });
    Ok(live.then(|| active.key.clone()))
}
