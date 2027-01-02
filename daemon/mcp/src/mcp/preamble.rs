use std::collections::BTreeSet;

use akort_daemon_authz::authz::{self, CanonicalRole};
use akort_daemon_mission::mission::rotation;
use akort_proto::v1;
use akort_proto::v1::event::Change;
use rusqlite::{OptionalExtension, params};

use crate::daemon::AkortDaemon;
pub use crate::docs::hints::{DocHint, DocHintSource, DocKind, NoDocHints};
use crate::mcp::McpError;
use crate::mcp::advisories::ADVISORY_MARKER_PREFIX;
use crate::mcp::catalog::{McpTool, tool_access};
use crate::state::{DaemonState, ref_id};
use crate::storage::{EventPage, LogBounds, LoggedEvent, log_bounds, read_events};
use crate::stream::EventScope;
pub use crate::tokens::{MAX_DELTA_PREAMBLE_TOKENS, MAX_SECTION_BYTES, estimate_tokens};
pub(crate) use crate::tokens::{PROSE_BYTES_PER_TOKEN, TokenMeter};

mod builder;
mod delta;
#[cfg(test)]
mod tests;

pub use builder::DeltaPreambleBuilder;
const ROTATION_SEED_LABEL_PREFIX: &str = "rotation_seed:";
pub const HARD_SECTION_LIMIT_BYTES: usize = 4_000;
pub const TARGET_DELTA_PREAMBLE_TOKENS: usize = 256;
/// Byte ceiling implied by the pessimistic estimator: no byte costs less than half a token.
pub const MAX_DELTA_PREAMBLE_BYTES: usize = MAX_DELTA_PREAMBLE_TOKENS * PROSE_BYTES_PER_TOKEN;

const DEFAULT_MAX_CURSOR_LAG: u64 = 4_096;
const MAX_EVENT_LINE_BYTES: usize = 160;
const MAX_ADVISORY_LINE_BYTES: usize = 360;
const EVENT_SCAN_PAGE_SIZE: usize = 512;
pub const MAX_DOC_HINT_TOKENS: usize = 60;

/// Renders at most `MAX_DOC_HINT_TOKENS`, invariants first and tagged explicitly; empty when no hints fit.
pub fn render_doc_hints(hints: &[DocHint]) -> String {
    let mut ordered: Vec<&DocHint> = hints.iter().collect();
    ordered.sort_by_key(|hint| (hint.kind != DocKind::Invariant, hint.id.as_str()));
    let mut out = String::new();
    let mut meter = TokenMeter::default();
    for hint in ordered {
        let tag = if hint.kind == DocKind::Invariant {
            "[kind=invariant] "
        } else {
            ""
        };
        let sep = if out.is_empty() { "" } else { "\n" };
        let full = format!("{sep}- {tag}{} — {}", hint.id, hint.summary);
        let minimal = format!("{sep}- {tag}{}", hint.id);
        let Some(piece) = [full, minimal]
            .into_iter()
            .find(|piece| meter.with(piece).tokens() <= MAX_DOC_HINT_TOKENS)
        else {
            break;
        };
        meter.push(&piece);
        out.push_str(&piece);
    }
    out
}

fn truncate_utf8(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    &input[..end]
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstructionSection {
    pub id: String,
    pub title: String,
    pub body: String,
    pub is_static: bool,
}

impl InstructionSection {
    pub fn render(&self) -> String {
        format!("## {}\n{}", self.title, self.body)
    }

    pub fn byte_len(&self) -> usize {
        3 + self.title.len() + 1 + self.body.len()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageSpecSummary {
    pub stage_id: String,
    pub ordinal: u64,
    pub name: String,
    pub checks: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoleInstructionContext {
    pub mission_id: String,
    pub agent_id: String,
    pub thread_id: String,
    pub depth: u32,
    pub worktree_path: Option<String>,
    pub owned_files: Vec<String>,
    pub interaction_mode: Option<&'static str>,
    pub stages: Vec<StageSpecSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleInstructions {
    pub role: CanonicalRole,
    pub sections: Vec<InstructionSection>,
}

impl RoleInstructions {
    pub fn with_session_context(&self, ctx: &RoleInstructionContext) -> Self {
        let mut sections = self.sections.clone();

        let mut id_lines = vec![
            format!("mission_id: {}", ctx.mission_id),
            format!("agent_id: {}", ctx.agent_id),
            format!("thread_id: {}", ctx.thread_id),
            format!("depth: {}", ctx.depth),
        ];
        if let Some(worktree) = ctx.worktree_path.as_deref().filter(|p| !p.is_empty()) {
            id_lines.push(format!("worktree_path: {worktree}"));
        }
        if let Some(mode) = ctx.interaction_mode {
            id_lines.push(format!("workflow_mode: {mode}"));
        }
        push_bounded_sections(
            &mut sections,
            "session_identity",
            "Session Identity",
            &id_lines.join("\n"),
            false,
        );

        if !ctx.owned_files.is_empty() {
            let body = ctx
                .owned_files
                .iter()
                .map(|path| format!("- {path}"))
                .collect::<Vec<_>>()
                .join("\n");
            push_bounded_sections(&mut sections, "owned_files", "Owned Files", &body, false);
        }

        if !ctx.stages.is_empty() {
            let body = ctx
                .stages
                .iter()
                .map(|stage| {
                    let checks = if stage.checks.is_empty() {
                        "none".to_owned()
                    } else {
                        stage.checks.join(", ")
                    };
                    format!(
                        "{}. {} ({}) [checks: {}]",
                        stage.ordinal, stage.name, stage.stage_id, checks
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            push_bounded_sections(&mut sections, "stages", "Stage Manifest", &body, false);
        }

        Self {
            role: self.role,
            sections,
        }
    }

    /// Turn-1 assembly: session context plus doc pointers for the session's owned files.
    pub fn for_turn_one(&self, ctx: &RoleInstructionContext, docs: &dyn DocHintSource) -> Self {
        self.with_session_context(ctx)
            .with_doc_hints(&docs.matching_doc_ids(&ctx.agent_id, &ctx.owned_files))
    }

    /// Turn-1 `matching_doc_ids` pointer section; adds nothing when no docs match.
    pub fn with_doc_hints(&self, hints: &[DocHint]) -> Self {
        let mut sections = self.sections.clone();
        let body = render_doc_hints(hints);
        if !body.is_empty() {
            push_bounded_sections(
                &mut sections,
                "matching_doc_ids",
                "Matching Docs",
                &body,
                false,
            );
        }
        Self {
            role: self.role,
            sections,
        }
    }

    pub fn static_prefix(&self) -> String {
        self.sections
            .iter()
            .filter(|section| section.is_static)
            .map(InstructionSection::render)
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    pub fn render(&self) -> String {
        self.sections
            .iter()
            .map(InstructionSection::render)
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    pub fn verify_bounds(&self) -> Result<(), McpError> {
        let mut seen_dynamic = false;
        for section in &self.sections {
            if section.is_static && seen_dynamic {
                return Err(McpError::Internal(format!(
                    "static section {:?} placed after dynamic section",
                    section.id
                )));
            }
            if !section.is_static {
                seen_dynamic = true;
            }
            let len = section.byte_len();
            if len > MAX_SECTION_BYTES || len >= HARD_SECTION_LIMIT_BYTES {
                return Err(McpError::Internal(format!(
                    "section {:?} length {len} exceeds bound {MAX_SECTION_BYTES}",
                    section.id
                )));
            }
        }
        Ok(())
    }
}

fn push_bounded_sections(
    out: &mut Vec<InstructionSection>,
    base_id: &str,
    base_title: &str,
    body: &str,
    is_static: bool,
) {
    let single_overhead = 3 + base_title.len() + 1;
    if single_overhead + body.len() <= MAX_SECTION_BYTES {
        out.push(InstructionSection {
            id: base_id.to_owned(),
            title: base_title.to_owned(),
            body: body.to_owned(),
            is_static,
        });
        return;
    }

    let mut part = 1usize;
    let mut current = String::new();
    let max_body_for = |part_num: usize| {
        let title_len = base_title.len() + format!(" (part {part_num})").len();
        MAX_SECTION_BYTES.saturating_sub(3 + title_len + 1)
    };

    for raw_line in body.lines() {
        let mut remainder = raw_line;
        loop {
            let limit = max_body_for(part);
            let sep = usize::from(!current.is_empty());
            if current.len() + sep + remainder.len() <= limit {
                if sep == 1 {
                    current.push('\n');
                }
                current.push_str(remainder);
                break;
            }
            if !current.is_empty() {
                out.push(InstructionSection {
                    id: format!("{base_id}_{part}"),
                    title: format!("{base_title} (part {part})"),
                    body: std::mem::take(&mut current),
                    is_static,
                });
                part += 1;
                continue;
            }
            let chunk = truncate_utf8(remainder, limit);
            if chunk.is_empty() {
                break;
            }
            out.push(InstructionSection {
                id: format!("{base_id}_{part}"),
                title: format!("{base_title} (part {part})"),
                body: chunk.to_owned(),
                is_static,
            });
            remainder = &remainder[chunk.len()..];
            part += 1;
            if remainder.is_empty() {
                break;
            }
        }
    }

    if !current.is_empty() {
        out.push(InstructionSection {
            id: format!("{base_id}_{part}"),
            title: format!("{base_title} (part {part})"),
            body: current,
            is_static,
        });
    }
}

/// True for every program, whether its own question tool is switched off or not.
fn asking_rule(role: CanonicalRole) -> &'static str {
    match tool_access(role, McpTool::AskParent) {
        Some(_) => {
            "Ask with akort.ask_parent only; a question through your program's own tool reaches nobody."
        }
        None => {
            "Ask the owner in your reply; a question through your program's own tool reaches nobody."
        }
    }
}

fn shared_protocol_rules(role: CanonicalRole) -> &'static str {
    match role {
        CanonicalRole::Lead => {
            "Use only authorized akort.* MCP tools; stay inside your mission, lane, and granted file locks.\n\
             Bind stage evidence to each check's expected_kind (or waive honestly via waive_reason if authorized).\n\
             On spilled=true, inspect preview first and read chunks only if needed. Keep disjoint lanes parallel; keep final chat replies brief (no arrow chains or edge lists).\n\
             Results and questions arrive as system messages: end your turn instead of polling for them.\n\
             On akort.implement, list ONLY exact named owned_files (never invent unmentioned test/helper paths) and ALWAYS omit wave_id unless opened via akort.wave_manage(open) (never pass a lane/node id).\n\
             Spawned children run after your turn ends. Calling akort.lane_complete(mark_done) is the server turn-close gate (separate server verification/review gates enforce quality before landing—always call mark_done after lane_verify even while children/verify are queued); on a stage_check_unmet nudge, NEVER wait for spawned children—immediately call akort.stage_update(check_id, expected_revision, waive_reason='delegated; closing lead handoff') (or expected_kind ref) and retry akort.lane_complete(mark_done) in the same turn."
        }
        CanonicalRole::Root | CanonicalRole::SubCoordinator => {
            "Use only authorized akort.* MCP tools; stay inside your mission, lane, and granted file locks.\n\
             Bind stage evidence to each check's expected_kind (or waive honestly via waive_reason if authorized).\n\
             On spilled=true, inspect preview first and read chunks only if needed. Keep disjoint lanes parallel; keep final chat replies brief (no arrow chains or edge lists).\n\
             Results and questions arrive as system messages: end your turn instead of polling for them.\n\
             Spawned children run after your turn ends. Calling akort.lane_complete(mark_done) is the server turn-close gate; on a stage_check_unmet nudge, NEVER wait for spawned children—call akort.stage_update(waive_reason='delegated; closing handoff') and retry akort.lane_complete(mark_done) now."
        }
        _ => {
            "Use only authorized akort.* MCP tools; stay inside your mission, lane, and granted file locks.\n\
             Bind stage evidence to each check's expected_kind (or waive honestly via waive_reason if authorized).\n\
             On spilled=true, inspect preview first and read chunks only if needed."
        }
    }
}

fn role_contract_rules(role: CanonicalRole) -> &'static str {
    match role {
        CanonicalRole::Root => {
            "Role: root coordinator. Own plan integrity, structural deltas, watchers, cross-lead coordination.\n\
             Slice: thin seam -> disjoint parallel fan-out -> thin wire-up -> build/review (never >8 files or >2 top-level modules; never serialize disjoint work). One-shot multi-node DAGs via plan_manage(action=\"commit_dag\").\n\
             akort.plan_manage is sole plan truth: no static HTML/Mermaid; never infodump the full DAG into chat.\n\
             Require nonempty ordered stage manifests on delegations. Triage all findings (never defer P0/bypass gates); fix systemic root causes."
        }
        CanonicalRole::SubCoordinator => {
            "Role: sub_coordinator (multi-system epic). Dispatch leads via spawn_lead; reconcile seams/contracts/docs; edit/complete only own subtree; wake parent once with final report.\n\
             Initialize Project Docs: (1) akort.research once (no subtree_read poll), (2) akort.wave_manage(open) WITHOUT expected_count -> one akort.spawn_lead(wave_id) per core system -> akort.wave_manage(seal, wave_id) -> immediately in the same turn call akort.docs(upsert, id=\"overview\", kind=\"overview\", title=\"...\", summary=\"...\", body=\"...\", rel_path=\"overview.md\", expected_revision=0) (no frontmatter; don't wait for leads); never spawn_lead before research, overview before seal, or spawn_coordinator.\n\
             Slice: thin seam -> disjoint parallel fan-out -> thin wire-up -> build/review (never >8 files or >2 top-level modules; never serialize disjoint work). One-shot multi-node DAGs via plan_manage(action=\"commit_dag\").\n\
             akort.plan_manage is sole plan truth: no static HTML/Mermaid; never infodump the full DAG into chat."
        }
        CanonicalRole::Lead => {
            "Role: lead. Hold file locks/seam contracts; escalate mission-level structural changes/blocked decisions.\n\
             Thin seam->disjoint parallel fan-out->thin wire-up->build/review (no >8 files/>2 top-level modules;never serialize disjoint work).\n\
             One-shot DAGs:akort.plan_manage(action=\"commit_dag\")=sole plan truth(no static HTML/Mermaid;never infodump the full DAG into chat).owned_files:ONLY exact named paths.\n\
             root-cause fixes/full invariant class+production-helper proofs.\n\
             Pre-impl:lane_inspect->stage_update(evidence_ref|waive_reason) ONLY delegation check(never pre-satisfy completion checks)->implement->mark_done(node_id)(NO subtree_read);stage_check_unmet nudge DON'T STOP:stage_update&retry mark_done.\n\
             Delta(no ask_parent/research):list_findings->finding_manage(triage,omit assignee)->lane_inspect->implement immediately.\n\
             Rotated?LeadScope(no ask_parent/update/implement;<=2 subtree_read): ONLY scope_manage(check_criteria)->lane_verify(verify,node_id)->scope_manage(check_criteria).\n\
             On lead_delegation_nudge, same turn run ALL 3: implement(even if spawned)->lane_verify(verify,node_id)->lane_complete(mark_done,node_id)(no escalate)."
        }
        CanonicalRole::Implementer => {
            "Role: implementer. Stay within granted file locks and contracts.\n\
             Before summarizing/editing, call akort.docs(for_files) followed by bounded akort.docs(read).\n\
             If a task needs an edit outside your granted file locks, ask parent FIRST via akort.ask_parent (BEFORE any lease_manage/run_tests; question required, no request_id), then immediately run non-blocked lease/build work in the same turn.\n\
             Always wrap shared-resource work (e.g. cargo-target-slot) in akort.lease_manage acquire -> release (omit holder_id; never acquire before ask_parent when a file grant is needed). Release via akort.lease_manage(release, lease_id) in the SAME turn (with fence) — never leave a lease held at turn end.\n\
             Fix root causes across the full invariant class with production-helper tests; never resolve untriaged findings."
        }
        CanonicalRole::HighReasoningImplementer => {
            "Role: high_reasoning_implementer. Solve complex architecture/concurrency/seam tasks in lane; publish versioned contracts only on assigned seam node. Fix root causes across full invariant class with production-helper proofs; escalate cross-lane scope."
        }
        CanonicalRole::Fanout => {
            "Role: fanout coordinator. Open/seal waves under own agent_id; spawn only mechanical leaf workers (no nested leads/coordinators); seal once queued; report aggregated outcomes via subtree_read/wave_manage."
        }
        CanonicalRole::Researcher => {
            "Role: researcher (read-only). Investigate code/plan/contracts/PRs without mutating state; cite exact paths/lines/evidence.\n\
             As speccer, design one-shot multi-node DAGs for a coordinator/lead to submit via plan_manage(action=\"commit_dag\") (do not call commit_dag yourself): thin seam -> disjoint parallel fan-out -> thin wire-up -> build/review (never >8 files or >2 top-level modules; never serialize disjoint work).\n\
             akort.plan_manage is sole plan truth: no static HTML/Mermaid; never infodump the full DAG into chat.\n\
             Report concisely via stage_update or ask_parent."
        }
        CanonicalRole::Reviewer => {
            "Role: reviewer. Submit verdicts ONLY via akort.review_submit (zero prose-only verdicts): P0/P1 in blocking_findings (never P2); non-blocking/test gaps in follow_ups (kind: test_gap/correctness_edge/invariant/cleanup); anchors<=8. Call plan_manage(validate) with {action:\"validate\"} only (no repo_id). Set review_submit.node_id to reviewed lane id (never mission id).\n\
             R1: inspect callers, errors, teardown, invariants (if findings are already supplied in the prompt and no diff tool is available, call akort.review_submit directly instead of ask_parent). R2+: scope-freeze (block only on unclosed prior findings, fix regressions, P0 hazards). Handoff after 3-use slot cap: scoped tail-verify."
        }
        CanonicalRole::SpecReviewer => {
            "Role: spec_reviewer. Audit specs/plans ONLY via akort.review_submit (zero prose-only verdicts): P0/P1 in blocking_findings (never P2); non-blocking in follow_ups (kind: test_gap/correctness_edge/invariant/cleanup); anchors<=8. Flag monolithic lanes (>8 files or >2 top-level modules) and unnecessary serial chains as P1 blocking_findings. Call plan_manage(validate) with {action:\"validate\"} only (no repo_id). Set review_submit.node_id to reviewed lane id (never mission id).\n\
             R1: verify invariants/failure modes. R2+: scope-freeze. After review_submit, reply in 1-2 short plain sentences with NO arrow chains (->) or edge lists."
        }
        CanonicalRole::Tester => {
            "Role: tester. Verify lanes and run tests under leases with bound evidence; confirm regression tests call production helpers and fail without fix; escalate blockers via ask_parent."
        }
        CanonicalRole::Watcher => {
            "Role: watcher (read-only). Run quiet-first checks; zero notifications when unchanged. Use watcher_notify with deterministic trigger_key & idempotency key only for owner-actionable changes."
        }
    }
}

const RED_FIRST_RULE: &str = "Red-first TDD: write/run a failing test before editing production code; never prove test sensitivity afterwards by reverting, mutating or toggling production/shared files; keep fixes minimal.";

fn red_first_rules(role: CanonicalRole) -> Option<[&'static str; 2]> {
    let tail = match role {
        CanonicalRole::Lead => "red_before_green optional (omit on docs-only or no-test lanes).",
        CanonicalRole::Implementer | CanonicalRole::HighReasoningImplementer => {
            "Run the failing test as your VERY FIRST shell command (never Bash ls/cat/echo/for first; use file-read tools), observe failure, apply minimal fix, re-run green; attach red_before_green to mark_done when a test exists (omit on docs-only or no-test lanes)."
        }
        CanonicalRole::Tester => {
            "Check red_before_green when mark_done carries it; never revert production code to watch a test fail."
        }
        CanonicalRole::Reviewer => {
            "Read the red_before_green evidence instead of re-creating failures."
        }
        _ => return None,
    };
    Some([RED_FIRST_RULE, tail])
}

pub fn build_role_instructions(role: CanonicalRole) -> RoleInstructions {
    let mut sections = Vec::with_capacity(2);

    push_bounded_sections(
        &mut sections,
        "shared_protocol",
        "Akort Shared Protocol",
        &format!("{}\n{}", shared_protocol_rules(role), asking_rule(role)),
        true,
    );

    let mut contract = role_contract_rules(role).to_owned();
    for rule in red_first_rules(role).into_iter().flatten() {
        contract.push('\n');
        contract.push_str(rule);
    }
    push_bounded_sections(
        &mut sections,
        "role_contract",
        &format!("Role Contract ({})", role.as_str()),
        &contract,
        true,
    );

    RoleInstructions { role, sections }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DeltaCursorState {
    pub critical_cursor_seq: u64,
    pub normal_cursor_seq: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingDeltaCursors {
    pub critical_cursor_seq: u64,
    pub normal_cursor_seq: u64,
    pub reset_on_snapshot_expired: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreambleResult {
    Clean {
        pending_cursors: PendingDeltaCursors,
    },
    Delta {
        text: String,
        estimated_tokens: usize,
        critical_count: usize,
        normal_count: usize,
        deferred_normal_count: usize,
        deferred_critical_count: usize,
        pending_cursors: PendingDeltaCursors,
    },
    SnapshotExpired {
        text: String,
        estimated_tokens: usize,
        reason: String,
        recommended_tools: Vec<String>,
        pending_cursors: PendingDeltaCursors,
    },
}

impl PreambleResult {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Clean { .. } => "",
            Self::Delta { text, .. } | Self::SnapshotExpired { text, .. } => text.as_str(),
        }
    }

    pub const fn is_clean(&self) -> bool {
        matches!(self, Self::Clean { .. })
    }

    pub const fn is_snapshot_expired(&self) -> bool {
        matches!(self, Self::SnapshotExpired { .. })
    }

    pub const fn estimated_tokens(&self) -> usize {
        match self {
            Self::Clean { .. } => 0,
            Self::Delta {
                estimated_tokens, ..
            }
            | Self::SnapshotExpired {
                estimated_tokens, ..
            } => *estimated_tokens,
        }
    }

    pub const fn pending_cursors(&self) -> PendingDeltaCursors {
        match self {
            Self::Clean { pending_cursors }
            | Self::Delta {
                pending_cursors, ..
            }
            | Self::SnapshotExpired {
                pending_cursors, ..
            } => *pending_cursors,
        }
    }
}

pub async fn read_cursors(
    daemon: &AkortDaemon,
    agent_id: &str,
) -> Result<DeltaCursorState, McpError> {
    if agent_id.is_empty() {
        return Err(McpError::InvalidArgument("agent_id is required".into()));
    }
    let aid = agent_id.to_owned();
    let row: Option<(i64, i64)> = daemon
        .query_ledger(move |conn| {
            conn.query_row(
                "SELECT critical_cursor_seq, normal_cursor_seq FROM delta_delivery_cursors WHERE agent_id = ?1",
                params![aid],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(Into::into)
        })
        .await?;
    Ok(match row {
        Some((crit, norm)) => DeltaCursorState {
            critical_cursor_seq: crit.max(0) as u64,
            normal_cursor_seq: norm.max(0) as u64,
        },
        None => DeltaCursorState::default(),
    })
}

pub async fn commit_delivered_cursors(
    daemon: &AkortDaemon,
    agent_id: &str,
    pending: PendingDeltaCursors,
) -> Result<DeltaCursorState, McpError> {
    if agent_id.is_empty() {
        return Err(McpError::InvalidArgument("agent_id is required".into()));
    }
    let aid = agent_id.to_owned();
    let crit = pending.critical_cursor_seq as i64;
    let norm = pending.normal_cursor_seq as i64;
    let reset = pending.reset_on_snapshot_expired;
    let committed = daemon
        .host(move |tx| {
            if reset {
                tx.sql
                    .execute(
                        "INSERT INTO delta_delivery_cursors (agent_id, critical_cursor_seq, normal_cursor_seq)
                         VALUES (?1, ?2, ?3)
                         ON CONFLICT(agent_id) DO UPDATE SET
                           critical_cursor_seq = excluded.critical_cursor_seq,
                           normal_cursor_seq = excluded.normal_cursor_seq",
                        params![aid, crit, norm],
                    )
                    .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
            } else {
                tx.sql
                    .execute(
                        "INSERT INTO delta_delivery_cursors (agent_id, critical_cursor_seq, normal_cursor_seq)
                         VALUES (?1, ?2, ?3)
                         ON CONFLICT(agent_id) DO UPDATE SET
                           critical_cursor_seq = MAX(critical_cursor_seq, excluded.critical_cursor_seq),
                           normal_cursor_seq = MAX(normal_cursor_seq, excluded.normal_cursor_seq)",
                        params![aid, crit, norm],
                    )
                    .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
            }
            let (stored_crit, stored_norm): (i64, i64) = tx
                .sql
                .query_row(
                    "SELECT critical_cursor_seq, normal_cursor_seq FROM delta_delivery_cursors WHERE agent_id = ?1",
                    params![aid],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
            Ok(DeltaCursorState {
                critical_cursor_seq: stored_crit.max(0) as u64,
                normal_cursor_seq: stored_norm.max(0) as u64,
            })
        })
        .await
        .map_err(McpError::from)?
        .map_err(|rej| McpError::from_issue(rej.issue()))?;
    Ok(committed)
}

pub async fn initialize_cursors_at_head(
    daemon: &AkortDaemon,
    agent_id: &str,
) -> Result<DeltaCursorState, McpError> {
    let head = daemon.head();
    commit_delivered_cursors(
        daemon,
        agent_id,
        PendingDeltaCursors {
            critical_cursor_seq: head,
            normal_cursor_seq: head,
            reset_on_snapshot_expired: true,
        },
    )
    .await
}

#[derive(Debug, Clone)]
struct AgentDeltaContext {
    agent_id: String,
    role: CanonicalRole,
    mission_id: String,
    thread_id: String,
    device_id: String,
    mission_repos: BTreeSet<String>,
    owned_lanes: BTreeSet<String>,
}

fn recommended_reread_tools(role: CanonicalRole) -> Vec<String> {
    [
        McpTool::PlanManage,
        McpTool::SubtreeRead,
        McpTool::ContractManage,
        McpTool::PrManage,
        McpTool::LeaseManage,
    ]
    .into_iter()
    .filter(|tool| tool_access(role, *tool).is_some())
    .map(|tool| tool.name().to_owned())
    .collect()
}

fn reread_tool_hint(tools: &[String]) -> String {
    if tools.is_empty() {
        McpTool::PlanManage.name().to_owned()
    } else {
        tools.iter().take(2).cloned().collect::<Vec<_>>().join("/")
    }
}

fn format_overflow_pointer(deferred_crit: usize, deferred_norm: usize, tools: &[String]) -> String {
    let tool_hint = reread_tool_hint(tools);
    let total = deferred_crit + deferred_norm;
    if deferred_crit > 0 && deferred_norm > 0 {
        format!(
            "[OVERFLOW] {deferred_crit} critical, {deferred_norm} normal more events; read via {tool_hint}"
        )
    } else if deferred_crit > 0 {
        format!("[OVERFLOW] {deferred_crit} critical more events; read via {tool_hint}")
    } else {
        format!("[OVERFLOW] {total} more events; read via {tool_hint}")
    }
}

fn synthesize_snapshot_expired(
    state: &DaemonState,
    ctx: &AgentDeltaContext,
    head: u64,
    reason: &str,
    max_tokens: usize,
) -> (Option<String>, Vec<String>) {
    let tools = recommended_reread_tools(ctx.role);
    let pause_phase = state
        .get::<v1::Mission>(&ctx.mission_id)
        .and_then(|m| m.pause_phase)
        .and_then(|raw| v1::PausePhase::try_from(raw).ok())
        .unwrap_or(v1::PausePhase::Live);
    let agent_st = state
        .get::<v1::Agent>(&ctx.agent_id)
        .and_then(|a| a.state)
        .and_then(|raw| v1::AgentState::try_from(raw).ok());
    let pin_gen = state
        .get::<v1::Pin>(&ctx.agent_id)
        .map(|p| p.generation)
        .unwrap_or(0);
    let blocking_findings = state
        .tables
        .findings
        .values()
        .filter(|f| {
            authz::canonical_node_mission(state, &f.lane_id) == Some(ctx.mission_id.as_str())
                && matches!(
                    f.severity.and_then(|r| v1::Severity::try_from(r).ok()),
                    Some(v1::Severity::P0 | v1::Severity::P1)
                )
                && matches!(
                    f.state.and_then(|r| v1::FindingState::try_from(r).ok()),
                    Some(v1::FindingState::Open | v1::FindingState::Assigned) | None
                )
        })
        .count();
    let active_locks = state
        .tables
        .file_locks
        .values()
        .filter(|l| ctx.owned_lanes.contains(&l.holder_lane_id))
        .count();
    let open_requests = state
        .tables
        .requests
        .values()
        .filter(|r| r.source_id == ctx.agent_id && r.resolution.is_none())
        .count();

    let tool_list = if tools.is_empty() {
        "none".to_owned()
    } else {
        tools.join(", ")
    };
    let full = format!(
        "[SNAPSHOT_EXPIRED] reason={reason} cut={head}\n\
         mission={} pause_phase={pause_phase:?} agent={} state={agent_st:?} pin_gen={pin_gen}\n\
         owned_lanes={} active_locks={active_locks} blocking_findings={blocking_findings} open_requests={open_requests}\n\
         re-read authoritative state via: {tool_list}",
        ctx.mission_id,
        ctx.agent_id,
        ctx.owned_lanes.len(),
    );
    let compact = format!(
        "[SNAPSHOT_EXPIRED] reason={reason} cut={head}; re-read authoritative state via: {tool_list}"
    );
    let minimal = format!(
        "[SNAPSHOT_EXPIRED] cut={head}; re-read via {}",
        tools
            .first()
            .map_or(McpTool::PlanManage.name(), String::as_str)
    );
    let digest = [full, compact, minimal]
        .into_iter()
        .find(|digest| estimate_tokens(digest) <= max_tokens);
    (digest, tools)
}
