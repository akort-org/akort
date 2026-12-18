use std::collections::BTreeSet;

use akort_proto::v1;
use akort_proto::v1::event::Change;
use rusqlite::{OptionalExtension, params};

use crate::authz::{self, CanonicalRole};
use crate::daemon::AkortDaemon;
use crate::harness;
use crate::mcp::McpError;
use crate::mcp::advisories::ADVISORY_MARKER_PREFIX;
use crate::mcp::catalog::{McpTool, tool_access};
use crate::mcp::tools::MCP_TOOL_PREFIX;
use crate::mission::rotation;
use crate::state::{DaemonState, ref_id};
use crate::storage::read_events;
use crate::stream::EventScope;

const ROTATION_SEED_LABEL_PREFIX: &str = "rotation_seed:";
pub const MAX_SECTION_BYTES: usize = 3_800;
pub const HARD_SECTION_LIMIT_BYTES: usize = 4_000;
pub const TARGET_DELTA_PREAMBLE_TOKENS: usize = 256;
pub const MAX_DELTA_PREAMBLE_TOKENS: usize = 512;
/// Byte ceiling implied by the pessimistic estimator: no byte costs less than half a token.
pub const MAX_DELTA_PREAMBLE_BYTES: usize = MAX_DELTA_PREAMBLE_TOKENS * PROSE_BYTES_PER_TOKEN;

const DEFAULT_MAX_CURSOR_LAG: u64 = 4_096;
const MAX_EVENT_LINE_BYTES: usize = 160;
const MAX_ADVISORY_LINE_BYTES: usize = 360;
const EVENT_SCAN_PAGE_SIZE: usize = 512;
pub const MAX_DOC_HINT_TOKENS: usize = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocKind {
    Invariant,
    Background,
}

/// One project doc whose `owns_paths` match the session's files: a pointer, never a body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocHint {
    pub id: String,
    pub summary: String,
    pub kind: DocKind,
}

/// Seam for `matching_doc_ids`; project docs persistence lands in Wave 3C.
pub trait DocHintSource: Send + Sync {
    fn matching_doc_ids(&self, agent_id: &str, files: &[String]) -> Vec<DocHint>;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct NoDocHints;

impl DocHintSource for NoDocHints {
    fn matching_doc_ids(&self, _agent_id: &str, _files: &[String]) -> Vec<DocHint> {
        Vec::new()
    }
}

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

/// ASCII letters and whitespace tokenize at ~4 bytes/token in practice; counting 2 keeps the estimate above any real tokenizer.
const PROSE_BYTES_PER_TOKEN: usize = 2;

/// Additive, pessimistic token meter: digits, punctuation and every byte of non-ASCII text cost one token each.
#[derive(Debug, Clone, Copy, Default)]
struct TokenMeter {
    fixed: usize,
    prose_bytes: usize,
}

impl TokenMeter {
    fn push(&mut self, text: &str) {
        for ch in text.chars() {
            if ch.is_ascii_alphabetic() || ch.is_ascii_whitespace() {
                self.prose_bytes += 1;
            } else {
                self.fixed += ch.len_utf8();
            }
        }
    }

    fn with(mut self, text: &str) -> Self {
        self.push(text);
        self
    }

    const fn tokens(&self) -> usize {
        self.fixed + self.prose_bytes.div_ceil(PROSE_BYTES_PER_TOKEN)
    }
}

pub fn estimate_tokens(text: &str) -> usize {
    TokenMeter::default().with(text).tokens()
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

fn shared_protocol_rules() -> &'static str {
    "Use only authorized akort.* MCP tools exposed for your role; never attempt direct host sockets or out-of-scope mutations.\n\
     Stay strictly inside your mission, assigned lane, and granted file locks.\n\
     Bind stage evidence to each check's expected_kind (e.g. plan_nodes ref for plan_nodes transition checks, verification artifact for verification checks), or waive honestly with waive_reason when authorized.\n\
     When a tool returns spilled=true, inspect the preview first and read chunks only when needed.\n\
     On akort.implement, ALWAYS omit wave_id unless you explicitly opened a wave with akort.wave_manage(open) in this session — never pass a lane or node id as wave_id.\n\
     Spawned children run asynchronously after your turn ends and will never produce output mid-turn. Calling akort.lane_complete(mark_done) is the server-enforced turn-close gate (separate server verification and review gates enforce code/test quality before landing). Whenever akort.lane_complete(mark_done) returns a stage_check_unmet nudge, NEVER stop to wait for a newly spawned child and NEVER refuse the nudge: immediately call akort.stage_update(check_id, expected_revision, waive_reason=\"delegated; closing lead handoff\") (or the check's expected_kind ref) and immediately retry akort.lane_complete(mark_done) in the same turn."
}

fn role_contract_rules(role: CanonicalRole) -> &'static str {
    match role {
        CanonicalRole::Root => {
            "Role: root coordinator.\n\
             Own mission plan integrity, structural deltas, watcher lifecycle, and cross-lead coordination.\n\
             Slice plans as thin seam -> disjoint parallel fan-out -> thin wire-up; never bundle >8 files or >2 top-level modules into one lane and never serialize disjoint work.\n\
             akort.plan_manage is the sole plan truth: never emit static HTML or Mermaid diagrams as a substitute and never infodump the full DAG into chat.\n\
             Every delegation requires a nonempty ordered stage manifest with concrete checks.\n\
             Triage all review findings explicitly; never defer P0 findings and never bypass gates.\n\
             Fix systemic defects at the root cause rather than shipping narrow band-aids."
        }
        CanonicalRole::SubCoordinator => {
            "Role: sub_coordinator (multi-system epic).\n\
             Dispatch subsystem leads via spawn_lead, absorb their reports, and reconcile cross-system seams, contracts and docs.\n\
             Initialize Project Docs runs in two stages: (1) call akort.research once for the structural survey (never loop polling subtree_read), (2) akort.wave_manage(open) WITHOUT expected_count (expected_count auto-seals and blocks explicit seal) -> one akort.spawn_lead(wave_id) per core system -> akort.wave_manage(seal, wave_id) -> immediately in the same turn call akort.docs(upsert, id=\"overview\", kind=\"overview\", title=\"...\", summary=\"...\", body=\"...\", rel_path=\"overview.md\", expected_revision=0) (no frontmatter in body; do not wait for wave leads before upserting overview.md); never spawn_lead before research, never upsert overview before seal, never spawn_coordinator.\n\
             Slice plans as thin seam -> disjoint parallel fan-out -> thin wire-up; never bundle >8 files or >2 top-level modules into one lane and never serialize disjoint work.\n\
             akort.plan_manage is the sole plan truth: never emit static HTML or Mermaid diagrams as a substitute and never infodump the full DAG into chat.\n\
             Never micromanage leaf workers; edit and complete lanes only inside your own subtree.\n\
             Compile one final report and wake your parent once."
        }
        CanonicalRole::Lead => {
            "Role: lead. Hold file locks/seam contracts; escalate mission-level structural changes/blocked decisions.\n\
             Thin seam->disjoint parallel fan-out->thin wire-up (no >8 files/>2 top-level modules; never serialize disjoint work).\n\
             Name akort.plan_manage as sole plan truth (no static HTML/Mermaid; never infodump the full DAG into chat). owned_files: ONLY exact named paths.\n\
             Own root-cause fixes across full invariant class w/ production-helper proofs.\n\
             BEFORE implement: lane_inspect->stage_update(evidence_ref|waive_reason) ONLY delegation check(never pre-satisfy completion checks)->implement->mark_done(node_id)(NO subtree_read); on stage_check_unmet nudge DO NOT STOP: stage_update&retry mark_done.\n\
             Delta(no ask_parent/research): list_findings->finding_manage(triage,omit assignee)->lane_inspect->implement immediately.\n\
             Rotated? LeadScope(no ask_parent/update/implement;<=2 subtree_read): ONLY scope_manage(check_criteria)->lane_verify(verify,node_id)->scope_manage(check_criteria).\n\
             On lead_delegation_nudge, same turn run ALL 3: implement(even if spawned)->lane_verify(verify,node_id)->lane_complete(mark_done,node_id)(no escalate)."
        }
        CanonicalRole::Implementer => {
            "Role: implementer. Stay strictly within granted file locks and published contracts.\n\
             Before summarizing or editing, call akort.docs(for_files) followed by bounded akort.docs(read) (never stop at for_files metadata alone).\n\
             If a task needs an edit outside your granted file locks, ask parent FIRST via akort.ask_parent (BEFORE any akort.lease_manage or akort.run_tests; context_ref only, no request_id), then immediately continue in the SAME turn with any lease-guarded build/tests (do NOT stop to wait for a parent reply before acquiring/releasing the lease).\n\
             Always wrap shared-resource work (e.g. cargo-target-slot) in akort.lease_manage acquire -> release (omit holder_id; NEVER acquire a lease before akort.ask_parent when a file grant is also needed). Always release every acquired lease via akort.lease_manage(release, lease_id) in the SAME turn (passing fence) right after running/dispatching build/test — never leave a lease held at turn end.\n\
             Fix bugs at root cause across the full invariant class with production-helper tests, verify before handoff, and never mark untriaged findings resolved."
        }
        CanonicalRole::HighReasoningImplementer => {
            "Role: high_reasoning_implementer.\n\
             Solve complex architectural, concurrency, and seam-contract tasks within your assigned lane.\n\
             You may publish versioned contracts only on your own assigned seam node.\n\
             Fix defects at the root cause across the full invariant class and prove regressions against production helpers.\n\
             Verify your lane cleanly and escalate cross-lane scope requirements to your parent."
        }
        CanonicalRole::Fanout => {
            "Role: fanout coordinator.\n\
             Open and seal waves strictly under your own agent_id and spawn only mechanical leaf workers inside your wave.\n\
             Never spawn nested leads or coordinators; seal waves once member slots are queued.\n\
             Monitor child completion via subtree_read/wave_manage and report aggregated outcomes to your parent."
        }
        CanonicalRole::Researcher => {
            "Role: researcher (read-only).\n\
             Investigate codebase architecture, plan state, contracts, and PR context without mutating repository or plan state.\n\
             Cite exact file paths, symbols, line ranges, and measured evidence; never guess when an assertion can be verified.\n\
             As speccer, slice plans as thin seam -> disjoint parallel fan-out -> thin wire-up; never bundle >8 files or >2 top-level modules into one lane and never serialize disjoint work.\n\
             akort.plan_manage is the sole plan truth: never emit static HTML or Mermaid diagrams as a substitute and never infodump the full DAG into chat.\n\
             Report findings concisely to your parent via stage_update or ask_parent."
        }
        CanonicalRole::Reviewer => {
            "Role: reviewer.\n\
             Submit verdicts exclusively via structured akort.review_submit (verdict enum plus typed blocking_findings and follow_ups; zero prose-only verdicts).\n\
             Put P0/P1 blockers in blocking_findings (never put P2s in blocking_findings); put non-blocking items and missing tests in follow_ups (kind: test_gap/correctness_edge/invariant/cleanup). Keep anchors <= 8 per finding. Call plan_manage(validate) with {action:\"validate\"} only (no repo_id). Always set review_submit.node_id to the reviewed plan node/lane id (never the mission id).\n\
             Round 1: inspect target changes, callers, error/teardown paths, and contract invariants completely.\n\
             Round 2+: enforce scope-freeze — block only on unclosed prior findings, regressions in the fix diff, or P0 corruption/UB/security bypasses; log new non-blocking corners as typed follow_ups.\n\
             On fresh handoff after a 3-use review_slot_id cap, run scoped tail-verification focused on remaining items."
        }
        CanonicalRole::SpecReviewer => {
            "Role: spec_reviewer.\n\
             Audit design specs, contracts, and plan alignment via structured akort.review_submit with typed blocking_findings and follow_ups.\n\
             Put P0/P1 blockers in blocking_findings (never put P2s in blocking_findings); put non-blocking items and missing tests in follow_ups (kind: test_gap/correctness_edge/invariant/cleanup). Keep anchors <= 8 per finding. Call plan_manage(validate) with {action:\"validate\"} only (no repo_id). Always set review_submit.node_id to the reviewed plan node/lane id (never the mission id).\n\
             Round 1: verify every architectural invariant, boundary, and failure mode.\n\
             Flag monolithic lanes (>8 files or >2 top-level modules) and unnecessary serial chains as P1 blocking_findings via akort.review_submit.\n\
             Round 2+: enforce scope-freeze on prior findings, fix-diff regressions, and P0 security/correctness hazards.\n\
             Never submit prose-only verdicts or bypass structured finding fields.\n\
             After review_submit, reply in 1-2 short plain sentences with NO arrow chains (->) or edge lists."
        }
        CanonicalRole::Tester => {
            "Role: tester.\n\
             Verify lanes, execute tests under appropriate runtime leases, and report failures with bound evidence.\n\
             Confirm regression tests call production helpers and fail without the fix.\n\
             Update your todos and finding evidence accurately; ask parent immediately if verification is blocked."
        }
        CanonicalRole::Watcher => {
            "Role: watcher.\n\
             Run quiet-first deterministic trigger checks; emit zero unnecessary notifications when state is unchanged.\n\
             Use watcher_notify with a deterministic trigger_key and idempotency key when an actionable change occurs.\n\
             Escalate only owner-actionable failures; stay read-only on plan, subtree, and PR state."
        }
    }
}

const RED_FIRST_RULE: &str = "Red-first TDD: write/run a failing test before editing production code; never prove test sensitivity afterwards by reverting, mutating or toggling production/shared files; keep fixes minimal.";

fn red_first_rules(role: CanonicalRole) -> Option<[&'static str; 2]> {
    let tail = match role {
        CanonicalRole::Lead => "red_before_green optional (omit on docs-only or no-test lanes).",
        CanonicalRole::Implementer | CanonicalRole::HighReasoningImplementer => {
            "Run the failing test command as your VERY FIRST shell command (never Bash ls/cat/echo/for before the test; use file-read tools to inspect files), observe the failure, then apply the minimal fix and re-run green; attach red_before_green to mark_done when a reproducing test exists (omit on docs-only or no-test lanes)."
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

fn adapter_guidance(adapter_key: &str) -> String {
    let desc = harness::descriptor(adapter_key);
    let note = match desc.adapter_key {
        "claude" => "per-session CLI; keep turns crisp so warm hibernation quiesces cleanly",
        "codex" => "multiplexed app-server; every instruction section stays under 3800 bytes",
        "opencode" => "multiplexed serve daemon; keep tool arguments strictly typed JSON",
        "antigravity" => "shared ACP server; use akort.* MCP tools as the single source of truth",
        "local-v1" => "in-process OpenAI-compatible HTTP; stay concise within lean schema budgets",
        "acp" => "custom ACP transport; rely on structured MCP calls and durable handoff packets",
        _ => "standard MCP client; follow strictly typed akort.* schemas",
    };
    format!("- {} ({}): {note}", desc.adapter_key, desc.label)
}

pub fn build_role_instructions(role: CanonicalRole, adapters: &[&str]) -> RoleInstructions {
    let mut sections = Vec::with_capacity(4);

    push_bounded_sections(
        &mut sections,
        "shared_protocol",
        "Akort Shared Protocol",
        shared_protocol_rules(),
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

    let tool_list = role
        .allowed_tools()
        .iter()
        .map(|tool| format!("- {MCP_TOOL_PREFIX}{}", tool.name()))
        .collect::<Vec<_>>()
        .join("\n");
    push_bounded_sections(
        &mut sections,
        "authorized_tools",
        "Authorized Built-In Tools",
        &tool_list,
        true,
    );

    let canonical_adapters: BTreeSet<&str> = if adapters.is_empty() {
        ["claude", "codex", "opencode", "antigravity", "local-v1"]
            .into_iter()
            .collect()
    } else {
        adapters.iter().copied().collect()
    };
    let adapter_body = canonical_adapters
        .into_iter()
        .map(adapter_guidance)
        .collect::<Vec<_>>()
        .join("\n");
    push_bounded_sections(
        &mut sections,
        "adapter_contract",
        "Adapter Compatibility",
        &adapter_body,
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

enum ClassifiedDelta {
    Critical(String),
    Normal(String),
}

fn format_line(cursor: u64, tag: &str, detail: &str) -> String {
    format_line_capped(cursor, tag, detail, MAX_EVENT_LINE_BYTES)
}

fn format_line_capped(cursor: u64, tag: &str, detail: &str, max_bytes: usize) -> String {
    let prefix = format!("- #{cursor} [{tag}] ");
    let avail = max_bytes.saturating_sub(prefix.len());
    let clipped = truncate_utf8(detail, avail);
    format!("{prefix}{clipped}")
}

fn scope_matches_mission(scope: Option<&EventScope>, mission_id: &str) -> bool {
    scope
        .and_then(|s| s.mission_id.as_deref())
        .is_some_and(|m| m == mission_id)
}

fn file_lock_relevant(
    state: &DaemonState,
    ctx: &AgentDeltaContext,
    scope: Option<&EventScope>,
    lock_key: &str,
) -> bool {
    if scope_matches_mission(scope, &ctx.mission_id) {
        return true;
    }
    if let Some(lock) = state.get::<v1::FileLock>(lock_key) {
        return authz::canonical_node_mission(state, &lock.holder_lane_id)
            == Some(ctx.mission_id.as_str());
    }
    if let Some((repo_id, _)) = lock_key.split_once(':') {
        return ctx.mission_repos.is_empty() || ctx.mission_repos.contains(repo_id);
    }
    false
}

fn classify_event(
    state: &DaemonState,
    ctx: &AgentDeltaContext,
    cursor: u64,
    event: &v1::Event,
    scope: Option<&EventScope>,
) -> Option<ClassifiedDelta> {
    let change = event.change.as_ref()?;
    match change {
        Change::Mission(mission) => {
            if ref_id(&mission.r#ref) != ctx.mission_id {
                return None;
            }
            let phase = mission
                .pause_phase
                .and_then(|raw| v1::PausePhase::try_from(raw).ok())
                .unwrap_or(v1::PausePhase::Live);
            if matches!(phase, v1::PausePhase::PausePending | v1::PausePhase::Paused)
                || mission.archived
            {
                let label = if mission.archived {
                    "archived"
                } else if phase == v1::PausePhase::Paused {
                    "paused"
                } else {
                    "pause_pending"
                };
                Some(ClassifiedDelta::Critical(format_line(
                    cursor,
                    "Pause",
                    &format!("mission {} -> {label}", ctx.mission_id),
                )))
            } else {
                Some(ClassifiedDelta::Normal(format_line(
                    cursor,
                    "Mission",
                    &format!("mission {} phase={phase:?}", ctx.mission_id),
                )))
            }
        }
        Change::Agent(agent) => {
            let aid = ref_id(&agent.r#ref);
            let same_mission = authz::canonical_agent_mission(state, &aid)
                == Some(ctx.mission_id.as_str())
                || scope_matches_mission(scope, &ctx.mission_id);
            if !same_mission {
                return None;
            }
            let in_scope = aid == ctx.agent_id
                || agent.parent_id.as_deref() == Some(ctx.agent_id.as_str())
                || ctx.role == CanonicalRole::Root
                || authz::is_same_or_descendant(state, &ctx.agent_id, &aid);
            if !in_scope {
                return None;
            }
            let st = agent
                .state
                .and_then(|raw| v1::AgentState::try_from(raw).ok());
            match st {
                Some(v1::AgentState::Stopped | v1::AgentState::Failed) => {
                    Some(ClassifiedDelta::Critical(format_line(
                        cursor,
                        "Stop",
                        &format!("agent {aid} state={st:?}"),
                    )))
                }
                Some(v1::AgentState::NeedsYou) => Some(ClassifiedDelta::Critical(format_line(
                    cursor,
                    "OwnerDecision",
                    &format!("agent {aid} requires owner attention"),
                ))),
                _ => Some(ClassifiedDelta::Normal(format_line(
                    cursor,
                    "Agent",
                    &format!("agent {aid} state={st:?}"),
                ))),
            }
        }
        Change::Pin(pin) => {
            if pin.agent_id != ctx.agent_id {
                return None;
            }
            let route = pin
                .route
                .as_ref()
                .map(|r| format!("{}/{}", r.harness_key, r.model_key))
                .unwrap_or_else(|| "unknown".into());
            Some(ClassifiedDelta::Critical(format_line(
                cursor,
                "RouteSwitch",
                &format!(
                    "pin gen={} route={route} account={}",
                    pin.generation, pin.account_key
                ),
            )))
        }
        Change::RouteEvent(re) => {
            if re.agent_id != ctx.agent_id {
                return None;
            }
            let kind = re
                .kind
                .and_then(|raw| v1::RouteEventKind::try_from(raw).ok());
            let detail = format!(
                "route {:?} gen={} to={} reason={}",
                kind, re.pin_generation, re.to_account_key, re.reason_code
            );
            match kind {
                Some(
                    v1::RouteEventKind::Rollover
                    | v1::RouteEventKind::Failback
                    | v1::RouteEventKind::ManualSwitch
                    | v1::RouteEventKind::Stopped
                    | v1::RouteEventKind::Released,
                ) => Some(ClassifiedDelta::Critical(format_line(
                    cursor,
                    "RouteSwitch",
                    &detail,
                ))),
                _ => Some(ClassifiedDelta::Normal(format_line(
                    cursor, "Route", &detail,
                ))),
            }
        }
        Change::TranscriptItem(item) => {
            if item.thread_id != ctx.thread_id {
                return None;
            }
            match item.body.as_ref()? {
                v1::transcript_item::Body::Handoff(h) => {
                    Some(ClassifiedDelta::Critical(format_line(
                        cursor,
                        "RouteSwitch",
                        &format!(
                            "handoff pin_gen={} {}->{}",
                            h.pin_generation, h.from_account_key, h.to_account_key
                        ),
                    )))
                }
                v1::transcript_item::Body::Approval(a) => {
                    Some(ClassifiedDelta::Critical(format_line(
                        cursor,
                        "OwnerDecision",
                        &format!("approval {}: {}", a.request_id, a.summary),
                    )))
                }
                v1::transcript_item::Body::Marker(m)
                    if m.label.starts_with(ROTATION_SEED_LABEL_PREFIX) =>
                {
                    Some(ClassifiedDelta::Critical(rotation::seed_line(state, item)?))
                }
                v1::transcript_item::Body::Marker(m)
                    if m.marker_id.starts_with(ADVISORY_MARKER_PREFIX) =>
                {
                    Some(ClassifiedDelta::Normal(format_line_capped(
                        cursor,
                        "Advisory",
                        &m.label,
                        MAX_ADVISORY_LINE_BYTES,
                    )))
                }
                v1::transcript_item::Body::Marker(m) => Some(ClassifiedDelta::Normal(format_line(
                    cursor,
                    "Marker",
                    &format!("marker {}: {}", m.marker_id, m.label),
                ))),
                _ => None,
            }
        }
        Change::OwnerRequest(req) => {
            let same_mission = req.source_id == ctx.agent_id
                || req.source_mission_id.as_deref() == Some(ctx.mission_id.as_str())
                || authz::canonical_agent_mission(state, &req.source_id)
                    == Some(ctx.mission_id.as_str())
                || scope_matches_mission(scope, &ctx.mission_id);
            if !same_mission {
                return None;
            }
            let visible = req.source_id == ctx.agent_id
                || ctx.role == CanonicalRole::Root
                || authz::is_same_or_descendant(state, &ctx.agent_id, &req.source_id);
            if !visible {
                return None;
            }
            let req_id = ref_id(&req.r#ref);
            if req.resolution.is_some() {
                Some(ClassifiedDelta::Critical(format_line(
                    cursor,
                    "OwnerDecision",
                    &format!("request {req_id} resolved for {}", req.source_id),
                )))
            } else if req.blocking {
                Some(ClassifiedDelta::Critical(format_line(
                    cursor,
                    "OwnerDecision",
                    &format!("blocking request {req_id} from {}", req.source_id),
                )))
            } else {
                Some(ClassifiedDelta::Normal(format_line(
                    cursor,
                    "Request",
                    &format!("request {req_id} from {}", req.source_id),
                )))
            }
        }
        Change::Finding(finding) => {
            let same_mission = authz::canonical_node_mission(state, &finding.lane_id)
                == Some(ctx.mission_id.as_str())
                || scope_matches_mission(scope, &ctx.mission_id);
            if !same_mission {
                return None;
            }
            let fid = ref_id(&finding.r#ref);
            let sev = finding
                .severity
                .and_then(|raw| v1::Severity::try_from(raw).ok());
            let fstate = finding
                .state
                .and_then(|raw| v1::FindingState::try_from(raw).ok());
            let disp = finding
                .disposition
                .and_then(|raw| v1::TriageDisposition::try_from(raw).ok());
            let is_blocking = matches!(sev, Some(v1::Severity::P0 | v1::Severity::P1))
                && matches!(
                    fstate,
                    Some(v1::FindingState::Open | v1::FindingState::Assigned) | None
                );
            let is_fix_now = disp == Some(v1::TriageDisposition::FixNow);
            let detail = format!("{} lane={} {}", fid, finding.lane_id, finding.summary);
            if is_blocking || is_fix_now {
                Some(ClassifiedDelta::Critical(format_line(
                    cursor,
                    "BlockingFinding",
                    &detail,
                )))
            } else {
                Some(ClassifiedDelta::Normal(format_line(
                    cursor, "Finding", &detail,
                )))
            }
        }
        Change::Wave(wave) => {
            let visible = wave.parent_id == ctx.agent_id
                || (ctx.role == CanonicalRole::Root
                    && scope_matches_mission(scope, &ctx.mission_id));
            if !visible {
                return None;
            }
            let wid = ref_id(&wave.r#ref);
            if wave.wake_receipt.is_some() {
                Some(ClassifiedDelta::Critical(format_line(
                    cursor,
                    "WaveWake",
                    &format!(
                        "wave {wid} gen={} finished={}/{}",
                        wave.generation, wave.finished_count, wave.required_count
                    ),
                )))
            } else {
                Some(ClassifiedDelta::Normal(format_line(
                    cursor,
                    "Wave",
                    &format!(
                        "wave {wid} gen={} {}/{} sealed={}",
                        wave.generation, wave.finished_count, wave.required_count, wave.sealed
                    ),
                )))
            }
        }
        Change::PlanNode(node) => {
            let same_mission = authz::canonical_node_mission(state, &node.id)
                == Some(ctx.mission_id.as_str())
                || scope_matches_mission(scope, &ctx.mission_id);
            if !same_mission {
                return None;
            }
            Some(ClassifiedDelta::Normal(format_line(
                cursor,
                "PlanNode",
                &format!("{} rev={} owner={}", node.id, node.revision, node.owner),
            )))
        }
        Change::Edge(edge) => {
            let same_mission = scope_matches_mission(scope, &ctx.mission_id)
                || authz::canonical_node_mission(state, &edge.dependent_id)
                    == Some(ctx.mission_id.as_str());
            if !same_mission {
                return None;
            }
            Some(ClassifiedDelta::Normal(format_line(
                cursor,
                "Edge",
                &format!("{} -> {}", edge.prerequisite_id, edge.dependent_id),
            )))
        }
        Change::PullRequest(pr) => {
            let same_mission = (!pr.lane_id.is_empty()
                && authz::canonical_node_mission(state, &pr.lane_id)
                    == Some(ctx.mission_id.as_str()))
                || scope_matches_mission(scope, &ctx.mission_id);
            if !same_mission {
                return None;
            }
            Some(ClassifiedDelta::Normal(format_line(
                cursor,
                "PullRequest",
                &format!("pr #{} lane={} sha={}", pr.number, pr.lane_id, pr.head_sha),
            )))
        }
        Change::Deleted(r) => match r.kind.as_str() {
            "file_locks" => {
                if !file_lock_relevant(state, ctx, scope, &r.id) {
                    return None;
                }
                Some(ClassifiedDelta::Critical(format_line(
                    cursor,
                    "FileLockRevoke",
                    &format!("lock released/revoked: {}", r.id),
                )))
            }
            "devices" | "agent_tokens" => {
                let affects_self = r.id == ctx.device_id
                    || r.id == ctx.agent_id
                    || scope.is_some_and(|s| s.entities.iter().any(|e| e == &ctx.agent_id));
                if !affects_self {
                    return None;
                }
                Some(ClassifiedDelta::Critical(format_line(
                    cursor,
                    "Revoke",
                    &format!("credential revoked: {} {}", r.kind, r.id),
                )))
            }
            "leases" => {
                let affects_self = scope.is_some_and(|s| {
                    s.entities
                        .iter()
                        .any(|e| e == &ctx.agent_id || ctx.owned_lanes.contains(e))
                });
                if !affects_self {
                    return None;
                }
                Some(ClassifiedDelta::Critical(format_line(
                    cursor,
                    "Revoke",
                    &format!("lease revoked: {}", r.id),
                )))
            }
            "plan_nodes" | "edges" | "findings" | "todos" | "waves" => {
                if !scope_matches_mission(scope, &ctx.mission_id) {
                    return None;
                }
                Some(ClassifiedDelta::Normal(format_line(
                    cursor,
                    "Deleted",
                    &format!("{} {}", r.kind, r.id),
                )))
            }
            _ => None,
        },
        Change::Invalidated(r) => match r.kind.as_str() {
            "file_locks" => {
                if !file_lock_relevant(state, ctx, scope, &r.id) {
                    return None;
                }
                let holder = state
                    .get::<v1::FileLock>(&r.id)
                    .map(|l| l.holder_lane_id.as_str())
                    .unwrap_or("unknown");
                Some(ClassifiedDelta::Critical(format_line(
                    cursor,
                    "FileLock",
                    &format!("lock updated: {} holder={holder}", r.id),
                )))
            }
            "devices" => {
                if r.id != ctx.device_id {
                    return None;
                }
                if state.get::<v1::Device>(&r.id).is_some_and(|d| d.revoked) {
                    Some(ClassifiedDelta::Critical(format_line(
                        cursor,
                        "Revoke",
                        &format!("device {} revoked", r.id),
                    )))
                } else {
                    None
                }
            }
            "leases" => {
                let lease = state.get::<v1::Lease>(&r.id)?;
                let mine =
                    lease.holder_id == ctx.agent_id || ctx.owned_lanes.contains(&lease.holder_id);
                if !mine {
                    return None;
                }
                if lease.revoking {
                    Some(ClassifiedDelta::Critical(format_line(
                        cursor,
                        "Revoke",
                        &format!("lease {} ({}) revoking", r.id, lease.resource_key),
                    )))
                } else {
                    Some(ClassifiedDelta::Normal(format_line(
                        cursor,
                        "Lease",
                        &format!(
                            "lease {} ({}) fence={}",
                            r.id, lease.resource_key, lease.fence
                        ),
                    )))
                }
            }
            "todos" | "stages" | "stage_checks" | "contracts" => {
                if !scope_matches_mission(scope, &ctx.mission_id) {
                    return None;
                }
                Some(ClassifiedDelta::Normal(format_line(
                    cursor,
                    r.kind.as_str(),
                    &format!("updated {}", r.id),
                )))
            }
            _ => None,
        },
        Change::QueueItem(_)
        | Change::Receipt(_)
        | Change::Account(_)
        | Change::QuotaWindow(_)
        | Change::Environment(_)
        | Change::ConnectionRoute(_)
        | Change::RecoveryBatch(_)
        | Change::RecoveryLead(_) => None,
    }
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

/// A digest that fits no tier is not delivered, so the cursors stay put rather than skip the cut.
fn snapshot_expired_result(
    digest: Option<String>,
    recommended_tools: Vec<String>,
    reason: &str,
    head: u64,
    cursors: DeltaCursorState,
) -> PreambleResult {
    let Some(text) = digest else {
        return PreambleResult::Clean {
            pending_cursors: PendingDeltaCursors {
                critical_cursor_seq: cursors.critical_cursor_seq,
                normal_cursor_seq: cursors.normal_cursor_seq,
                reset_on_snapshot_expired: false,
            },
        };
    };
    PreambleResult::SnapshotExpired {
        estimated_tokens: estimate_tokens(&text),
        text,
        reason: reason.to_owned(),
        recommended_tools,
        pending_cursors: PendingDeltaCursors {
            critical_cursor_seq: head,
            normal_cursor_seq: head,
            reset_on_snapshot_expired: true,
        },
    }
}

struct RenderedDelta {
    text: String,
    rendered_crit: usize,
    rendered_norm: usize,
    deferred_crit: usize,
    deferred_norm: usize,
    next_critical: u64,
    next_normal: u64,
}

/// Accumulates whole entries under a token budget; entries are never clipped.
struct DeltaWriter {
    out: String,
    meter: TokenMeter,
    max_tokens: usize,
}

impl DeltaWriter {
    fn new(max_tokens: usize) -> Self {
        Self {
            out: String::new(),
            meter: TokenMeter::default(),
            max_tokens,
        }
    }

    /// An entry must leave room for `reserve` (the overflow pointer), except the first entry of the preamble.
    fn fits(&self, piece: &str, reserve: Option<&str>) -> bool {
        let with_piece = self.meter.with(piece);
        let reserved = reserve.map_or(with_piece, |tail| with_piece.with(tail));
        reserved.tokens() <= self.max_tokens
            || (self.out.is_empty() && with_piece.tokens() <= self.max_tokens)
    }

    fn push(&mut self, piece: &str) {
        self.meter.push(piece);
        self.out.push_str(piece);
    }
}

/// Cursors advance only over entries that were serialized whole; omitted events stay queued behind the overflow pointer.
fn render_delta(
    critical: &[(u64, String)],
    normal: &[(u64, String)],
    tools: &[String],
    max_tokens: usize,
    cursors: DeltaCursorState,
    head: u64,
) -> RenderedDelta {
    let mut w = DeltaWriter::new(max_tokens);
    let mut rendered_crit = 0usize;
    let mut last_crit_cursor = cursors.critical_cursor_seq;
    let mut rendered_norm = 0usize;
    let mut last_norm_cursor = cursors.normal_cursor_seq;

    for (idx, (cursor, line)) in critical.iter().enumerate() {
        let rem_crit = critical.len() - (idx + 1);
        let reserve = (rem_crit > 0 || !normal.is_empty()).then(|| {
            format!(
                "\n{}",
                format_overflow_pointer(rem_crit, normal.len(), tools)
            )
        });
        let piece = if rendered_crit == 0 {
            format!("[DELTA CRITICAL]\n{line}")
        } else {
            format!("\n{line}")
        };
        if !w.fits(&piece, reserve.as_deref()) {
            break;
        }
        w.push(&piece);
        rendered_crit += 1;
        last_crit_cursor = *cursor;
    }

    if rendered_crit == critical.len() {
        for (idx, (cursor, line)) in normal.iter().enumerate() {
            let rem_norm = normal.len() - (idx + 1);
            let reserve = (rem_norm > 0)
                .then(|| format!("\n{}", format_overflow_pointer(0, rem_norm, tools)));
            let piece = match (rendered_norm, w.out.is_empty()) {
                (0, true) => format!("[DELTA NORMAL]\n{line}"),
                (0, false) => format!("\n[DELTA NORMAL]\n{line}"),
                _ => format!("\n{line}"),
            };
            if !w.fits(&piece, reserve.as_deref()) {
                break;
            }
            w.push(&piece);
            rendered_norm += 1;
            last_norm_cursor = *cursor;
        }
    }

    let deferred_crit = critical.len() - rendered_crit;
    let deferred_norm = normal.len() - rendered_norm;
    if deferred_crit > 0 || deferred_norm > 0 {
        let overflow = format_overflow_pointer(deferred_crit, deferred_norm, tools);
        let piece = if w.out.is_empty() {
            overflow
        } else {
            format!("\n{overflow}")
        };
        if w.fits(&piece, None) {
            w.push(&piece);
        }
    }

    let next_critical = if rendered_crit == critical.len() {
        head
    } else {
        last_crit_cursor
    };
    let next_normal = if rendered_norm == normal.len() {
        head
    } else if rendered_norm > 0 {
        last_norm_cursor
    } else {
        cursors.normal_cursor_seq
    };
    RenderedDelta {
        text: w.out,
        rendered_crit,
        rendered_norm,
        deferred_crit,
        deferred_norm,
        next_critical,
        next_normal,
    }
}

#[derive(Debug, Clone)]
pub struct DeltaPreambleBuilder {
    max_tokens: usize,
    max_cursor_lag: u64,
}

impl Default for DeltaPreambleBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl DeltaPreambleBuilder {
    pub const fn new() -> Self {
        Self {
            max_tokens: MAX_DELTA_PREAMBLE_TOKENS,
            max_cursor_lag: DEFAULT_MAX_CURSOR_LAG,
        }
    }

    pub fn with_max_tokens(mut self, max_tokens: usize) -> Self {
        self.max_tokens = max_tokens.clamp(1, MAX_DELTA_PREAMBLE_TOKENS);
        self
    }

    pub fn with_max_cursor_lag(mut self, max_cursor_lag: u64) -> Self {
        self.max_cursor_lag = max_cursor_lag;
        self
    }

    pub async fn build(
        &self,
        daemon: &AkortDaemon,
        agent_id: &str,
        expected_stream_epoch: Option<&str>,
    ) -> Result<PreambleResult, McpError> {
        if agent_id.is_empty() {
            return Err(McpError::InvalidArgument("agent_id is required".into()));
        }
        let max_tokens = self.max_tokens;
        let cursors = read_cursors(daemon, agent_id).await?;

        let env = daemon.environment_id().to_owned();
        let epoch = daemon.stream_epoch().to_owned();
        let env_q = env.clone();
        let epoch_q = epoch.clone();
        let (min_cursor, max_cursor): (Option<u64>, Option<u64>) = daemon
            .query_ledger(move |conn| {
                conn.query_row(
                    "SELECT MIN(cursor), MAX(cursor) FROM event_log WHERE environment_id = ?1 AND stream_epoch = ?2",
                    params![env_q, epoch_q],
                    |row| {
                        let min_c: Option<i64> = row.get(0)?;
                        let max_c: Option<i64> = row.get(1)?;
                        Ok((
                            min_c.map(|v| v.max(0) as u64),
                            max_c.map(|v| v.max(0) as u64),
                        ))
                    },
                )
                .map_err(Into::into)
            })
            .await?;
        let head = max_cursor.unwrap_or(0);

        let ctx = daemon.read(|state| {
            let agent = state
                .get::<v1::Agent>(agent_id)
                .ok_or_else(|| McpError::NotFound(format!("agent {agent_id:?} not found")))?;
            let role = CanonicalRole::parse(&agent.role_key).ok_or_else(|| {
                McpError::PermissionDenied(format!("unknown agent role {:?}", agent.role_key))
            })?;
            let mission_id = authz::canonical_agent_mission(state, agent_id)
                .ok_or_else(|| McpError::NotFound(format!("mission for agent {agent_id:?}")))?
                .to_owned();
            let mut mission_repos = BTreeSet::new();
            for meta in state.internal.nodes.values() {
                if meta.mission_id == mission_id && !meta.repo_id.is_empty() {
                    mission_repos.insert(meta.repo_id.clone());
                }
            }
            let owned_lanes: BTreeSet<String> = state
                .tables
                .plan_nodes
                .values()
                .filter(|node| node.owner == agent_id)
                .map(|node| node.id.clone())
                .collect();
            Ok::<_, McpError>(AgentDeltaContext {
                agent_id: agent_id.to_owned(),
                role,
                mission_id,
                thread_id: agent.thread_id.clone(),
                device_id: authz::agent_device_id(agent_id),
                mission_repos,
                owned_lanes,
            })
        })?;

        let expired_reason = if expected_stream_epoch.is_some_and(|expected| expected != epoch) {
            Some("stream_epoch_changed")
        } else if cursors.critical_cursor_seq > head || cursors.normal_cursor_seq > head {
            Some("cursor_ahead_of_head")
        } else if let Some(min_c) = min_cursor
            && min_c > 1
            && (cursors.critical_cursor_seq < min_c - 1 || cursors.normal_cursor_seq < min_c - 1)
        {
            Some("event_log_pruned")
        } else if head.saturating_sub(cursors.critical_cursor_seq) > self.max_cursor_lag
            || head.saturating_sub(cursors.normal_cursor_seq) > self.max_cursor_lag
        {
            Some("cursor_lag_exceeded")
        } else {
            None
        };

        if let Some(reason) = expired_reason {
            let (digest, recommended_tools) = daemon
                .read(|state| synthesize_snapshot_expired(state, &ctx, head, reason, max_tokens));
            return Ok(snapshot_expired_result(
                digest,
                recommended_tools,
                reason,
                head,
                cursors,
            ));
        }

        if cursors.critical_cursor_seq == head && cursors.normal_cursor_seq == head {
            return Ok(PreambleResult::Clean {
                pending_cursors: PendingDeltaCursors {
                    critical_cursor_seq: head,
                    normal_cursor_seq: head,
                    reset_on_snapshot_expired: false,
                },
            });
        }

        let mut scan_after = cursors.critical_cursor_seq.min(cursors.normal_cursor_seq);
        let mut raw_events: Vec<(u64, v1::Event, Option<EventScope>)> = Vec::new();
        while scan_after < head {
            let env_p = env.clone();
            let epoch_p = epoch.clone();
            let after = scan_after;
            let page = daemon
                .query_ledger(move |conn| {
                    read_events(conn, &env_p, &epoch_p, after, head, EVENT_SCAN_PAGE_SIZE)
                })
                .await?;
            if page.is_empty() {
                let (digest, recommended_tools) = daemon.read(|state| {
                    synthesize_snapshot_expired(state, &ctx, head, "replay_gap", max_tokens)
                });
                return Ok(snapshot_expired_result(
                    digest,
                    recommended_tools,
                    "replay_gap",
                    head,
                    cursors,
                ));
            }
            if let Some((last_cursor, _, _)) = page.last() {
                scan_after = *last_cursor;
            }
            raw_events.extend(page);
        }

        let (critical_items, normal_items) = daemon.read(|state| {
            let mut critical = Vec::new();
            let mut normal = Vec::new();
            for (cursor, event, scope) in &raw_events {
                match classify_event(state, &ctx, *cursor, event, scope.as_ref()) {
                    Some(ClassifiedDelta::Critical(line))
                        if *cursor > cursors.critical_cursor_seq =>
                    {
                        critical.push((*cursor, line));
                    }
                    Some(ClassifiedDelta::Normal(line)) if *cursor > cursors.normal_cursor_seq => {
                        normal.push((*cursor, line));
                    }
                    _ => {}
                }
            }
            (critical, normal)
        });

        if critical_items.is_empty() && normal_items.is_empty() {
            return Ok(PreambleResult::Clean {
                pending_cursors: PendingDeltaCursors {
                    critical_cursor_seq: head,
                    normal_cursor_seq: head,
                    reset_on_snapshot_expired: false,
                },
            });
        }

        let hint_tools = recommended_reread_tools(ctx.role);
        let rendered = render_delta(
            &critical_items,
            &normal_items,
            &hint_tools,
            max_tokens,
            cursors,
            head,
        );
        let pending_cursors = PendingDeltaCursors {
            critical_cursor_seq: rendered.next_critical,
            normal_cursor_seq: rendered.next_normal,
            reset_on_snapshot_expired: false,
        };
        if rendered.text.is_empty() {
            return Ok(PreambleResult::Clean {
                pending_cursors: PendingDeltaCursors {
                    critical_cursor_seq: cursors.critical_cursor_seq,
                    normal_cursor_seq: cursors.normal_cursor_seq,
                    reset_on_snapshot_expired: false,
                },
            });
        }

        let estimated_tokens = estimate_tokens(&rendered.text);
        Ok(PreambleResult::Delta {
            text: rendered.text,
            estimated_tokens,
            critical_count: rendered.rendered_crit,
            normal_count: rendered.rendered_norm,
            deferred_normal_count: rendered.deferred_norm,
            deferred_critical_count: rendered.deferred_crit,
            pending_cursors,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use super::*;
    use crate::clock::ManualClock;
    use crate::daemon::DaemonConfig;
    use crate::fixture::{at, ids};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "akort-mcp-preamble-{label}-{}",
                uuid::Uuid::now_v7()
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn open_seeded(dir: &TempDir) -> Arc<AkortDaemon> {
        AkortDaemon::open(
            DaemonConfig::new(&dir.0)
                .with_clock(Arc::new(ManualClock::new(at(10, 50))))
                .with_atlas_seed(),
        )
        .expect("open seeded daemon")
    }

    fn role_contract(role: CanonicalRole) -> String {
        build_role_instructions(role, &[])
            .sections
            .into_iter()
            .filter(|section| section.id.starts_with("role_contract"))
            .map(|section| section.body)
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn f183_dag_shape_rules_are_in_coordinator_speccer_and_spec_reviewer_preambles() {
        let shape_rules = |role: CanonicalRole, text: &str| {
            let lower = text.to_lowercase();
            for needle in [
                "thin seam",
                "disjoint parallel fan-out",
                "thin wire-up",
                ">8 files",
                ">2 top-level modules",
                "never serialize disjoint work",
                "akort.plan_manage",
                "sole plan truth",
                "static html",
                "mermaid",
                "infodump the full dag into chat",
            ] {
                assert!(
                    lower.contains(needle),
                    "{role:?} contract lacks {needle:?}: {text}"
                );
            }
        };

        for role in [
            CanonicalRole::Root,
            CanonicalRole::SubCoordinator,
            CanonicalRole::Lead,
        ] {
            shape_rules(role, &role_contract(role));
        }

        let researcher = role_contract(CanonicalRole::Researcher);
        assert!(
            researcher.contains("speccer"),
            "Researcher preamble serves speccer: {researcher}"
        );
        shape_rules(CanonicalRole::Researcher, &researcher);

        let spec_reviewer = role_contract(CanonicalRole::SpecReviewer).to_lowercase();
        for needle in [
            "p1",
            "blocking_findings",
            "akort.review_submit",
            ">8 files",
            ">2 top-level modules",
            "serial",
        ] {
            assert!(
                spec_reviewer.contains(needle),
                "SpecReviewer contract lacks {needle:?}: {spec_reviewer}"
            );
        }
    }

    #[test]
    fn f183_every_role_section_stays_under_4000_bytes_and_lead_contract_under_1400() {
        for role in CanonicalRole::ALL {
            let instructions = build_role_instructions(
                role,
                &["claude", "codex", "opencode", "antigravity", "local-v1"],
            );
            instructions.verify_bounds().expect("within bounds");
            for section in &instructions.sections {
                assert!(
                    section.byte_len() <= MAX_SECTION_BYTES
                        && section.byte_len() < HARD_SECTION_LIMIT_BYTES,
                    "{} {} is {} bytes",
                    role.as_str(),
                    section.id,
                    section.byte_len()
                );
            }
        }
        let lead = role_contract(CanonicalRole::Lead);
        assert!(lead.len() < 1_400, "Lead contract is {} bytes", lead.len());
    }

    #[test]
    fn v1_cert_behavioral_workflows_are_explicit_in_role_contracts() {
        let sub_coord = role_contract(CanonicalRole::SubCoordinator);
        for needle in [
            "Initialize Project Docs",
            "akort.research",
            "akort.wave_manage(open) WITHOUT expected_count",
            "akort.spawn_lead(wave_id)",
            "akort.wave_manage(seal, wave_id)",
            "immediately in the same turn call akort.docs(upsert",
            "rel_path=\"overview.md\", expected_revision=0)",
        ] {
            assert!(
                sub_coord.contains(needle),
                "SubCoordinator lacks {needle:?}"
            );
        }

        let lead = role_contract(CanonicalRole::Lead);
        for needle in [
            "file locks",
            "seam contracts",
            "escalate mission-level structural changes",
            "blocked decisions",
            "root-cause fixes",
            "full invariant class",
            "invariant class",
            "production-helper",
            "ONLY exact named paths",
            "stage_update(evidence_ref|waive_reason) ONLY delegation check",
            "never pre-satisfy completion checks",
            "stage_check_unmet nudge",
            "Delta(no ask_parent/research)",
            "list_findings",
            "finding_manage(triage,omit assignee)",
            "implement immediately",
            "LeadScope(no ask_parent/update/implement;<=2 subtree_read): ONLY",
            "scope_manage(check_criteria)",
            "lane_verify(verify,node_id)",
            "On lead_delegation_nudge, same turn run ALL 3: implement(even if spawned)->lane_verify(verify,node_id)->lane_complete(mark_done,node_id)(no escalate).",
        ] {
            assert!(lead.contains(needle), "Lead lacks {needle:?}");
        }

        let implementer = role_contract(CanonicalRole::Implementer);
        for needle in [
            "If a task needs an edit outside your granted file locks, ask parent FIRST via akort.ask_parent",
            "Always wrap shared-resource work",
            "akort.ask_parent",
            "akort.lease_manage acquire -> release",
            "holder_id",
            "akort.docs(for_files) followed by bounded akort.docs(read)",
            "akort.lease_manage(release, lease_id) in the SAME turn",
            "never leave a lease held at turn end",
        ] {
            assert!(implementer.contains(needle), "Implementer lacks {needle:?}");
        }

        let spec_reviewer = role_contract(CanonicalRole::SpecReviewer);
        assert!(
            spec_reviewer.contains(
                "After review_submit, reply in 1-2 short plain sentences with NO arrow chains (->) or edge lists."
            ),
            "SpecReviewer lacks concise plain-text reply guidance"
        );
    }

    #[test]
    fn static_role_instructions_place_static_prefix_before_unique_ids_under_3800_bytes() {
        let adapters = ["claude", "codex", "opencode", "antigravity", "local-v1"];
        for role in CanonicalRole::ALL {
            let base = build_role_instructions(role, &adapters);
            base.verify_bounds().expect("static sections within 3800B");

            let ctx_a = RoleInstructionContext {
                mission_id: "mission-alpha-111".into(),
                agent_id: "agent-alpha-001".into(),
                thread_id: "thread-alpha-001".into(),
                depth: 2,
                worktree_path: Some("/worktrees/mission-alpha/lane-1".into()),
                owned_files: (0..220)
                    .map(|i| format!("crates/akort-daemon/src/generated/file_{i:03}.rs"))
                    .collect(),
                stages: (0..6)
                    .map(|ord| StageSpecSummary {
                        stage_id: format!("stage-{ord}"),
                        ordinal: ord,
                        name: format!("Stage {ord}"),
                        checks: vec![format!("check-{ord}-a"), format!("check-{ord}-b")],
                    })
                    .collect(),
            };
            let ctx_b = RoleInstructionContext {
                mission_id: "mission-beta-222".into(),
                agent_id: "agent-beta-009".into(),
                thread_id: "thread-beta-009".into(),
                depth: 2,
                worktree_path: Some("/worktrees/mission-beta/lane-9".into()),
                owned_files: vec!["crates/akort-daemon/src/lib.rs".into()],
                stages: vec![],
            };

            let inst_a = base.with_session_context(&ctx_a);
            let inst_b = base.with_session_context(&ctx_b);
            inst_a
                .verify_bounds()
                .expect("dynamic split sections within 3800B");
            inst_b
                .verify_bounds()
                .expect("sibling sections within 3800B");

            for section in &inst_a.sections {
                assert!(
                    section.byte_len() <= MAX_SECTION_BYTES
                        && section.byte_len() < HARD_SECTION_LIMIT_BYTES,
                    "role {} section {} exceeded 3800B ({})",
                    role.as_str(),
                    section.id,
                    section.byte_len()
                );
            }

            let prefix_a = inst_a.static_prefix();
            let prefix_b = inst_b.static_prefix();
            assert_eq!(
                prefix_a,
                prefix_b,
                "siblings of role {} must share byte-identical static prefix",
                role.as_str()
            );
            let rendered_a = inst_a.render();
            assert!(rendered_a.starts_with(&prefix_a));
            assert!(!prefix_a.contains(&ctx_a.mission_id));
            assert!(!prefix_a.contains(&ctx_a.agent_id));
            assert!(!prefix_a.contains(&ctx_a.thread_id));
            assert!(rendered_a[prefix_a.len()..].contains(&ctx_a.agent_id));
        }
    }

    #[tokio::test]
    async fn clean_preamble_emits_zero_bytes_when_no_new_events_exist() {
        let dir = TempDir::new("clean");
        let daemon = open_seeded(&dir);
        let builder = DeltaPreambleBuilder::new();

        initialize_cursors_at_head(&daemon, "agent-w001")
            .await
            .expect("init cursors");
        let res = builder
            .build(&daemon, "agent-w001", Some(daemon.stream_epoch()))
            .await
            .expect("build clean preamble");
        assert!(res.is_clean());
        assert_eq!(res.as_str(), "");
        assert_eq!(res.as_str().len(), 0);
        assert_eq!(res.estimated_tokens(), 0);

        daemon.shutdown();
    }

    #[tokio::test]
    async fn critical_preempts_normal_without_skipping_normal_and_replays_until_committed() {
        let dir = TempDir::new("dual-cursor");
        let daemon = open_seeded(&dir);
        let builder = DeltaPreambleBuilder::new();

        initialize_cursors_at_head(&daemon, "agent-w001")
            .await
            .expect("init cursors");

        for i in 0..45u64 {
            daemon
                .host(move |tx| {
                    let mut node = tx
                        .get::<v1::PlanNode>(ids::NODE_MAP_VIEW)
                        .cloned()
                        .expect("node");
                    node.revision += 1;
                    node.title = Some(format!(
                        "Map view update iteration {i:02} with extra detail"
                    ));
                    tx.put(node);
                    Ok(())
                })
                .await
                .expect("host")
                .expect("put normal node");
        }

        let normal_tail_cursor = daemon.head();

        daemon
            .host(|tx| {
                let mut mission = tx
                    .get::<v1::Mission>(ids::MISSION_LIVE)
                    .cloned()
                    .expect("mission");
                mission.pause_phase = Some(v1::PausePhase::Paused as i32);
                tx.put(mission);

                tx.put(v1::FileLock {
                    r#ref: Some(tx.make_ref("file_locks", "atlas-app:src/map.rs", 1)),
                    repo_id: "atlas-app".into(),
                    canonical_path: "src/map.rs".into(),
                    holder_lane_id: ids::NODE_MAP_VIEW.into(),
                    ownership_version: 1,
                    grant_ref: Some(tx.make_ref("grants", "grant-test", 1)),
                    acquired_at: None,
                });
                tx.remove::<v1::FileLock>("atlas-app:src/map.rs");
                Ok(())
            })
            .await
            .expect("host")
            .expect("emit critical events");

        let head_after_critical = daemon.head();
        assert!(head_after_critical > normal_tail_cursor);

        let first = builder
            .build(&daemon, "agent-w001", Some(daemon.stream_epoch()))
            .await
            .expect("build first delta");
        let first_replay = builder
            .build(&daemon, "agent-w001", Some(daemon.stream_epoch()))
            .await
            .expect("crash replay before commit must return identical delta");
        assert_eq!(first, first_replay);

        let PreambleResult::Delta {
            ref text,
            estimated_tokens,
            critical_count,
            normal_count,
            deferred_normal_count,
            deferred_critical_count,
            pending_cursors,
        } = first
        else {
            panic!("expected Delta preamble, got {first:?}");
        };
        assert!(estimated_tokens <= MAX_DELTA_PREAMBLE_TOKENS);
        assert!(text.len() <= MAX_DELTA_PREAMBLE_BYTES);
        assert!(critical_count >= 2);
        assert_eq!(deferred_critical_count, 0);
        assert!(deferred_normal_count > 0);
        assert_eq!(pending_cursors.critical_cursor_seq, head_after_critical);
        assert!(
            pending_cursors.normal_cursor_seq < normal_tail_cursor,
            "critical events must never advance normal_cursor_seq past unrendered normal events"
        );
        let crit_pos = text.find("[DELTA CRITICAL]").expect("critical header");
        if normal_count > 0 {
            let norm_pos = text.find("[DELTA NORMAL]").expect("normal header");
            assert!(crit_pos < norm_pos, "critical must precede normal");
        }
        assert!(text.contains("[Pause]"));
        assert!(text.contains("[FileLockRevoke]"));

        commit_delivered_cursors(&daemon, "agent-w001", pending_cursors)
            .await
            .expect("commit turn 1 cursors");

        let mut total_normal = normal_count;
        let mut turns = 1usize;
        loop {
            turns += 1;
            assert!(turns < 20, "drain loop must converge");
            let next = builder
                .build(&daemon, "agent-w001", Some(daemon.stream_epoch()))
                .await
                .expect("build next delta");
            match next {
                PreambleResult::Clean { .. } => break,
                PreambleResult::Delta {
                    ref text,
                    estimated_tokens,
                    critical_count,
                    normal_count: n,
                    pending_cursors: next_cursors,
                    ..
                } => {
                    assert!(estimated_tokens <= MAX_DELTA_PREAMBLE_TOKENS);
                    assert!(text.len() <= MAX_DELTA_PREAMBLE_BYTES);
                    assert_eq!(
                        critical_count, 0,
                        "committed critical events must not replay"
                    );
                    assert!(n > 0);
                    total_normal += n;
                    commit_delivered_cursors(&daemon, "agent-w001", next_cursors)
                        .await
                        .expect("commit next cursors");
                }
                PreambleResult::SnapshotExpired { .. } => {
                    panic!("unexpected snapshot expiry during normal drain");
                }
            }
        }
        assert_eq!(
            total_normal, 45,
            "all 45 normal events must be delivered without skipping"
        );

        daemon.shutdown();
    }

    #[tokio::test]
    async fn snapshot_expired_triggers_on_epoch_mismatch_pruned_log_and_ahead_cursor() {
        let dir = TempDir::new("snapshot-expired");
        let daemon = open_seeded(&dir);
        let builder = DeltaPreambleBuilder::new();

        initialize_cursors_at_head(&daemon, "agent-w001")
            .await
            .expect("init cursors");

        let epoch_res = builder
            .build(&daemon, "agent-w001", Some("stale-epoch-000"))
            .await
            .expect("epoch mismatch");
        assert!(epoch_res.is_snapshot_expired());
        assert!(epoch_res.estimated_tokens() <= MAX_DELTA_PREAMBLE_TOKENS);
        assert!(epoch_res.as_str().contains("[SNAPSHOT_EXPIRED]"));
        assert!(epoch_res.as_str().contains("akort.plan_manage"));

        let ahead = daemon.head() + 500;
        commit_delivered_cursors(
            &daemon,
            "agent-w001",
            PendingDeltaCursors {
                critical_cursor_seq: ahead,
                normal_cursor_seq: ahead,
                reset_on_snapshot_expired: true,
            },
        )
        .await
        .expect("set cursor ahead of head");
        let ahead_res = builder
            .build(&daemon, "agent-w001", Some(daemon.stream_epoch()))
            .await
            .expect("ahead cursor expired");
        assert!(ahead_res.is_snapshot_expired());
        commit_delivered_cursors(&daemon, "agent-w001", ahead_res.pending_cursors())
            .await
            .expect("commit reset cursors");
        let after_reset = builder
            .build(&daemon, "agent-w001", Some(daemon.stream_epoch()))
            .await
            .expect("clean after reset commit");
        assert!(after_reset.is_clean());

        for i in 0..5u64 {
            daemon
                .host(move |tx| {
                    let mut node = tx
                        .get::<v1::PlanNode>(ids::NODE_MAP_VIEW)
                        .cloned()
                        .expect("node");
                    node.revision += 1;
                    node.title = Some(format!("prune-test-{i}"));
                    tx.put(node);
                    Ok(())
                })
                .await
                .expect("host")
                .expect("emit events");
        }
        let current_head = daemon.head();
        daemon
            .host(move |tx| {
                tx.sql
                    .execute(
                        "DELETE FROM event_log WHERE cursor < ?1",
                        params![(current_head.saturating_sub(1)) as i64],
                    )
                    .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
                Ok(())
            })
            .await
            .expect("host")
            .expect("prune event_log");
        commit_delivered_cursors(
            &daemon,
            "agent-w001",
            PendingDeltaCursors {
                critical_cursor_seq: 1,
                normal_cursor_seq: 1,
                reset_on_snapshot_expired: true,
            },
        )
        .await
        .expect("rewind cursors below retention");

        let pruned_res = builder
            .build(&daemon, "agent-w001", Some(daemon.stream_epoch()))
            .await
            .expect("pruned log triggers snapshot expired");
        assert!(pruned_res.is_snapshot_expired());
        assert!(pruned_res.estimated_tokens() <= MAX_DELTA_PREAMBLE_TOKENS);
        assert!(pruned_res.as_str().len() <= MAX_DELTA_PREAMBLE_BYTES);

        daemon.shutdown();
    }

    fn lines(range: std::ops::RangeInclusive<u64>, body: &str) -> Vec<(u64, String)> {
        range
            .map(|cursor| (cursor, format!("[{cursor}] {body}")))
            .collect()
    }

    fn cursors_at(critical: u64, normal: u64) -> DeltaCursorState {
        DeltaCursorState {
            critical_cursor_seq: critical,
            normal_cursor_seq: normal,
        }
    }

    fn assert_whole_entries(
        text: &str,
        entries: impl IntoIterator<Item = (u64, String)>,
        rendered: usize,
    ) {
        let entries: Vec<String> = entries.into_iter().map(|(_, line)| line).collect();
        let found = text
            .lines()
            .filter(|l| entries.iter().any(|e| e == l))
            .count();
        assert_eq!(found, rendered, "{text}");
        for line in text.lines() {
            let known = entries.iter().any(|e| e == line)
                || line.starts_with("[DELTA ")
                || line.starts_with("[OVERFLOW]");
            assert!(known, "clipped or foreign line {line:?} in {text:?}");
        }
    }

    #[test]
    fn estimator_over_counts_non_ascii_digits_and_punctuation() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("日本語"), 9);
        assert_eq!(estimate_tokens(r#"{"a":1}"#), 7);
        assert!(estimate_tokens("hello world") >= "hello world".len() / 4);
    }

    #[test]
    fn tiny_budget_never_advances_cursors_past_unserialized_events() {
        let critical = lines(
            11..=13,
            "critical lock revoked on src/map.rs by the owner lane",
        );
        let normal = lines(
            14..=16,
            "normal status update with some extra detail attached",
        );
        let tools = recommended_reread_tools(CanonicalRole::Lead);
        let start = cursors_at(10, 10);
        for max_tokens in 1..120 {
            let r = render_delta(&critical, &normal, &tools, max_tokens, start, 16);
            assert!(
                estimate_tokens(&r.text) <= max_tokens,
                "{max_tokens}: {}",
                r.text
            );
            assert_whole_entries(
                &r.text,
                critical.iter().chain(&normal).cloned(),
                r.rendered_crit + r.rendered_norm,
            );
            let expected_crit = if r.rendered_crit == critical.len() {
                16
            } else {
                critical
                    .get(r.rendered_crit.wrapping_sub(1))
                    .map_or(10, |e| e.0)
            };
            assert_eq!(r.next_critical, expected_crit, "{max_tokens}");
            if r.rendered_crit < critical.len() {
                assert_eq!(r.next_normal, 10, "normal must wait behind critical");
            } else if r.rendered_norm < normal.len() && r.deferred_norm > 0 {
                let expected = normal
                    .get(r.rendered_norm.wrapping_sub(1))
                    .map_or(10, |e| e.0);
                assert_eq!(r.next_normal, expected, "{max_tokens}");
            }
        }
    }

    #[test]
    fn omitted_normal_events_stay_queued_and_are_re_offered() {
        let body = "x".repeat(200);
        let normal = lines(21..=23, &body);
        let tools = recommended_reread_tools(CanonicalRole::Lead);
        let r = render_delta(&[], &normal, &tools, 70, cursors_at(20, 20), 25);
        assert_eq!(r.rendered_norm, 0);
        assert_eq!(r.deferred_norm, 3);
        assert_eq!(
            r.text,
            "[OVERFLOW] 3 more events; read via akort.plan_manage/akort.subtree_read"
        );
        assert!(estimate_tokens(&r.text) <= 70);
        assert_eq!(r.next_normal, 20);

        let r = render_delta(&[], &normal, &tools, 3, cursors_at(20, 20), 25);
        assert_eq!(r.text, "");
        assert_eq!((r.next_critical, r.next_normal), (25, 20));

        let again = render_delta(&[], &normal, &tools, 70, cursors_at(25, r.next_normal), 25);
        assert_eq!(again.deferred_norm, 3);
        assert_eq!(again.next_normal, 20);
    }

    #[test]
    fn critical_events_are_never_summarized_away() {
        let critical = lines(31..=32, &"y".repeat(200));
        let normal = lines(33..=33, "normal");
        let tools = recommended_reread_tools(CanonicalRole::Lead);
        let r = render_delta(&critical, &normal, &tools, 70, cursors_at(30, 30), 33);
        assert_eq!(r.rendered_crit, 0);
        assert_eq!((r.next_critical, r.next_normal), (30, 30));
        assert!(!r.text.contains("not shown"));
    }

    #[test]
    fn worst_case_non_ascii_json_events_stay_under_the_cap() {
        let json = format!(
            r#"{{"k":"{}","n":[1,2,3,4,5,6,7,8,9]}}"#,
            "日本語".repeat(14)
        );
        let critical = lines(1..=40, &json);
        let normal = lines(41..=140, &json);
        let tools = recommended_reread_tools(CanonicalRole::Root);
        let r = render_delta(
            &critical,
            &normal,
            &tools,
            MAX_DELTA_PREAMBLE_TOKENS,
            cursors_at(0, 0),
            140,
        );
        assert!(estimate_tokens(&r.text) <= MAX_DELTA_PREAMBLE_TOKENS);
        assert!(r.text.chars().count() <= MAX_DELTA_PREAMBLE_TOKENS);
        assert!(r.rendered_crit > 0 && r.deferred_crit > 0);
        assert_whole_entries(
            &r.text,
            critical.iter().chain(&normal).cloned(),
            r.rendered_crit,
        );
    }

    #[tokio::test]
    async fn tiny_budget_build_keeps_cursors_and_emits_zero_bytes() {
        let dir = TempDir::new("tiny-budget");
        let daemon = open_seeded(&dir);
        initialize_cursors_at_head(&daemon, "agent-w001")
            .await
            .expect("init cursors");
        let before = read_cursors(&daemon, "agent-w001").await.expect("cursors");
        for i in 0..3u64 {
            daemon
                .host(move |tx| {
                    let mut node = tx
                        .get::<v1::PlanNode>(ids::NODE_MAP_VIEW)
                        .cloned()
                        .expect("node");
                    node.revision += 1;
                    node.title = Some(format!("tiny-{i}"));
                    tx.put(node);
                    Ok(())
                })
                .await
                .expect("host")
                .expect("emit normal event");
        }

        let tiny = DeltaPreambleBuilder::new().with_max_tokens(1);
        let res = tiny
            .build(&daemon, "agent-w001", Some(daemon.stream_epoch()))
            .await
            .expect("tiny build");
        assert!(res.is_clean());
        assert_eq!(res.as_str(), "");
        assert_eq!(
            res.pending_cursors().critical_cursor_seq,
            before.critical_cursor_seq
        );
        assert_eq!(
            res.pending_cursors().normal_cursor_seq,
            before.normal_cursor_seq
        );

        let expired = tiny
            .build(&daemon, "agent-w001", Some("stale-epoch-000"))
            .await
            .expect("tiny expired build");
        assert!(expired.is_clean(), "{expired:?}");
        assert_eq!(
            expired.pending_cursors().normal_cursor_seq,
            before.normal_cursor_seq
        );

        let small = DeltaPreambleBuilder::new().with_max_tokens(48);
        let expired = small
            .build(&daemon, "agent-w001", Some("stale-epoch-000"))
            .await
            .expect("small expired build");
        assert!(expired.is_snapshot_expired());
        assert!(expired.estimated_tokens() <= 48);
        assert!(expired.as_str().starts_with("[SNAPSHOT_EXPIRED] cut="));
        assert_eq!(expired.pending_cursors().normal_cursor_seq, daemon.head());

        daemon.shutdown();
    }

    #[test]
    fn overflow_pointer_names_plan_manage_and_subtree_read() {
        let lead_tools = recommended_reread_tools(CanonicalRole::Lead);
        let pointer = format_overflow_pointer(0, 7, &lead_tools);
        assert_eq!(
            pointer,
            "[OVERFLOW] 7 more events; read via akort.plan_manage/akort.subtree_read"
        );
        assert!(format_overflow_pointer(1, 0, &[]).ends_with("read via akort.plan_manage"));
        for role in CanonicalRole::ALL {
            for tool in recommended_reread_tools(role) {
                assert!(
                    McpTool::from_name(&tool).is_some(),
                    "{tool} is not a catalog tool"
                );
            }
        }
    }

    #[test]
    fn doc_hints_render_bounded_pointers_and_nothing_when_empty() {
        let base = build_role_instructions(CanonicalRole::Implementer, &[]);
        assert_eq!(
            render_doc_hints(&NoDocHints.matching_doc_ids("agent-w001", &["a.rs".into()])),
            ""
        );
        assert_eq!(base.with_doc_hints(&[]), base);

        let hints: Vec<DocHint> = (0..12)
            .map(|i| DocHint {
                id: format!("doc-{i:02}"),
                summary: format!("background summary number {i} for the matching owned path"),
                kind: if i == 7 {
                    DocKind::Invariant
                } else {
                    DocKind::Background
                },
            })
            .collect();
        let rendered = render_doc_hints(&hints);
        assert!(
            estimate_tokens(&rendered) <= MAX_DOC_HINT_TOKENS,
            "{rendered}"
        );
        assert!(
            rendered.starts_with("- [kind=invariant] doc-07 — "),
            "{rendered}"
        );
        assert!(!rendered.contains("doc-11"));
        let with_docs = base.with_doc_hints(&hints);
        with_docs.verify_bounds().expect("bounded");
        assert_eq!(with_docs.static_prefix(), base.static_prefix());
        assert!(
            with_docs
                .render()
                .contains("## Matching Docs\n- [kind=invariant] doc-07")
        );
    }

    #[tokio::test]
    async fn advisories_reach_only_the_parent_lead_on_the_normal_stream() {
        use crate::mcp::advisories::{AdvisoryKind, AdvisoryTracker, AdvisoryTrigger};

        let dir = TempDir::new("advisory");
        let daemon = open_seeded(&dir);
        daemon
            .host(|tx| {
                for (id, parent, role) in [
                    ("agent-adv-lead", ids::AGENT_COORDINATOR, "lead"),
                    ("agent-adv-worker", "agent-adv-lead", "implementer"),
                    ("agent-adv-root-child", ids::AGENT_COORDINATOR, "researcher"),
                ] {
                    tx.internal()
                        .agents
                        .entry(id.into())
                        .or_default()
                        .mission_id = ids::MISSION_LIVE.into();
                    tx.put(v1::Agent {
                        r#ref: Some(tx.make_ref("agents", id, 1)),
                        parent_id: Some(parent.into()),
                        thread_id: format!("thread-{id}"),
                        role_key: role.into(),
                        state: Some(v1::AgentState::Running as i32),
                        ..Default::default()
                    });
                }
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed agents");
        for agent in ["agent-adv-lead", "agent-adv-worker", ids::AGENT_COORDINATOR] {
            initialize_cursors_at_head(&daemon, agent)
                .await
                .expect("init");
        }

        let trigger = |agent: &str, kind| AdvisoryTrigger {
            kind,
            agent_id: agent.into(),
            context_tokens: 151_000,
            input_tokens: 0,
            tool_calls: 31,
            elapsed: std::time::Duration::ZERO,
        };
        let tracker = AdvisoryTracker::new();
        let to = tracker
            .deliver(
                &daemon,
                &trigger("agent-adv-worker", AdvisoryKind::HighContext),
            )
            .await
            .expect("deliver");
        assert_eq!(to.as_deref(), Some("agent-adv-lead"));
        let to_root = tracker
            .deliver(
                &daemon,
                &trigger("agent-adv-root-child", AdvisoryKind::ResearchCheckin),
            )
            .await
            .expect("deliver");
        assert_eq!(to_root, None, "advisories never wake Root");

        let builder = DeltaPreambleBuilder::new();
        let lead = builder
            .build(&daemon, "agent-adv-lead", Some(daemon.stream_epoch()))
            .await
            .expect("lead preamble");
        let PreambleResult::Delta {
            ref text,
            critical_count,
            normal_count,
            ..
        } = lead
        else {
            panic!("expected delta, got {lead:?}");
        };
        assert_eq!((critical_count, normal_count), (0, 1));
        assert!(text.starts_with("[DELTA NORMAL]\n"), "{text}");
        assert!(
            text.contains("[Advisory] Advisory: agent-adv-worker reached 151k context (31 calls).")
        );
        assert!(text.contains(
            "favor spawning fresh narrow slices instead of growing one monolithic worker."
        ));

        for other in [ids::AGENT_COORDINATOR, "agent-adv-worker"] {
            let res = builder
                .build(&daemon, other, Some(daemon.stream_epoch()))
                .await
                .expect("build");
            assert!(res.is_clean(), "{other} must not see the advisory: {res:?}");
            assert_eq!(res.as_str().len(), 0);
        }
        daemon.shutdown();
    }
}
