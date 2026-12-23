//! ROI telemetry writers (migration 0007 tables) and the server-side `GetMissionRoiSummary`.
// Review and guardrail producers land with the Track A/B decisions.
#![allow(dead_code)]

use std::sync::Arc;

use akort_proto::v1;
use chrono::{DateTime, Utc};
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};

use crate::daemon::AkortDaemon;
use crate::error::{DaemonError, Rejection, issue};
use crate::storage::Tx;

pub use crate::error::{GuardrailEvent, GuardrailKind};

/// A stratum or paired comparison is reported only from this many samples.
const MIN_STRATUM_SAMPLE: u64 = 10;
/// `changed_files_count` strata, in wire order; upper bounds are inclusive.
const FILE_STRATA: [(&str, u64); 4] = [("1-3", 3), ("4-10", 10), ("11-25", 25), ("26+", u64::MAX)];

/// `review_telemetry.review_kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewKind {
    SpecInitial,
    SpecDelta,
    CodeInitial,
    CodeRereview,
}

impl ReviewKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SpecInitial => "spec_initial",
            Self::SpecDelta => "spec_delta",
            Self::CodeInitial => "code_initial",
            Self::CodeRereview => "code_rereview",
        }
    }
}

/// One `review_telemetry` row.
#[derive(Debug, Clone, PartialEq)]
pub struct ReviewRecord {
    pub review_id: String,
    pub mission_id: String,
    pub plan_id: Option<String>,
    pub plan_node_id: Option<String>,
    pub review_kind: ReviewKind,
    pub review_slot_id: Option<String>,
    /// The review round.
    pub slot_use_ordinal: u32,
    pub reviewer_agent_id: String,
    pub verdict: v1::Verdict,
    pub blocking_count: u64,
    pub followup_count: u64,
    pub changed_files_count: Option<u64>,
    pub review_input_tokens: u64,
    pub review_cost_micros: Option<u64>,
    /// The previous round's `review_id`.
    pub baseline_review_id: Option<String>,
    pub fix_round_cost_micros: Option<u64>,
}

/// One `usage_calls` row (harness hook H1); the writer assigns `call_ordinal`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageCall {
    pub event_id: String,
    pub mission_id: String,
    pub agent_id: String,
    pub parent_agent_id: Option<String>,
    pub plan_node_id: Option<String>,
    pub role_key: String,
    pub is_coordinator: bool,
    pub account_key: String,
    pub harness_key: String,
    pub model_key: String,
    pub uncached_in_tokens: u64,
    pub cached_read_tokens: u64,
    pub cache_write_5m_tokens: u64,
    pub cache_write_1h_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub context_window_tokens: u64,
    pub long_ctx_tier_hit: bool,
    pub compaction_occurred: bool,
    pub pre_compact_tokens: Option<u64>,
    pub cost_micros: Option<u64>,
    pub root_model_cost_micros: Option<u64>,
    pub occurred_at: DateTime<Utc>,
}

/// Receives per-call usage from the harness (hook H1).
pub trait UsageCallSink: Send + Sync {
    fn record_usage_call(&self, call: &UsageCall);
}

/// Daemon-backed `UsageCallSink` writing `usage_calls`.
pub struct UsageCallWriter {
    daemon: Arc<AkortDaemon>,
    completion: Option<tokio::sync::mpsc::UnboundedSender<String>>,
}

impl UsageCallWriter {
    pub fn new(daemon: Arc<AkortDaemon>) -> Self {
        Self {
            daemon,
            completion: None,
        }
    }

    /// Sends each call's `event_id` once its write committed (a duplicate no-op included), for callers that must
    /// observe the write landing.
    pub fn with_completion(
        mut self,
        completion: tokio::sync::mpsc::UnboundedSender<String>,
    ) -> Self {
        self.completion = Some(completion);
        self
    }

    /// Queues the write on the daemon writer; `None` when no runtime is available.
    fn dispatch(&self, call: &UsageCall) -> Option<tokio::task::JoinHandle<()>> {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(event_id = %call.event_id, "usage call dropped: no async runtime");
            return None;
        };
        let daemon = Arc::clone(&self.daemon);
        let completion = self.completion.clone();
        let call = call.clone();
        Some(runtime.spawn(async move {
            let event_id = call.event_id.clone();
            let outcome = daemon.host(move |tx| record_usage_call(tx, &call)).await;
            if !matches!(outcome, Ok(Ok(()))) {
                tracing::warn!(%event_id, ?outcome, "usage call not recorded");
            } else if let Some(completion) = completion {
                let _ = completion.send(event_id);
            }
        }))
    }
}

impl UsageCallSink for UsageCallWriter {
    fn record_usage_call(&self, call: &UsageCall) {
        self.dispatch(call);
    }
}

/// The receipt identity a command is deduplicated on (`receipts` uniqueness).
#[derive(Debug, Clone, Copy)]
pub struct ReceiptKey<'a> {
    pub actor: &'a str,
    pub device_id: &'a str,
    pub environment_id: &'a str,
    pub request_id: &'a str,
}

fn db_rejection(error: rusqlite::Error) -> Rejection {
    tracing::error!(%error, "telemetry write failed");
    issue(v1::IssueCode::Unsupported)
}

fn db_int(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn db_uint(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

const fn verdict_str(verdict: v1::Verdict) -> &'static str {
    match verdict {
        v1::Verdict::Approve => "approve",
        v1::Verdict::RequestChanges => "request_changes",
        v1::Verdict::Reject => "reject",
    }
}

fn insert_review(
    sql: &Connection,
    now: DateTime<Utc>,
    review: &ReviewRecord,
) -> rusqlite::Result<()> {
    sql.prepare_cached(
        "INSERT OR IGNORE INTO review_telemetry (
            review_id, mission_id, plan_id, plan_node_id, review_kind, review_slot_id,
            slot_use_ordinal, reviewer_agent_id, verdict, blocking_count, followup_count,
            changed_files_count, review_input_tokens, review_cost_micros, baseline_review_id,
            fix_round_cost_micros, occurred_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
    )?
    .execute(params![
        review.review_id,
        review.mission_id,
        review.plan_id,
        review.plan_node_id,
        review.review_kind.as_str(),
        review.review_slot_id,
        review.slot_use_ordinal,
        review.reviewer_agent_id,
        verdict_str(review.verdict),
        db_int(review.blocking_count),
        db_int(review.followup_count),
        review.changed_files_count.map(db_int),
        db_int(review.review_input_tokens),
        review.review_cost_micros.map(db_int),
        review.baseline_review_id,
        review.fix_round_cost_micros.map(db_int),
        now.to_rfc3339(),
    ])?;
    Ok(())
}

fn insert_guardrail(
    sql: &Connection,
    event_id: &str,
    now: DateTime<Utc>,
    event: &GuardrailEvent,
) -> rusqlite::Result<()> {
    sql.prepare_cached(
        "INSERT OR IGNORE INTO guardrail_events (event_id, mission_id, kind, plan_node_id, detail, occurred_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?
    .execute(params![
        event_id,
        event.mission_id,
        event.kind.as_str(),
        event.plan_node_id,
        event.detail,
        now.to_rfc3339(),
    ])?;
    Ok(())
}

/// The `usage_calls` row for `agent_id`'s `sample`: mission, role and parent from `state`, harness, account and model from the producing session.
pub(crate) fn usage_call_for(
    state: &crate::DaemonState,
    agent_id: &str,
    sample: &crate::mcp::advisories::UsageSample,
    occurred_at: DateTime<Utc>,
) -> Option<UsageCall> {
    let (session, call) = (sample.session.as_ref()?, sample.call.as_ref()?);
    let agent = state.get::<v1::Agent>(agent_id)?;
    let meta = state.internal.agents.get(agent_id)?;
    Some(UsageCall {
        event_id: crate::harness::pool::usage_event_id(agent_id, session, &call.call_key),
        mission_id: meta.mission_id.clone(),
        agent_id: agent_id.to_owned(),
        parent_agent_id: agent.parent_id.clone(),
        plan_node_id: None,
        is_coordinator: crate::authz::CanonicalRole::parse(&agent.role_key).is_some_and(|role| {
            matches!(
                role,
                crate::authz::CanonicalRole::Root
                    | crate::authz::CanonicalRole::SubCoordinator
                    | crate::authz::CanonicalRole::Lead
            )
        }),
        role_key: agent.role_key.clone(),
        account_key: session.account_key.clone(),
        harness_key: session.harness_key.clone(),
        model_key: call.model_key.clone(),
        uncached_in_tokens: call.uncached_input_tokens,
        cached_read_tokens: call.cached_read_tokens,
        cache_write_5m_tokens: call.cache_write_5m_tokens,
        cache_write_1h_tokens: call.cache_write_1h_tokens,
        output_tokens: call.output_tokens,
        reasoning_tokens: call.reasoning_tokens,
        context_window_tokens: call.context_window_tokens,
        cost_micros: call.cost_micros,
        occurred_at,
        ..UsageCall::default()
    })
}

/// Inserts the `usage_calls` row under the agent's next `call_ordinal` and projects it as the `usage` row clients read; a repeated `event_id` changes nothing.
pub(crate) fn record_usage_call(tx: &mut Tx, call: &UsageCall) -> Result<(), Rejection> {
    if !insert_usage_call(tx.sql, call).map_err(db_rejection)? {
        return Ok(());
    }
    tx.put(v1::UsageSample {
        r#ref: Some(tx.make_ref("usage", &call.event_id, 1)),
        event_id: call.event_id.clone(),
        account_key: call.account_key.clone(),
        agent_id: call.agent_id.clone(),
        model_key: call.model_key.clone(),
        input_tokens: call.uncached_in_tokens,
        output_tokens: call.output_tokens,
        cached_tokens: call.cached_read_tokens,
        cost_micros: call.cost_micros,
        occurred_at: Some(crate::clock::ts(call.occurred_at)),
        cache_write_5m_tokens: call.cache_write_5m_tokens,
        cache_write_1h_tokens: call.cache_write_1h_tokens,
        reasoning_tokens: call.reasoning_tokens,
        context_window_tokens: (call.context_window_tokens > 0)
            .then_some(call.context_window_tokens),
        long_context_tier_hit: call.long_ctx_tier_hit,
        compaction_occurred: call.compaction_occurred,
        role_key: call.role_key.clone(),
        is_coordinator: call.is_coordinator,
        root_model_cost_micros: call.root_model_cost_micros,
    });
    Ok(())
}

/// True when the row was new.
fn insert_usage_call(sql: &Connection, call: &UsageCall) -> rusqlite::Result<bool> {
    let inserted = sql
        .prepare_cached(
            "INSERT OR IGNORE INTO usage_calls (
            event_id, mission_id, agent_id, parent_agent_id, plan_node_id, role_key, is_coordinator,
            account_key, harness_key, model_key, call_ordinal, uncached_in_tokens, cached_read_tokens,
            cache_write_5m_tokens, cache_write_1h_tokens, output_tokens, reasoning_tokens,
            context_window_tokens, long_ctx_tier_hit, compaction_occurred, pre_compact_tokens,
            cost_micros, root_model_cost_micros, occurred_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
            (SELECT COALESCE(MAX(call_ordinal), 0) + 1 FROM usage_calls WHERE agent_id = ?3),
            ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23)",
        )?
        .execute(params![
            call.event_id,
            call.mission_id,
            call.agent_id,
            call.parent_agent_id,
            call.plan_node_id,
            call.role_key,
            call.is_coordinator,
            call.account_key,
            call.harness_key,
            call.model_key,
            db_int(call.uncached_in_tokens),
            db_int(call.cached_read_tokens),
            db_int(call.cache_write_5m_tokens),
            db_int(call.cache_write_1h_tokens),
            db_int(call.output_tokens),
            db_int(call.reasoning_tokens),
            db_int(call.context_window_tokens),
            call.long_ctx_tier_hit,
            call.compaction_occurred,
            call.pre_compact_tokens.map(db_int),
            call.cost_micros.map(db_int),
            call.root_model_cost_micros.map(db_int),
            call.occurred_at.to_rfc3339(),
        ])?;
    Ok(inserted > 0)
}

/// Writes one `review_telemetry` row in the deciding tx; `review_id` is the idempotency key.
pub fn record_review(tx: &mut Tx, review: &ReviewRecord) -> Result<(), Rejection> {
    insert_review(tx.sql, tx.now, review).map_err(db_rejection)
}

/// Writes one `guardrail_events` row in the deciding tx (accepted decisions).
pub fn record_guardrail(tx: &mut Tx, event: &GuardrailEvent) -> Result<(), Rejection> {
    let event_id = uuid::Uuid::now_v7().to_string();
    insert_guardrail(tx.sql, &event_id, tx.now, event).map_err(db_rejection)
}

/// Hex sha256 over the receipt key and kind, each field length-prefixed so concatenations cannot collide.
fn rejected_event_id(key: &ReceiptKey<'_>, kind: GuardrailKind) -> String {
    let mut hasher = Sha256::new();
    for field in [
        key.actor,
        key.device_id,
        key.environment_id,
        key.request_id,
        kind.as_str(),
    ] {
        hasher.update((field.len() as u64).to_be_bytes());
        hasher.update(field.as_bytes());
    }
    hex::encode(hasher.finalize())
}

/// Writes a rejected decision's guardrail in the outer receipt tx; idempotent per receipt key and kind.
pub fn record_rejected_guardrail(
    sql: &Connection,
    event: &GuardrailEvent,
    key: &ReceiptKey<'_>,
) -> Result<(), DaemonError> {
    let event_id = rejected_event_id(key, event.kind);
    insert_guardrail(sql, &event_id, Utc::now(), event)?;
    Ok(())
}

/// Observed, exact and mission-scoped: no counterfactual is simulated here, so every derived
/// counterfactual field stays zero. Medians and strata come only from recorded rows.
pub fn roi_summary(
    sql: &Connection,
    target: &v1::Target,
) -> Result<v1::MissionRoiSummary, DaemonError> {
    let mission_id = target
        .mission_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| DaemonError::Invalid("mission_id is required".into()))?;
    let mut summary = v1::MissionRoiSummary {
        target: Some(target.clone()),
        ..Default::default()
    };

    // Routing savings counts only calls priced on both the actual and the root model.
    let (observed, coordinator, savings, paired, compactions) = sql
        .prepare_cached(
            "SELECT COALESCE(SUM(cost_micros), 0),
                    COALESCE(SUM(CASE WHEN is_coordinator = 1 THEN cost_micros END), 0),
                    COALESCE(SUM(CASE WHEN cost_micros IS NOT NULL AND root_model_cost_micros IS NOT NULL
                                      THEN root_model_cost_micros - cost_micros END), 0),
                    COALESCE(SUM(CASE WHEN root_model_cost_micros IS NOT NULL THEN cost_micros END), 0),
                    COALESCE(SUM(compaction_occurred), 0)
             FROM usage_calls WHERE mission_id = ?1",
        )?
        .query_row(params![mission_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })?;
    summary.observed_cost_micros = db_uint(observed);
    summary.paired_cost_micros = db_uint(paired);
    summary.coordinator_cost_micros = db_uint(coordinator);
    summary.routing_savings_micros = savings;
    summary.compactions_observed = db_uint(compactions);

    let (catches, spend) = sql
        .prepare_cached(
            "SELECT COALESCE(SUM(verdict <> 'approve'), 0), COALESCE(SUM(review_cost_micros), 0)
             FROM review_telemetry
             WHERE mission_id = ?1 AND review_kind IN ('spec_initial', 'spec_delta')",
        )?
        .query_row(params![mission_id], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })?;
    summary.spec_catches = db_uint(catches);
    summary.spec_spend_micros = db_uint(spend);

    let fix_rounds: i64 = sql
        .prepare_cached(
            "SELECT COUNT(fix_round_cost_micros) FROM review_telemetry WHERE mission_id = ?1",
        )?
        .query_row(params![mission_id], |row| row.get(0))?;
    // Scoped to this mission's recorded fix rounds only; the field name is the frozen wire name.
    summary.repo_fix_round_sample_count = db_uint(fix_rounds);
    if fix_rounds > 0 {
        // Mission-only lower median: an observed value, so the shadow client can mirror it exactly.
        let median: i64 = sql
            .prepare_cached(
                "SELECT fix_round_cost_micros FROM review_telemetry
                 WHERE mission_id = ?1 AND fix_round_cost_micros IS NOT NULL
                 ORDER BY fix_round_cost_micros LIMIT 1 OFFSET ?2",
            )?
            .query_row(params![mission_id, (fix_rounds - 1) / 2], |row| row.get(0))?;
        summary.repo_median_fix_round_micros = Some(db_uint(median));
    }

    // Median of within-pair delta/baseline cost ratios (the ROI study's paired P50), not a ratio of sums.
    let mut ratios = sql
        .prepare_cached(
            "SELECT d.review_cost_micros, b.review_cost_micros
             FROM review_telemetry d
             JOIN review_telemetry b ON b.review_id = d.baseline_review_id AND b.mission_id = d.mission_id
             WHERE d.mission_id = ?1
               AND d.review_kind IN ('spec_delta', 'code_rereview')
               AND b.review_slot_id IS d.review_slot_id
               AND d.review_cost_micros IS NOT NULL
               AND b.review_cost_micros > 0",
        )?
        .query_map(params![mission_id], |row| {
            Ok(row.get::<_, i64>(0)? as f64 / row.get::<_, i64>(1)? as f64)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    ratios.sort_by(f64::total_cmp);
    if let Some(median) = median_of_sorted(&ratios) {
        summary.paired_delta_review_savings_pct = Some((1.0 - median) * 100.0);
    }

    summary.file_lock_conflicts_prevented = db_uint(sql
        .prepare_cached(
            "SELECT COUNT(*) FROM guardrail_events WHERE mission_id = ?1 AND kind = 'file_lock_conflict_prevented'",
        )?
        .query_row(params![mission_id], |row| row.get(0))?);

    summary.stratified_first_pass_approve = first_pass_strata(sql, mission_id)?;
    Ok(summary)
}

fn median_of_sorted(sorted: &[f64]) -> Option<f64> {
    let mid = sorted.len() / 2;
    match sorted.len() {
        0 => None,
        len if len % 2 == 1 => Some(sorted[mid]),
        _ => Some((sorted[mid - 1] + sorted[mid]) / 2.0),
    }
}

/// First-round code reviews by diff-size stratum; a side below `MIN_STRATUM_SAMPLE` is reported as 0/0.
fn first_pass_strata(
    sql: &Connection,
    mission_id: &str,
) -> Result<Vec<v1::StratifiedApprovalBucket>, DaemonError> {
    let mut counts = [[(0u64, 0u64); 2]; FILE_STRATA.len()];
    let mut rows = sql.prepare_cached(
        "SELECT changed_files_count, plan_node_id IS NOT NULL, COUNT(*), SUM(verdict = 'approve')
         FROM review_telemetry
         WHERE mission_id = ?1 AND review_kind = 'code_initial' AND slot_use_ordinal = 1
           AND changed_files_count >= 1
         GROUP BY changed_files_count, plan_node_id IS NOT NULL",
    )?;
    let mut rows = rows.query(params![mission_id])?;
    while let Some(row) = rows.next()? {
        let files = db_uint(row.get(0)?);
        let stratum = FILE_STRATA
            .iter()
            .position(|(_, upper)| files <= *upper)
            .unwrap_or(FILE_STRATA.len() - 1);
        let side = &mut counts[stratum][usize::from(row.get::<_, bool>(1)?)];
        side.0 += db_uint(row.get(2)?);
        side.1 += db_uint(row.get(3)?);
    }
    let reported = |(samples, approves): (u64, u64)| {
        if samples >= MIN_STRATUM_SAMPLE {
            (samples, approves)
        } else {
            (0, 0)
        }
    };
    Ok(FILE_STRATA
        .iter()
        .zip(counts)
        .filter_map(|((key, _), [adhoc, planned])| {
            let (adhoc, planned) = (reported(adhoc), reported(planned));
            (adhoc.0 + planned.0 > 0).then(|| v1::StratifiedApprovalBucket {
                bucket_key: (*key).to_owned(),
                planned_sample_count: planned.0,
                planned_first_pass_approves: planned.1,
                adhoc_sample_count: adhoc.0,
                adhoc_first_pass_approves: adhoc.1,
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use prost::Message;
    use tokio::sync::Notify;

    use super::*;
    use crate::daemon::DaemonConfig;
    use crate::storage::{Accepted, CommandEnvelope, OpenOptions, Store};

    fn telemetry_db() -> Connection {
        let sql = Connection::open_in_memory().expect("open");
        sql.execute_batch(include_str!(
            "../migrations/0007_usage_and_roi_telemetry.sql"
        ))
        .expect("0007");
        sql
    }

    fn target(mission: &str) -> v1::Target {
        v1::Target {
            environment_id: "env".into(),
            mission_id: Some(mission.into()),
            ..Default::default()
        }
    }

    fn count(sql: &Connection, table: &str) -> i64 {
        sql.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .expect("count")
    }

    fn call(n: u64, mission: &str, coordinator: bool, cost: u64, root: Option<u64>) -> UsageCall {
        UsageCall {
            event_id: format!("{mission}-call-{n}"),
            mission_id: mission.into(),
            agent_id: "agent".into(),
            role_key: "implementer".into(),
            is_coordinator: coordinator,
            account_key: "acct".into(),
            harness_key: "claude".into(),
            model_key: "sonnet".into(),
            uncached_in_tokens: 10,
            cached_read_tokens: 90,
            output_tokens: 5,
            context_window_tokens: 100,
            cost_micros: Some(cost),
            root_model_cost_micros: root,
            occurred_at: Utc::now(),
            ..Default::default()
        }
    }

    fn review(
        id: &str,
        mission: &str,
        kind: ReviewKind,
        verdict: v1::Verdict,
        cost: Option<u64>,
    ) -> ReviewRecord {
        ReviewRecord {
            review_id: id.into(),
            mission_id: mission.into(),
            plan_id: None,
            plan_node_id: None,
            review_kind: kind,
            review_slot_id: Some("slot-1".into()),
            slot_use_ordinal: 1,
            reviewer_agent_id: "reviewer".into(),
            verdict,
            blocking_count: 0,
            followup_count: 0,
            changed_files_count: None,
            review_input_tokens: 1_000,
            review_cost_micros: cost,
            baseline_review_id: None,
            fix_round_cost_micros: None,
        }
    }

    fn guardrail(kind: GuardrailKind) -> GuardrailEvent {
        GuardrailEvent {
            kind,
            mission_id: "m1".into(),
            plan_node_id: None,
            detail: None,
        }
    }

    fn key<'a>(device: &'a str, request: &'a str) -> ReceiptKey<'a> {
        ReceiptKey {
            actor: "actor",
            device_id: device,
            environment_id: "env",
            request_id: request,
        }
    }

    fn insert(sql: &Connection, r: &ReviewRecord) {
        insert_review(sql, Utc::now(), r).expect("insert review");
    }

    #[test]
    fn rejected_guardrail_is_idempotent_per_receipt_key_and_kind() {
        let sql = telemetry_db();
        let event = guardrail(GuardrailKind::StaleShaBlocked);
        for _ in 0..3 {
            record_rejected_guardrail(&sql, &event, &key("dev-a", "req-1")).expect("write");
        }
        assert_eq!(count(&sql, "guardrail_events"), 1, "replay by one device");

        record_rejected_guardrail(&sql, &event, &key("dev-b", "req-1")).expect("write");
        assert_eq!(
            count(&sql, "guardrail_events"),
            2,
            "other device, same request"
        );

        let other_kind = guardrail(GuardrailKind::FileLockConflictPrevented);
        record_rejected_guardrail(&sql, &other_kind, &key("dev-a", "req-1")).expect("write");
        assert_eq!(count(&sql, "guardrail_events"), 3, "other kind");

        let other_actor = ReceiptKey {
            actor: "actor-2",
            ..key("dev-a", "req-1")
        };
        record_rejected_guardrail(&sql, &event, &other_actor).expect("write");
        let other_env = ReceiptKey {
            environment_id: "env-2",
            ..key("dev-a", "req-1")
        };
        record_rejected_guardrail(&sql, &event, &other_env).expect("write");
        assert_eq!(
            count(&sql, "guardrail_events"),
            5,
            "actor and environment scope"
        );
    }

    #[test]
    fn rejected_event_id_fields_cannot_shift_across_boundaries() {
        let kind = GuardrailKind::StaleShaBlocked;
        let split_a = ReceiptKey {
            actor: "ab",
            device_id: "c",
            environment_id: "e",
            request_id: "r",
        };
        let split_b = ReceiptKey {
            actor: "a",
            device_id: "bc",
            ..split_a
        };
        assert_ne!(
            rejected_event_id(&split_a, kind),
            rejected_event_id(&split_b, kind)
        );
        let id = rejected_event_id(&split_a, kind);
        assert_eq!(id.len(), 64);
        assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn accepted_guardrails_each_write_a_row() {
        let sql = telemetry_db();
        let event = guardrail(GuardrailKind::ExclusiveResourceQueued);
        for _ in 0..2 {
            let id = uuid::Uuid::now_v7().to_string();
            insert_guardrail(&sql, &id, Utc::now(), &event).expect("insert");
        }
        assert_eq!(count(&sql, "guardrail_events"), 2);
    }

    fn open_store(label: &str, env: &str) -> (Store, std::path::PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("akort-telemetry-{label}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let store = Store::open(
            OpenOptions {
                state_dir: &dir,
                environment_id: Some(env),
                clock: Arc::new(crate::clock::SystemClock),
                outbox_notify: Arc::new(Notify::new()),
                mesh: Default::default(),
            },
            |_| Ok(()),
        )
        .expect("open store");
        (store, dir)
    }

    fn envelope(device: &str, request_id: &str) -> CommandEnvelope {
        CommandEnvelope {
            method: "GrantFiles",
            actor: "actor".into(),
            device: device.into(),
            request_id: request_id.into(),
            target: Some(v1::Target {
                environment_id: "env-t".into(),
                owner_epoch: 1,
                ..Default::default()
            }),
            request: b"payload".to_vec(),
            redacted_request: None,
        }
    }

    async fn reject_with_guardrail(store: &Store, device: &str, request_id: &str) {
        let env = envelope(device, request_id);
        store
            .run(move |w| {
                w.command(&env, |_| {
                    Err(
                        crate::error::issue(v1::IssueCode::GateBlocked).with_guardrail(
                            GuardrailKind::StaleShaBlocked,
                            "m1",
                            None,
                        ),
                    )
                })
            })
            .await
            .expect("run")
            .expect("rejection is a receipt");
    }

    async fn table_count(store: &Store, table: &'static str) -> i64 {
        store
            .read_sql(move |sql| Ok(count(sql, table)))
            .await
            .expect("read")
    }

    #[tokio::test]
    async fn rejected_decision_records_one_guardrail_per_device_and_replay() {
        let (store, dir) = open_store("rejected", "env-t");
        reject_with_guardrail(&store, "dev-a", "req-1").await;
        reject_with_guardrail(&store, "dev-a", "req-1").await;
        assert_eq!(table_count(&store, "guardrail_events").await, 1, "replay");
        reject_with_guardrail(&store, "dev-b", "req-1").await;
        assert_eq!(
            table_count(&store, "guardrail_events").await,
            2,
            "second device"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn accepted_decision_writes_review_and_guardrail_in_its_tx_and_rolls_back_with_it() {
        let (store, dir) = open_store("tx", "env-t");
        let record = review(
            "r1",
            "m1",
            ReviewKind::CodeInitial,
            v1::Verdict::Approve,
            Some(7),
        );
        store
            .run({
                let record = record.clone();
                move |w| {
                    w.command(&envelope("dev-a", "req-ok"), |tx| {
                        record_review(tx, &record)?;
                        record_guardrail(tx, &guardrail(GuardrailKind::UntriagedFindingBlocked))?;
                        Ok(Accepted::completed(1, None))
                    })
                }
            })
            .await
            .expect("run")
            .expect("accepted");
        assert_eq!(table_count(&store, "review_telemetry").await, 1);
        assert_eq!(table_count(&store, "guardrail_events").await, 1);

        let second = review(
            "r2",
            "m1",
            ReviewKind::CodeInitial,
            v1::Verdict::Approve,
            Some(7),
        );
        store
            .run(move |w| {
                w.command(&envelope("dev-a", "req-rolled-back"), |tx| {
                    record_review(tx, &second)?;
                    Err(crate::error::invalid())
                })
            })
            .await
            .expect("run")
            .expect("rejection is a receipt");
        assert_eq!(
            table_count(&store, "review_telemetry").await,
            1,
            "rolled back with the decision"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn usage_writer_inserts_idempotently_and_never_panics() {
        let dir =
            std::env::temp_dir().join(format!("akort-telemetry-usage-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).expect("open daemon");
        let head = daemon.head();
        let writer = UsageCallWriter::new(Arc::clone(&daemon));
        let one = call(1, "m1", false, 100, Some(150));
        for _ in 0..2 {
            writer.dispatch(&one).expect("runtime").await.expect("join");
        }
        writer
            .dispatch(&call(2, "m1", true, 50, None))
            .expect("runtime")
            .await
            .expect("join");
        let ordinals = daemon
            .query_ledger(|sql| {
                let mut stmt = sql.prepare(
                    "SELECT event_id, call_ordinal FROM usage_calls ORDER BY call_ordinal",
                )?;
                let rows = stmt.query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })?;
                Ok(rows.collect::<Result<Vec<_>, _>>()?)
            })
            .await
            .expect("query");
        assert_eq!(
            ordinals,
            [("m1-call-1".to_owned(), 1), ("m1-call-2".to_owned(), 2)],
            "same event_id is recorded once and never consumes an ordinal"
        );
        let projected = daemon.read(|state| {
            state
                .rows::<v1::UsageSample>()
                .values()
                .map(|sample| {
                    (
                        sample.event_id.clone(),
                        sample.input_tokens,
                        sample.cached_tokens,
                    )
                })
                .collect::<Vec<_>>()
        });
        assert_eq!(
            projected,
            [
                ("m1-call-1".to_owned(), 10, 90),
                ("m1-call-2".to_owned(), 10, 90)
            ],
            "each new call is projected once for the Usage card"
        );
        assert_eq!(
            daemon.head(),
            head + 2,
            "only new calls advance the event log"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn usage_write_without_runtime_is_dropped_not_panicked() {
        let dir = std::env::temp_dir().join(format!("akort-telemetry-rt-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).expect("open daemon");
        let writer = UsageCallWriter::new(daemon);
        writer.record_usage_call(&call(1, "m1", false, 1, None));
        assert!(writer.dispatch(&call(2, "m1", false, 1, None)).is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn empty_mission_is_honest_zeros() {
        let sql = telemetry_db();
        let summary = roi_summary(&sql, &target("nothing-here")).expect("summary");
        assert_eq!(
            summary,
            v1::MissionRoiSummary {
                target: Some(target("nothing-here")),
                ..Default::default()
            }
        );
        assert_eq!(summary.repo_median_fix_round_micros, None);
        assert_eq!(summary.paired_delta_review_savings_pct, None);
        assert!(summary.stratified_first_pass_approve.is_empty());
    }

    #[test]
    fn mission_id_is_required() {
        let sql = telemetry_db();
        let missing = v1::Target::default();
        assert!(matches!(
            roi_summary(&sql, &missing),
            Err(DaemonError::Invalid(_))
        ));
        assert!(matches!(
            roi_summary(&sql, &target("")),
            Err(DaemonError::Invalid(_))
        ));
    }

    #[test]
    fn populated_summary_math() {
        let sql = telemetry_db();
        insert_usage_call(&sql, &call(1, "m1", true, 1_000, Some(1_000))).unwrap();
        insert_usage_call(&sql, &call(2, "m1", false, 400, Some(1_000))).unwrap();
        insert_usage_call(&sql, &call(3, "m1", false, 600, Some(900))).unwrap();
        let mut unpriced = call(4, "m1", false, 0, Some(5_000));
        unpriced.cost_micros = None;
        unpriced.compaction_occurred = true;
        insert_usage_call(&sql, &unpriced).unwrap();
        let mut no_root = call(5, "m1", false, 200, None);
        no_root.compaction_occurred = true;
        insert_usage_call(&sql, &no_root).unwrap();
        insert_usage_call(&sql, &call(6, "other", false, 9_999, Some(99_999))).unwrap();

        let mut spec_catch = review(
            "s1",
            "m1",
            ReviewKind::SpecInitial,
            v1::Verdict::RequestChanges,
            Some(300),
        );
        spec_catch.review_slot_id = Some("spec-slot".into());
        insert(&sql, &spec_catch);
        let mut spec_delta = review(
            "s2",
            "m1",
            ReviewKind::SpecDelta,
            v1::Verdict::Approve,
            Some(100),
        );
        spec_delta.review_slot_id = Some("spec-slot".into());
        spec_delta.baseline_review_id = Some("s1".into());
        insert(&sql, &spec_delta);
        for (i, cost) in [900u64, 100, 500, 300].into_iter().enumerate() {
            let mut fix = review(
                &format!("c{i}"),
                "m1",
                ReviewKind::CodeRereview,
                v1::Verdict::RequestChanges,
                None,
            );
            fix.review_slot_id = None;
            fix.fix_round_cost_micros = Some(cost);
            insert(&sql, &fix);
        }

        for kind in [
            GuardrailKind::FileLockConflictPrevented,
            GuardrailKind::FileLockConflictPrevented,
            GuardrailKind::StaleShaBlocked,
        ] {
            record_rejected_guardrail(
                &sql,
                &guardrail(kind),
                &key(
                    "dev",
                    &format!("req-{}-{}", kind.as_str(), count(&sql, "guardrail_events")),
                ),
            )
            .unwrap();
        }

        let summary = roi_summary(&sql, &target("m1")).expect("summary");
        assert_eq!(summary.observed_cost_micros, 1_000 + 400 + 600 + 200);
        assert_eq!(summary.coordinator_cost_micros, 1_000);
        assert_eq!(summary.routing_savings_micros, 600 + 300);
        assert_eq!(summary.paired_cost_micros, 1_000 + 400 + 600);
        assert_eq!(summary.compactions_observed, 2);
        assert_eq!(summary.context_counterfactual_low_micros, 0);
        assert_eq!(summary.context_counterfactual_mid_micros, 0);
        assert_eq!(summary.context_counterfactual_high_micros, 0);
        assert_eq!(summary.compactions_avoided_200k, 0);
        assert_eq!(summary.spec_catches, 1);
        assert_eq!(summary.spec_spend_micros, 400);
        assert_eq!(summary.repo_fix_round_sample_count, 4);
        assert_eq!(summary.repo_median_fix_round_micros, Some(300));
        let pct = summary.paired_delta_review_savings_pct.expect("one pair");
        assert!(
            (pct - (200.0 / 3.0)).abs() < 1e-9,
            "(1 - 100/300) * 100, got {pct}"
        );
        assert_eq!(summary.file_lock_conflicts_prevented, 2);
        assert!(summary.stratified_first_pass_approve.is_empty());
    }

    #[test]
    fn strata_need_ten_samples_per_side() {
        let sql = telemetry_db();
        let mut next = 0;
        let mut add = |files: u64, planned: bool, approves: bool| {
            next += 1;
            let mut r = review(
                &format!("f{next}"),
                "m1",
                ReviewKind::CodeInitial,
                if approves {
                    v1::Verdict::Approve
                } else {
                    v1::Verdict::RequestChanges
                },
                None,
            );
            r.changed_files_count = Some(files);
            r.plan_node_id = planned.then(|| "node".to_owned());
            insert(&sql, &r);
        };
        for i in 0..10 {
            add(2, true, i < 4);
        }
        for i in 0..9 {
            add(2, false, i < 1);
        }
        for _ in 0..9 {
            add(7, true, true);
        }
        for i in 0..12 {
            add(30, false, i < 3);
        }
        for _ in 0..3 {
            add(0, true, true);
        }
        let mut later_round = review(
            "late",
            "m1",
            ReviewKind::CodeInitial,
            v1::Verdict::Approve,
            None,
        );
        later_round.changed_files_count = Some(2);
        later_round.slot_use_ordinal = 2;
        insert(&sql, &later_round);

        let buckets = roi_summary(&sql, &target("m1"))
            .expect("summary")
            .stratified_first_pass_approve;
        assert_eq!(
            buckets,
            vec![
                v1::StratifiedApprovalBucket {
                    bucket_key: "1-3".into(),
                    planned_sample_count: 10,
                    planned_first_pass_approves: 4,
                    adhoc_sample_count: 0,
                    adhoc_first_pass_approves: 0,
                },
                v1::StratifiedApprovalBucket {
                    bucket_key: "26+".into(),
                    planned_sample_count: 0,
                    planned_first_pass_approves: 0,
                    adhoc_sample_count: 12,
                    adhoc_first_pass_approves: 3,
                },
            ]
        );
    }

    #[test]
    fn paired_delta_ignores_unpriced_and_cross_slot_pairs() {
        let sql = telemetry_db();
        insert(
            &sql,
            &review(
                "a",
                "m1",
                ReviewKind::CodeInitial,
                v1::Verdict::RequestChanges,
                Some(1_000),
            ),
        );
        let mut warm = review(
            "b",
            "m1",
            ReviewKind::CodeRereview,
            v1::Verdict::Approve,
            Some(250),
        );
        warm.baseline_review_id = Some("a".into());
        insert(&sql, &warm);
        let mut other_slot = review(
            "c",
            "m1",
            ReviewKind::CodeRereview,
            v1::Verdict::Approve,
            Some(10),
        );
        other_slot.baseline_review_id = Some("a".into());
        other_slot.review_slot_id = Some("slot-2".into());
        insert(&sql, &other_slot);
        let mut unpriced = review(
            "d",
            "m1",
            ReviewKind::CodeRereview,
            v1::Verdict::Approve,
            None,
        );
        unpriced.baseline_review_id = Some("a".into());
        insert(&sql, &unpriced);
        let summary = roi_summary(&sql, &target("m1")).expect("summary");
        assert_eq!(summary.paired_delta_review_savings_pct, Some(75.0));
    }

    #[test]
    fn paired_delta_savings_is_the_median_of_within_pair_ratios() {
        let sql = telemetry_db();
        // (baseline, delta) pairs: ratios 0.1, 0.5, 0.9; a ratio of sums would give 1 - 1500/2000 = 25%.
        for (i, (baseline, delta)) in [(100, 10), (100, 50), (1_800, 1_620)]
            .into_iter()
            .enumerate()
        {
            let base_id = format!("b{i}");
            let slot = format!("slot-{i}");
            let mut base = review(
                &base_id,
                "m1",
                ReviewKind::CodeInitial,
                v1::Verdict::RequestChanges,
                Some(baseline),
            );
            base.review_slot_id = Some(slot.clone());
            insert(&sql, &base);
            let mut warm = review(
                &format!("d{i}"),
                "m1",
                ReviewKind::CodeRereview,
                v1::Verdict::Approve,
                Some(delta),
            );
            warm.baseline_review_id = Some(base_id);
            warm.review_slot_id = Some(slot);
            insert(&sql, &warm);
        }
        let summary = roi_summary(&sql, &target("m1")).expect("summary");
        let pct = summary
            .paired_delta_review_savings_pct
            .expect("three pairs");
        assert!((pct - 50.0).abs() < 1e-9, "median ratio 0.5, got {pct}");
    }

    #[test]
    fn median_of_sorted_averages_the_middle_pair() {
        assert_eq!(median_of_sorted(&[]), None);
        assert_eq!(median_of_sorted(&[0.2, 0.4, 0.9]), Some(0.4));
        assert_eq!(median_of_sorted(&[0.2, 0.4, 0.6, 0.9]), Some(0.5));
    }

    #[test]
    fn full_summary_stays_under_one_kib() {
        let sql = telemetry_db();
        let mut next = 0;
        for files in [1u64, 5, 12, 40] {
            for planned in [true, false] {
                for _ in 0..10 {
                    next += 1;
                    let mut r = review(
                        &format!("k{next}"),
                        "m1",
                        ReviewKind::CodeInitial,
                        v1::Verdict::Approve,
                        None,
                    );
                    r.changed_files_count = Some(files);
                    r.plan_node_id = planned.then(|| "n".to_owned());
                    insert(&sql, &r);
                }
            }
        }
        let long_target = v1::Target {
            environment_id: "e".repeat(64),
            mission_id: Some("m1".into()),
            ..Default::default()
        };
        let summary = roi_summary(&sql, &long_target).expect("summary");
        assert_eq!(summary.stratified_first_pass_approve.len(), 4);
        assert!(
            summary.encoded_len() < 1024,
            "{} bytes",
            summary.encoded_len()
        );
    }

    #[test]
    fn budgets_hold_at_scale() {
        let sql = telemetry_db();
        sql.execute_batch("BEGIN").unwrap();
        for n in 0..4_750u64 {
            insert_usage_call(&sql, &call(n, "m1", n % 9 == 0, 1_000 + n, Some(2_000 + n)))
                .unwrap();
        }
        sql.execute_batch("COMMIT").unwrap();
        for n in 0..500u64 {
            insert(
                &sql,
                &review(
                    &format!("r{n}"),
                    "m1",
                    ReviewKind::CodeInitial,
                    v1::Verdict::Approve,
                    Some(10),
                ),
            );
        }

        let started = Instant::now();
        let summary = roi_summary(&sql, &target("m1")).expect("summary");
        let summary_time = started.elapsed();
        assert!(summary.coordinator_cost_micros > 0);

        let started = Instant::now();
        let rows = 2_000u64;
        for n in 0..rows {
            insert(
                &sql,
                &review(
                    &format!("t{n}"),
                    "m2",
                    ReviewKind::CodeInitial,
                    v1::Verdict::Approve,
                    Some(10),
                ),
            );
        }
        let per_row = started.elapsed() / rows as u32;

        eprintln!("roi_summary(4750 calls) = {summary_time:?}; review row = {per_row:?}");
        if !cfg!(debug_assertions) {
            assert!(
                summary_time.as_millis() < 10,
                "roi_summary took {summary_time:?}"
            );
            assert!(per_row.as_micros() < 50, "row insert took {per_row:?}");
        }
    }
}
