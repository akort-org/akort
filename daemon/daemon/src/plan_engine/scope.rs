//! Lead scope ledgers (`scope_ledgers`): objective, boundaries and completion criteria per lead.

use akort_proto::v1;
use akort_proto::v1::{IssueCode, ScopeCriterionState};
use prost::Message;
use rusqlite::{Connection, OptionalExtension, params};

use crate::authz::{
    CanonicalRole, canonical_agent_mission, canonical_node_mission, is_same_or_descendant,
};
use crate::error::{DaemonError, Rejection, invalid, issue, not_found, revision_conflict};
use crate::mission::{required, target};
use crate::state::{DaemonState, FailedEntry};
use crate::storage::{Accepted, Decision, Tx};

const MAX_LEDGER_BYTES: usize = 64 * 1024;
/// 300 tokens at 4 bytes per token.
const HEADER_MAX_BYTES: usize = 1200;
const HEADER_ITEM_MAX_BYTES: usize = 240;
const HEADER_TRUNCATED: &str = "- … (truncated; see scope_manage get)";
/// Cap on `LaneInspection.verification.failed_entries`; the total is reported separately.
pub const MAX_INSPECT_FAILED_ENTRIES: usize = 20;
const SCOPE_CRITERIA_OPEN: &str = "scope_criteria_open";
const BLOCKING_FINDING_OPEN: &str = "blocking_finding_open";

struct Ledger {
    revision: u64,
    scope: v1::LeadScope,
}

fn criterion_state(criterion: &v1::ScopeCriterion) -> ScopeCriterionState {
    criterion.state()
}

fn has_open_criteria(scope: &v1::LeadScope) -> bool {
    scope
        .criteria
        .iter()
        .any(|c| criterion_state(c) == ScopeCriterionState::Open)
}

fn decode_ledger(
    mission_id: &str,
    agent_id: &str,
    revision: i64,
    body: &[u8],
    env: &str,
) -> Result<Ledger, DaemonError> {
    let mut scope = v1::LeadScope::decode(body)?;
    let revision = revision as u64;
    scope.mission_id = mission_id.to_owned();
    scope.agent_id = agent_id.to_owned();
    scope.r#ref = Some(v1::Ref {
        kind: "scope_ledgers".to_owned(),
        id: agent_id.to_owned(),
        revision,
        environment_id: env.to_owned(),
    });
    Ok(Ledger { revision, scope })
}

fn read_ledger(
    sql: &Connection,
    env: &str,
    mission_id: &str,
    agent_id: &str,
) -> Result<Option<Ledger>, DaemonError> {
    let row: Option<(i64, Vec<u8>)> = sql
        .query_row(
            "SELECT revision, body FROM scope_ledgers WHERE mission_id = ?1 AND agent_id = ?2",
            params![mission_id, agent_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    row.map(|(revision, body)| decode_ledger(mission_id, agent_id, revision, &body, env))
        .transpose()
}

fn ledger_key(target: &v1::Target) -> Result<(String, String), DaemonError> {
    match (
        target.mission_id.as_deref().filter(|v| !v.is_empty()),
        target.entity_id.as_deref().filter(|v| !v.is_empty()),
    ) {
        (Some(mission), Some(agent)) => Ok((mission.to_owned(), agent.to_owned())),
        _ => Err(invalid().into()),
    }
}

/// `GetScope`: the ledger addressed by `target` (`mission_id` + `agent_id`).
pub fn get_scope(sql: &Connection, target: &v1::Target) -> Result<v1::LeadScope, DaemonError> {
    let (mission_id, agent_id) = ledger_key(target)?;
    read_ledger(sql, &target.environment_id, &mission_id, &agent_id)?
        .map(|ledger| ledger.scope)
        .ok_or_else(|| not_found().into())
}

/// `CheckScopeCriteria`: criteria of the addressed ledger partitioned by state.
pub fn check_scope_criteria(
    sql: &Connection,
    target: &v1::Target,
) -> Result<v1::ScopeCriteriaReport, DaemonError> {
    let scope = get_scope(sql, target)?;
    let mut report = v1::ScopeCriteriaReport::default();
    for criterion in scope.criteria {
        match criterion_state(&criterion) {
            ScopeCriterionState::Open => report.open.push(criterion),
            ScopeCriterionState::Verified => report.verified.push(criterion),
            ScopeCriterionState::Waived => report.waived.push(criterion),
        }
    }
    report.complete = report.open.is_empty();
    Ok(report)
}

/// What the writing actor may do on a ledger.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Standing {
    /// Owner, or a Root agent: may also waive criteria.
    Root,
    /// The ledger's own agent or a coordinator above it.
    Writer,
}

/// Server authz has already scoped the command; this re-derives the writer from daemon state so the decide holds on its own.
/// Decide sees only the principal, so authz (`deny_waiver`) keeps owner-principal paired devices from waiving.
fn standing(state: &DaemonState, actor: &str, lead: &str) -> Result<Standing, Rejection> {
    let Some(agent) = state.tables.agents.get(actor) else {
        return match actor {
            "owner" | "host" => Ok(Standing::Root),
            "" => Err(issue(IssueCode::PermissionDenied)),
            _ => Ok(Standing::Writer),
        };
    };
    if CanonicalRole::parse(&agent.role_key) == Some(CanonicalRole::Root) {
        return Ok(Standing::Root);
    }
    if is_same_or_descendant(state, actor, lead) {
        return Ok(Standing::Writer);
    }
    Err(issue(IssueCode::PermissionDenied))
}

/// Doc 07: a criterion is `verified` only with an `evidence_ref`.
fn has_evidence(criterion: &v1::ScopeCriterion) -> bool {
    criterion
        .evidence_ref
        .as_ref()
        .is_some_and(|evidence| !evidence.kind.is_empty() && !evidence.id.is_empty())
}

/// A ledger may bind only a node of its own mission whose owner lies in the ledger agent's subtree.
fn check_binding(
    state: &DaemonState,
    mission_id: &str,
    agent_id: &str,
    node_id: &str,
) -> Result<(), Rejection> {
    let node = state.get::<v1::PlanNode>(node_id).ok_or_else(not_found)?;
    let same_mission = canonical_node_mission(state, node_id) == Some(mission_id)
        && canonical_agent_mission(state, agent_id) == Some(mission_id);
    if !same_mission || !is_same_or_descendant(state, agent_id, &node.owner) {
        return Err(issue(IssueCode::PermissionDenied));
    }
    Ok(())
}

/// Whether `criteria` waive a criterion or change one `existing` already waived (an identical echo is neither).
fn touches_waiver_in(existing: Option<&v1::LeadScope>, criteria: &[v1::ScopeCriterion]) -> bool {
    criteria.iter().any(|incoming| {
        let current =
            existing.and_then(|scope| scope.criteria.iter().find(|c| c.id == incoming.id));
        current != Some(incoming)
            && (criterion_state(incoming) == ScopeCriterionState::Waived
                || current.is_some_and(|c| criterion_state(c) == ScopeCriterionState::Waived))
    })
}

/// `touches_waiver_in` against the stored ledger addressed by `target`; authz calls this where `ActorKind` is known.
pub fn touches_waiver(
    sql: &Connection,
    env: &str,
    target: &v1::Target,
    criteria: &[v1::ScopeCriterion],
) -> Result<bool, DaemonError> {
    if criteria.is_empty() {
        return Ok(false);
    }
    let existing = match ledger_key(target) {
        Ok((mission_id, agent_id)) => read_ledger(sql, env, &mission_id, &agent_id)?,
        Err(_) => None,
    };
    Ok(touches_waiver_in(
        existing.as_ref().map(|ledger| &ledger.scope),
        criteria,
    ))
}

/// Authz gate for actors without waiver standing; fails closed without a ledger connection.
pub fn deny_waiver(
    sql: Option<&Connection>,
    target: &v1::Target,
    criteria: &[v1::ScopeCriterion],
    message: &'static str,
) -> Result<(), tonic::Status> {
    if criteria.is_empty() {
        return Ok(());
    }
    let touches = sql.map_or(Ok(true), |sql| {
        touches_waiver(sql, &target.environment_id, target, criteria)
    });
    match touches {
        Ok(false) => Ok(()),
        Ok(true) | Err(_) => Err(tonic::Status::permission_denied(message)),
    }
}

fn normalized_criterion(
    mut criterion: v1::ScopeCriterion,
    actor: &str,
) -> Result<v1::ScopeCriterion, Rejection> {
    if criterion.id.is_empty() {
        return Err(invalid());
    }
    let state = criterion_state(&criterion);
    criterion.state = Some(state as i32);
    if state == ScopeCriterionState::Verified && !has_evidence(&criterion) {
        return Err(invalid());
    }
    if state == ScopeCriterionState::Waived {
        if required(criterion.waived_by.as_ref())? != actor {
            return Err(invalid());
        }
        let reason = criterion
            .reason
            .as_deref()
            .map(str::trim)
            .unwrap_or_default();
        if reason.is_empty() {
            return Err(invalid());
        }
        criterion.reason = Some(reason.to_owned());
    } else {
        criterion.waived_by = None;
        criterion.reason = None;
    }
    Ok(criterion)
}

fn apply_patch(
    tx: &Tx,
    (mission_id, agent_id): (&str, &str),
    scope: &mut v1::LeadScope,
    patch: &v1::LeadScopePatch,
    standing: Standing,
) -> Result<(), Rejection> {
    if patch.clear_plan_node_id && patch.plan_node_id.is_some() {
        return Err(invalid());
    }
    if let Some(objective) = &patch.objective {
        scope.objective = objective.clone();
    }
    if patch.clear_plan_node_id {
        scope.plan_node_id = None;
    }
    if let Some(node_id) = &patch.plan_node_id {
        if node_id.is_empty() {
            return Err(invalid());
        }
        check_binding(tx.state(), mission_id, agent_id, node_id)?;
        scope.plan_node_id = Some(node_id.clone());
    }
    if let Some(list) = &patch.in_scope {
        scope.in_scope = list.values.clone();
    }
    if let Some(list) = &patch.non_goals {
        scope.non_goals = list.values.clone();
    }
    if let Some(list) = &patch.locked_decisions {
        scope.locked_decisions = list.values.clone();
    }
    if let Some(list) = &patch.invariants {
        scope.invariants = list.values.clone();
    }
    if standing != Standing::Root && touches_waiver_in(Some(scope), &patch.criteria) {
        return Err(issue(IssueCode::PermissionDenied));
    }
    for incoming in &patch.criteria {
        match scope.criteria.iter_mut().find(|c| c.id == incoming.id) {
            Some(existing) if existing == incoming => {}
            Some(existing) => *existing = normalized_criterion(incoming.clone(), tx.actor)?,
            None => scope
                .criteria
                .push(normalized_criterion(incoming.clone(), tx.actor)?),
        }
    }
    scope
        .wave_journal
        .extend(patch.wave_journal.iter().cloned());
    Ok(())
}

/// `UpdateScope`: CAS on `expected_revision`; only the ledger's lead, its coordinator or Owner write.
pub fn update_scope(tx: &mut Tx, request: &v1::UpdateScopeRequest) -> Decision {
    let target = target(&request.meta)?;
    let (mission_id, agent_id) = ledger_key(target).map_err(|_| invalid())?;
    let patch = request.patch.as_ref().ok_or_else(invalid)?;
    if tx.get::<v1::Agent>(&agent_id).is_none() {
        return Err(not_found());
    }
    let standing = standing(tx.state(), tx.actor, &agent_id)?;
    let existing = read_ledger(tx.sql, tx.env, &mission_id, &agent_id)
        .map_err(|_| issue(IssueCode::Unsupported))?;
    let current = existing.as_ref().map_or(0, |ledger| ledger.revision);
    if request.expected_revision != current {
        return Err(revision_conflict(current));
    }
    let mut scope = existing
        .map(|ledger| ledger.scope)
        .unwrap_or_else(|| v1::LeadScope {
            mission_id: mission_id.clone(),
            agent_id: agent_id.clone(),
            ..Default::default()
        });
    apply_patch(tx, (&mission_id, &agent_id), &mut scope, patch, standing)?;
    let revision = current + 1;
    scope.r#ref = None;
    let body = scope.encode_to_vec();
    if body.len() > MAX_LEDGER_BYTES {
        return Err(invalid());
    }
    let now = tx.now.to_rfc3339();
    let written = if current == 0 {
        tx.sql.execute(
            "INSERT INTO scope_ledgers (mission_id, agent_id, plan_node_id, revision, body, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![mission_id, agent_id, scope.plan_node_id, revision as i64, body, now],
        )
    } else {
        tx.sql.execute(
            "UPDATE scope_ledgers SET plan_node_id = ?3, revision = ?4, body = ?5, updated_at = ?6
             WHERE mission_id = ?1 AND agent_id = ?2 AND revision = ?7",
            params![
                mission_id,
                agent_id,
                scope.plan_node_id,
                revision as i64,
                body,
                now,
                current as i64
            ],
        )
    }
    .map_err(|_| issue(IssueCode::Unsupported))?;
    if written != 1 {
        return Err(revision_conflict(current));
    }
    Ok(Accepted::completed(
        revision,
        Some(tx.make_ref("scope_ledgers", &agent_id, revision)),
    ))
}

/// Gate-core input: `scope_criteria_open` blockers for a node bound to a ledger with OPEN criteria.
/// A ledger whose binding is no longer valid (the lane was reassigned outside its agent's subtree) is ignored.
pub fn completion_gate(
    state: &DaemonState,
    sql: &Connection,
    env: &str,
    node_id: &str,
) -> Result<Vec<v1::Blocker>, DaemonError> {
    let mut stmt = sql.prepare_cached(
        "SELECT mission_id, agent_id, revision, body FROM scope_ledgers WHERE plan_node_id = ?1 ORDER BY mission_id, agent_id",
    )?;
    let rows = stmt.query_map(params![node_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, Vec<u8>>(3)?,
        ))
    })?;
    let mut blockers = Vec::new();
    for row in rows {
        let (mission_id, agent_id, revision, body) = row?;
        if check_binding(state, &mission_id, &agent_id, node_id).is_err() {
            continue;
        }
        let ledger = decode_ledger(&mission_id, &agent_id, revision, &body, env)?;
        if !has_open_criteria(&ledger.scope) {
            continue;
        }
        blockers.push(v1::Blocker {
            r#ref: Some(v1::Ref {
                kind: "blockers".to_owned(),
                id: format!("{node_id}:{SCOPE_CRITERIA_OPEN}:{agent_id}"),
                revision: 0,
                environment_id: env.to_owned(),
            }),
            blocked: Some(v1::Ref {
                kind: "plan_nodes".to_owned(),
                id: node_id.to_owned(),
                revision: 0,
                environment_id: env.to_owned(),
            }),
            blocking: ledger.scope.r#ref,
            reason_code: SCOPE_CRITERIA_OPEN.to_owned(),
        });
    }
    Ok(blockers)
}

fn clip(text: &str, max: usize) -> &str {
    let mut end = max.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn header_lines(scope: &v1::LeadScope) -> Vec<String> {
    let mut lines = Vec::new();
    let mut section = |title: &str, items: Vec<String>| {
        if items.is_empty() {
            return;
        }
        lines.push(format!("{title}:"));
        lines.extend(
            items
                .into_iter()
                .map(|item| format!("- {}", clip(&item, HEADER_ITEM_MAX_BYTES))),
        );
    };
    section("Non-goals", scope.non_goals.clone());
    section("Invariants", scope.invariants.clone());
    section(
        "Locked decisions",
        scope
            .locked_decisions
            .iter()
            .map(|d| match d.adr_ref.as_deref().filter(|r| !r.is_empty()) {
                Some(adr) => format!("{} [{adr}]", d.text),
                None => d.text.clone(),
            })
            .collect(),
    );
    lines
}

/// Spawn-brief header (≤ 300 tokens of non_goals/invariants/locked_decisions) inherited from `parent_agent_id`.
pub fn inheritance_header(
    sql: &Connection,
    parent_agent_id: &str,
) -> Result<Option<String>, DaemonError> {
    let row: Option<(String, i64, Vec<u8>)> = sql
        .query_row(
            "SELECT mission_id, revision, body FROM scope_ledgers WHERE agent_id = ?1 ORDER BY mission_id LIMIT 1",
            params![parent_agent_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((mission_id, revision, body)) = row else {
        return Ok(None);
    };
    let ledger = decode_ledger(&mission_id, parent_agent_id, revision, &body, "")?;
    let lines = header_lines(&ledger.scope);
    if lines.is_empty() {
        return Ok(None);
    }
    let title = "Inherited scope (from your coordinator; do not contradict):";
    let full = lines.iter().map(|l| l.len() + 1).sum::<usize>() + title.len();
    if full <= HEADER_MAX_BYTES {
        return Ok(Some(format!("{title}\n{}", lines.join("\n"))));
    }
    let budget = HEADER_MAX_BYTES - HEADER_TRUNCATED.len() - 1;
    let mut out = title.to_owned();
    for line in &lines {
        if out.len() + 1 + line.len() > budget {
            break;
        }
        out.push('\n');
        out.push_str(line);
    }
    out.push('\n');
    out.push_str(HEADER_TRUNCATED);
    Ok(Some(out))
}

fn verification_entry(entry: &FailedEntry) -> v1::VerificationEntry {
    v1::VerificationEntry {
        path: entry.path.clone(),
        old_mode: entry.old_mode.clone(),
        new_mode: entry.new_mode.clone(),
        change_kind: entry.change_kind.clone(),
        status: Some(entry.status),
        reason: entry.reason.clone(),
    }
}

/// `LaneInspect`: gate, verification, finding counts and review state of one lane; `None` when the lane is unknown.
pub fn lane_inspect(
    state: &DaemonState,
    sql: &Connection,
    env: &str,
    target: &v1::Target,
) -> Result<Option<v1::LaneInspection>, DaemonError> {
    Ok(lane_inspect_with_blockers(state, sql, env, target)?.map(|(inspection, _)| inspection))
}

/// `lane_inspect` plus the gate's blockers, so callers never re-evaluate the gate.
pub fn lane_inspect_with_blockers(
    state: &DaemonState,
    sql: &Connection,
    env: &str,
    target: &v1::Target,
) -> Result<Option<(v1::LaneInspection, Vec<v1::Blocker>)>, DaemonError> {
    let Some(node_id) = target.node_id.as_deref() else {
        return Ok(None);
    };
    let Some(node) = state.get::<v1::PlanNode>(node_id) else {
        return Ok(None);
    };
    let Some((gate, blockers)) = super::lane_gate_with_blockers(state, sql, env, target)? else {
        return Ok(None);
    };
    let meta = state.internal.nodes.get(node_id);
    let verification = meta
        .and_then(|m| m.attestation.as_ref())
        .map(|attestation| v1::LaneVerificationSummary {
            attempt_id: attestation.attempt_id.clone(),
            passed: attestation.passed == Some(true),
            evidence_revision: attestation.evidence_revision,
            failed_entries: attestation
                .failed_entries
                .iter()
                .take(MAX_INSPECT_FAILED_ENTRIES)
                .map(verification_entry)
                .collect(),
            failed_entries_total: attestation
                .failed_entries_total
                .max(attestation.failed_entries.len() as u64),
        });
    let inspection = v1::LaneInspection {
        target: Some(target.clone()),
        gate: Some(gate),
        diffstat: meta
            .and_then(|m| m.attestation.as_ref())
            .and_then(|a| a.diffstat)
            .map(|counts| v1::LaneDiffstat {
                files: counts.files,
                added: counts.added,
                removed: counts.removed,
            }),
        verification,
        untriaged_count: super::untriaged(state, node_id).len() as u64,
        blocking_open_count: blockers
            .iter()
            .filter(|b| b.reason_code == BLOCKING_FINDING_OPEN)
            .count() as u64,
        review_rounds: meta.map_or(0, |m| m.review_rounds),
        verdict: node.verdict,
        reviewed_sha: node.reviewed_sha.clone(),
        adoption: live_plan_adoption(state, sql, node_id)?,
        attestation: None,
    };
    Ok(Some((inspection, blockers)))
}

/// The node's `PlanAdoption` only while `has_live_adoption_with_stamp` holds; `adopted_at` and `dirty_snapshot_ref` have no persisted source yet.
fn live_plan_adoption(
    state: &DaemonState,
    sql: &Connection,
    node_id: &str,
) -> Result<Option<v1::PlanAdoption>, DaemonError> {
    let Some(mission_id) = state.internal.nodes.get(node_id).map(|m| &m.mission_id) else {
        return Ok(None);
    };
    if !super::has_live_adoption_with_stamp(state, sql, mission_id, node_id)? {
        return Ok(None);
    }
    Ok(super::current_adoption(state, node_id).and_then(|record| {
        Some(v1::PlanAdoption {
            agent_id: record.adopted_by.clone()?,
            node_id: node_id.to_owned(),
            adopted_at_sha: record.adopted_at_sha.clone()?,
            dirty_snapshot_ref: None,
            adopted_at: None,
        })
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::at;
    use crate::state::{Attestation, DiffCounts, NodeMeta};
    use crate::storage::run_detached;

    const ENV: &str = "env-test";

    fn state_with_agents() -> DaemonState {
        let mut state = DaemonState::default();
        for (id, parent, role, mission) in [
            ("root-1", None, "root", "m1"),
            ("lead-1", Some("root-1"), "lead", "m1"),
            ("lead-2", Some("root-1"), "lead", "m1"),
            ("impl-1", Some("lead-1"), "implementer", "m1"),
            ("coord-1", Some("root-1"), "sub_coordinator", "m1"),
            ("lead-3", Some("coord-1"), "lead", "m1"),
            ("root-2", None, "root", "m2"),
            ("lead-m2", Some("root-2"), "lead", "m2"),
        ] {
            state.tables.agents.insert(
                id.to_owned(),
                v1::Agent {
                    parent_id: parent.map(str::to_owned),
                    role_key: role.to_owned(),
                    ..Default::default()
                },
            );
            state.internal.agents.insert(
                id.to_owned(),
                crate::state::AgentMeta {
                    mission_id: mission.to_owned(),
                    ..Default::default()
                },
            );
        }
        state
    }

    fn run<R>(state: &mut DaemonState, decide: impl FnOnce(&mut Tx) -> Result<R, Rejection>) -> R {
        run_detached(state, ENV, at(10, 50), decide)
            .expect("detached run")
            .unwrap_or_else(|rejection| panic!("rejected: {rejection:?}"))
    }

    fn target_of(agent: &str) -> v1::Target {
        target_in("m1", agent)
    }

    fn target_in(mission: &str, agent: &str) -> v1::Target {
        v1::Target {
            environment_id: ENV.into(),
            mission_id: Some(mission.into()),
            entity_id: Some(agent.into()),
            ..Default::default()
        }
    }

    fn request(
        agent: &str,
        expected_revision: u64,
        patch: v1::LeadScopePatch,
    ) -> v1::UpdateScopeRequest {
        request_in("m1", agent, expected_revision, patch)
    }

    fn request_in(
        mission: &str,
        agent: &str,
        expected_revision: u64,
        patch: v1::LeadScopePatch,
    ) -> v1::UpdateScopeRequest {
        v1::UpdateScopeRequest {
            meta: Some(v1::CommandMeta {
                target: Some(target_in(mission, agent)),
                ..Default::default()
            }),
            expected_revision,
            patch: Some(patch),
        }
    }

    fn criterion(id: &str, state: ScopeCriterionState) -> v1::ScopeCriterion {
        v1::ScopeCriterion {
            id: id.into(),
            description: format!("criterion {id}"),
            state: Some(state as i32),
            evidence_ref: (state == ScopeCriterionState::Verified).then(|| v1::Ref {
                kind: "artifacts".into(),
                id: format!("evidence-{id}"),
                revision: 1,
                environment_id: ENV.into(),
            }),
            ..Default::default()
        }
    }

    fn criteria_patch(criteria: Vec<v1::ScopeCriterion>) -> v1::LeadScopePatch {
        v1::LeadScopePatch {
            criteria,
            ..Default::default()
        }
    }

    fn code(rejection: impl std::borrow::Borrow<Rejection>) -> Option<IssueCode> {
        rejection.borrow().code()
    }

    fn plan_node(tx: &mut Tx, id: &str) {
        plan_node_in(tx, id, "m1", "lead-1");
    }

    fn plan_node_in(tx: &mut Tx, id: &str, mission: &str, owner: &str) {
        tx.internal().nodes.insert(
            id.to_owned(),
            NodeMeta {
                mission_id: mission.into(),
                ..Default::default()
            },
        );
        tx.put(v1::PlanNode {
            id: id.into(),
            revision: 1,
            owner: owner.into(),
            ..Default::default()
        });
    }

    fn bind(node: &str) -> v1::LeadScopePatch {
        v1::LeadScopePatch {
            plan_node_id: Some(node.into()),
            ..Default::default()
        }
    }

    #[test]
    fn plan_node_binding_stays_inside_the_ledger_agents_mission_and_subtree() {
        let mut state = state_with_agents();
        run(&mut state, |tx| {
            plan_node_in(tx, "node-own", "m1", "lead-1");
            plan_node_in(tx, "node-child", "m1", "impl-1");
            plan_node_in(tx, "node-sibling", "m1", "lead-2");
            plan_node_in(tx, "node-unowned", "m1", "");
            plan_node_in(tx, "node-m2", "m2", "lead-m2");
            plan_node_in(tx, "node-m2-by-m1-owner", "m2", "lead-1");
            for node in [
                "node-sibling",
                "node-unowned",
                "node-m2",
                "node-m2-by-m1-owner",
            ] {
                let denied =
                    update_scope(tx, &request("lead-1", 0, bind(node))).expect_err("foreign node");
                assert_eq!(code(denied), Some(IssueCode::PermissionDenied), "{node}");
            }
            let reverse = update_scope(tx, &request_in("m2", "lead-m2", 0, bind("node-own")))
                .expect_err("m2 lead binds an m1 node");
            assert_eq!(code(reverse), Some(IssueCode::PermissionDenied));
            let missing =
                update_scope(tx, &request("lead-1", 0, bind("nope"))).expect_err("unknown");
            assert_eq!(code(missing), Some(IssueCode::NotFound));
            update_scope(tx, &request("lead-1", 0, bind("node-child")))?;
            update_scope(tx, &request("lead-1", 1, bind("node-own")))?;
            update_scope(tx, &request_in("m2", "lead-m2", 0, bind("node-m2")))?;
            assert_eq!(
                get_scope(tx.sql, &target_of("lead-1"))
                    .expect("scope")
                    .plan_node_id
                    .as_deref(),
                Some("node-own")
            );
            Ok(())
        });
    }

    #[test]
    fn verified_requires_a_non_empty_evidence_ref() {
        let mut state = state_with_agents();
        run(&mut state, |tx| {
            let bare = v1::ScopeCriterion {
                evidence_ref: None,
                ..criterion("c1", ScopeCriterionState::Verified)
            };
            let empty = v1::ScopeCriterion {
                evidence_ref: Some(v1::Ref::default()),
                ..criterion("c1", ScopeCriterionState::Verified)
            };
            for rejected in [bare, empty] {
                let err = update_scope(tx, &request("lead-1", 0, criteria_patch(vec![rejected])))
                    .expect_err("verified without evidence");
                assert_eq!(code(err), Some(IssueCode::InvalidArgument));
            }
            update_scope(
                tx,
                &request(
                    "lead-1",
                    0,
                    criteria_patch(vec![criterion("c1", ScopeCriterionState::Verified)]),
                ),
            )?;
            assert!(
                check_scope_criteria(tx.sql, &target_of("lead-1"))
                    .expect("report")
                    .complete
            );
            Ok(())
        });
    }

    #[test]
    fn ledger_accepts_exactly_64_kib_and_rejects_one_byte_more() {
        let encoded = |n: usize| {
            v1::LeadScope {
                mission_id: "m1".into(),
                agent_id: "lead-1".into(),
                objective: "o".repeat(n),
                ..Default::default()
            }
            .encoded_len()
        };
        let n = (60_000..MAX_LEDGER_BYTES)
            .find(|n| encoded(*n) == MAX_LEDGER_BYTES)
            .expect("an objective length encodes to exactly 64 KiB");
        assert_eq!(encoded(n + 1), MAX_LEDGER_BYTES + 1);
        let mut state = state_with_agents();
        run(&mut state, |tx| {
            let objective = |len: usize| v1::LeadScopePatch {
                objective: Some("o".repeat(len)),
                ..Default::default()
            };
            let over = update_scope(tx, &request("lead-1", 0, objective(n + 1)))
                .expect_err("65,537 bytes");
            assert_eq!(code(over), Some(IssueCode::InvalidArgument));
            update_scope(tx, &request("lead-1", 0, objective(n)))?;
            let stored: i64 = tx
                .sql
                .query_row(
                    "SELECT length(body) FROM scope_ledgers WHERE agent_id = 'lead-1'",
                    [],
                    |row| row.get(0),
                )
                .expect("stored");
            assert_eq!(stored as usize, MAX_LEDGER_BYTES);
            Ok(())
        });
    }

    #[test]
    fn ancestor_coordinator_and_paired_device_may_write() {
        let mut state = state_with_agents();
        run(&mut state, |tx| {
            let objective = |text: &str| v1::LeadScopePatch {
                objective: Some(text.into()),
                ..Default::default()
            };
            tx.actor = "coord-1";
            update_scope(tx, &request("lead-3", 0, objective("from coordinator")))?;
            tx.actor = "paired-device-principal";
            update_scope(tx, &request("lead-3", 1, objective("from device")))?;
            tx.actor = "lead-2";
            let sibling = update_scope(tx, &request("lead-3", 2, objective("sibling")))
                .expect_err("not an ancestor");
            assert_eq!(code(sibling), Some(IssueCode::PermissionDenied));
            let scope = get_scope(tx.sql, &target_of("lead-3")).expect("scope");
            assert_eq!(
                (scope.objective.as_str(), scope.r#ref.expect("ref").revision),
                ("from device", 2)
            );
            Ok(())
        });
    }

    #[test]
    fn update_scope_cas_conflicts_on_stale_revision() {
        let mut state = state_with_agents();
        run(&mut state, |tx| {
            let created = update_scope(
                tx,
                &request(
                    "lead-1",
                    0,
                    v1::LeadScopePatch {
                        objective: Some("ship".into()),
                        ..Default::default()
                    },
                ),
            )?;
            assert_eq!(created.revision, 1);
            let stale = update_scope(tx, &request("lead-1", 0, Default::default()))
                .expect_err("create over existing");
            assert_eq!(code(stale.clone()), Some(IssueCode::RevisionConflict));
            assert_eq!(stale.issue().current_revision, Some(1));
            let missing = update_scope(tx, &request("lead-1", 5, Default::default()))
                .expect_err("future revision");
            assert_eq!(code(missing), Some(IssueCode::RevisionConflict));
            let next = update_scope(tx, &request("lead-1", 1, Default::default()))?;
            assert_eq!(next.revision, 2);
            let scope = get_scope(tx.sql, &target_of("lead-1")).expect("scope");
            assert_eq!(scope.objective, "ship");
            assert_eq!(scope.r#ref.expect("ref").revision, 2);
            let absent = get_scope(tx.sql, &target_of("lead-2")).expect_err("no ledger");
            assert!(matches!(
                absent,
                DaemonError::Rejected(r) if code(&r) == Some(IssueCode::NotFound)
            ));
            Ok(())
        });
    }

    #[test]
    fn waived_requires_root_owner_waiver_and_reason() {
        let mut state = state_with_agents();
        run(&mut state, |tx| {
            update_scope(
                tx,
                &request(
                    "lead-1",
                    0,
                    criteria_patch(vec![criterion("c1", ScopeCriterionState::Open)]),
                ),
            )?;
            let waive = v1::ScopeCriterion {
                waived_by: Some("root-1".into()),
                reason: Some("out of budget".into()),
                ..criterion("c1", ScopeCriterionState::Waived)
            };
            tx.actor = "lead-1";
            let own = update_scope(
                tx,
                &request("lead-1", 1, criteria_patch(vec![waive.clone()])),
            )
            .expect_err("lead cannot waive");
            assert_eq!(code(own), Some(IssueCode::PermissionDenied));
            tx.actor = "lead-2";
            let sibling = update_scope(
                tx,
                &request(
                    "lead-1",
                    1,
                    criteria_patch(vec![criterion("c1", ScopeCriterionState::Verified)]),
                ),
            )
            .expect_err("sibling cannot write");
            assert_eq!(code(sibling), Some(IssueCode::PermissionDenied));
            tx.actor = "root-1";
            let bare = update_scope(
                tx,
                &request(
                    "lead-1",
                    1,
                    criteria_patch(vec![criterion("c1", ScopeCriterionState::Waived)]),
                ),
            )
            .expect_err("waiver needs waived_by and reason");
            assert_eq!(code(bare), Some(IssueCode::InvalidArgument));
            for bad in [
                v1::ScopeCriterion {
                    waived_by: Some("lead-1".into()),
                    ..waive.clone()
                },
                v1::ScopeCriterion {
                    reason: Some(" \t ".into()),
                    ..waive.clone()
                },
            ] {
                let err = update_scope(tx, &request("lead-1", 1, criteria_patch(vec![bad])))
                    .expect_err("spoofed waived_by or blank reason");
                assert_eq!(code(err), Some(IssueCode::InvalidArgument));
            }
            update_scope(tx, &request("lead-1", 1, criteria_patch(vec![waive])))?;
            tx.actor = "lead-1";
            let flip = update_scope(
                tx,
                &request(
                    "lead-1",
                    2,
                    criteria_patch(vec![criterion("c1", ScopeCriterionState::Verified)]),
                ),
            )
            .expect_err("lead cannot undo a waiver");
            assert_eq!(code(flip), Some(IssueCode::PermissionDenied));
            let report = check_scope_criteria(tx.sql, &target_of("lead-1")).expect("report");
            assert!(report.complete);
            assert_eq!(report.waived.len(), 1);
            assert_eq!(report.waived[0].waived_by.as_deref(), Some("root-1"));
            tx.actor = "paired-device-principal";
            let device = update_scope(
                tx,
                &request(
                    "lead-1",
                    2,
                    criteria_patch(vec![criterion("c1", ScopeCriterionState::Open)]),
                ),
            )
            .expect_err("paired device cannot undo a waiver");
            assert_eq!(code(device), Some(IssueCode::PermissionDenied));
            tx.actor = "host";
            update_scope(
                tx,
                &request(
                    "lead-1",
                    2,
                    criteria_patch(vec![criterion("c1", ScopeCriterionState::Open)]),
                ),
            )?;
            let report = check_scope_criteria(tx.sql, &target_of("lead-1")).expect("report");
            assert!(!report.complete);
            assert_eq!(report.open.len(), 1);
            Ok(())
        });
    }

    #[test]
    fn clear_plan_node_id_conflicts_with_plan_node_id() {
        let mut state = state_with_agents();
        run(&mut state, |tx| {
            plan_node(tx, "node-1");
            let both = update_scope(
                tx,
                &request(
                    "lead-1",
                    0,
                    v1::LeadScopePatch {
                        plan_node_id: Some("node-1".into()),
                        clear_plan_node_id: true,
                        ..Default::default()
                    },
                ),
            )
            .expect_err("both set");
            assert_eq!(code(both), Some(IssueCode::InvalidArgument));
            assert!(get_scope(tx.sql, &target_of("lead-1")).is_err());
            update_scope(
                tx,
                &request(
                    "lead-1",
                    0,
                    v1::LeadScopePatch {
                        plan_node_id: Some("node-1".into()),
                        criteria: vec![criterion("c1", ScopeCriterionState::Open)],
                        ..Default::default()
                    },
                ),
            )?;
            assert_eq!(
                completion_gate(tx.state(), tx.sql, ENV, "node-1")
                    .expect("gate")
                    .len(),
                1
            );
            update_scope(
                tx,
                &request(
                    "lead-1",
                    1,
                    v1::LeadScopePatch {
                        clear_plan_node_id: true,
                        ..Default::default()
                    },
                ),
            )?;
            assert!(
                completion_gate(tx.state(), tx.sql, ENV, "node-1")
                    .expect("gate")
                    .is_empty()
            );
            assert_eq!(
                get_scope(tx.sql, &target_of("lead-1"))
                    .expect("scope")
                    .plan_node_id,
                None
            );
            Ok(())
        });
    }

    #[test]
    fn completion_gate_blocks_only_open_criteria_on_the_bound_node() {
        let mut state = state_with_agents();
        run(&mut state, |tx| {
            plan_node(tx, "node-1");
            update_scope(
                tx,
                &request(
                    "lead-1",
                    0,
                    v1::LeadScopePatch {
                        plan_node_id: Some("node-1".into()),
                        criteria: vec![
                            criterion("c1", ScopeCriterionState::Open),
                            criterion("c2", ScopeCriterionState::Verified),
                        ],
                        ..Default::default()
                    },
                ),
            )?;
            let blockers = completion_gate(tx.state(), tx.sql, ENV, "node-1").expect("gate");
            assert_eq!(blockers.len(), 1);
            assert_eq!(blockers[0].reason_code, "scope_criteria_open");
            assert_eq!(blockers[0].blocked.as_ref().expect("blocked").id, "node-1");
            assert!(
                completion_gate(tx.state(), tx.sql, ENV, "node-2")
                    .expect("gate")
                    .is_empty()
            );
            update_scope(
                tx,
                &request(
                    "lead-1",
                    1,
                    criteria_patch(vec![criterion("c1", ScopeCriterionState::Verified)]),
                ),
            )?;
            assert!(
                completion_gate(tx.state(), tx.sql, ENV, "node-1")
                    .expect("gate")
                    .is_empty()
            );
            Ok(())
        });
    }

    #[test]
    fn inheritance_header_is_capped_and_deterministic() {
        let mut state = state_with_agents();
        run(&mut state, |tx| {
            assert_eq!(inheritance_header(tx.sql, "lead-1").expect("none"), None);
            update_scope(
                tx,
                &request(
                    "lead-1",
                    0,
                    v1::LeadScopePatch {
                        non_goals: Some(v1::ScopeStringList {
                            values: vec!["no schema changes".into()],
                        }),
                        locked_decisions: Some(v1::LockedDecisionList {
                            values: vec![v1::LockedDecision {
                                text: "use sqlite".into(),
                                adr_ref: Some("ADR-7".into()),
                            }],
                        }),
                        ..Default::default()
                    },
                ),
            )?;
            let small = inheritance_header(tx.sql, "lead-1")
                .expect("header")
                .expect("some");
            assert!(small.contains("- no schema changes"));
            assert!(small.contains("- use sqlite [ADR-7]"));
            assert!(!small.contains("truncated"));
            update_scope(
                tx,
                &request(
                    "lead-1",
                    1,
                    v1::LeadScopePatch {
                        invariants: Some(v1::ScopeStringList {
                            values: (0..200)
                                .map(|i| format!("invariant {i} é{}", "x".repeat(90)))
                                .collect(),
                        }),
                        ..Default::default()
                    },
                ),
            )?;
            let big = inheritance_header(tx.sql, "lead-1")
                .expect("header")
                .expect("some");
            assert!(big.len() <= HEADER_MAX_BYTES, "{} bytes", big.len());
            assert!(big.ends_with(HEADER_TRUNCATED));
            assert!(big.contains("- no schema changes"));
            assert_eq!(
                Some(big),
                inheritance_header(tx.sql, "lead-1").expect("again")
            );
            Ok(())
        });
    }

    #[test]
    fn lane_inspect_caps_failed_entries_and_reports_lane_state() {
        let mut state = state_with_agents();
        run(&mut state, |tx| {
            plan_node(tx, "node-1");
            tx.internal().nodes.insert(
                "node-1".to_owned(),
                NodeMeta {
                    mission_id: "m1".into(),
                    review_rounds: 2,
                    attestation: Some(Attestation {
                        head_sha: "abc".into(),
                        attempt_id: "node-1@abc".into(),
                        passed: Some(false),
                        evidence_revision: 3,
                        diffstat: Some(DiffCounts {
                            files: 4,
                            added: 30,
                            removed: 7,
                        }),
                        failed_entries: (0..25)
                            .map(|i| FailedEntry {
                                path: format!("f{i}.rs"),
                                status: v1::VerificationEntryStatus::Failed as i32,
                                ..Default::default()
                            })
                            .collect(),
                        failed_entries_total: 31,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            );
            let target = v1::Target {
                environment_id: ENV.into(),
                node_id: Some("node-1".into()),
                ..Default::default()
            };
            let inspected = lane_inspect(tx.state(), tx.sql, ENV, &target)
                .expect("inspect")
                .expect("lane");
            let verification = inspected.verification.expect("verification");
            assert_eq!(
                verification.failed_entries.len(),
                MAX_INSPECT_FAILED_ENTRIES
            );
            assert_eq!(verification.failed_entries_total, 31);
            assert_eq!(verification.failed_entries[0].path, "f0.rs");
            assert_eq!(
                verification.failed_entries[0].status,
                Some(v1::VerificationEntryStatus::Failed as i32)
            );
            assert_eq!(verification.attempt_id, "node-1@abc");
            assert!(!verification.passed);
            assert_eq!(verification.evidence_revision, 3);
            assert_eq!(inspected.review_rounds, 2);
            assert_eq!(
                inspected.diffstat,
                Some(v1::LaneDiffstat {
                    files: 4,
                    added: 30,
                    removed: 7
                })
            );
            assert!(inspected.gate.is_some());
            plan_node(tx, "node-2");
            tx.internal()
                .nodes
                .get_mut("node-2")
                .expect("meta")
                .attestation = Some(Attestation::default());
            let bare = v1::Target {
                node_id: Some("node-2".into()),
                ..target.clone()
            };
            let none = lane_inspect(tx.state(), tx.sql, ENV, &bare)
                .expect("inspect")
                .expect("lane");
            assert!(none.diffstat.is_none());
            let empty = none.verification.expect("v");
            assert!(empty.failed_entries.is_empty());
            assert_eq!(empty.failed_entries_total, 0);
            let unknown = v1::Target {
                node_id: Some("nope".into()),
                ..target
            };
            assert!(
                lane_inspect(tx.state(), tx.sql, ENV, &unknown)
                    .expect("ok")
                    .is_none()
            );
            Ok(())
        });
    }

    #[test]
    fn completion_gate_ignores_a_ledger_whose_lane_was_reassigned_out_of_its_subtree() {
        let mut state = state_with_agents();
        run(&mut state, |tx| {
            plan_node(tx, "node-1");
            update_scope(
                tx,
                &request(
                    "lead-1",
                    0,
                    v1::LeadScopePatch {
                        plan_node_id: Some("node-1".into()),
                        criteria: vec![criterion("c1", ScopeCriterionState::Open)],
                        ..Default::default()
                    },
                ),
            )?;
            let blockers = |tx: &Tx| {
                completion_gate(tx.state(), tx.sql, ENV, "node-1")
                    .expect("gate")
                    .len()
            };
            assert_eq!(blockers(tx), 1);
            let reassign = |tx: &mut Tx, owner: &str| {
                let mut node = tx.get::<v1::PlanNode>("node-1").cloned().expect("node");
                node.owner = owner.into();
                tx.put(node);
            };
            reassign(tx, "lead-2");
            assert_eq!(
                blockers(tx),
                0,
                "the old owner's ledger no longer blocks the lane"
            );
            reassign(tx, "impl-1");
            assert_eq!(blockers(tx), 1, "a child of the ledger agent still counts");
            Ok(())
        });
    }
}
