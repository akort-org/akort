pub mod schedule_calc;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use akort_proto::v1;
use chrono::{DateTime, Utc};
use tokio::sync::{Notify, watch};

use crate::daemon::AkortDaemon;
use crate::error::{DaemonError, Rejection, invalid, issue, not_found, revision_conflict};
use crate::state::{AgentMeta, DaemonState, Entity, MissionMeta};
use crate::storage::{
    Accepted, Decision, Tx, delete_scheduled_task_row, upsert_scheduled_task_row,
};

const MAX_LOOP_SLEEP_MS: i64 = 3_600_000;
const INITIAL_RETRY_BACKOFF_SECS: u64 = 1;
const MAX_RETRY_BACKOFF_SECS: u64 = 30;

fn db_rejection(error: DaemonError) -> Rejection {
    tracing::error!(%error, "scheduled_tasks storage error");
    issue(v1::IssueCode::Unsupported)
}

fn check_expected_revision(meta: &Option<v1::CommandMeta>, current: u64) -> Result<(), Rejection> {
    if let Some(m) = meta
        && m.expected_revision != 0
        && m.expected_revision != current
    {
        return Err(revision_conflict(current));
    }
    Ok(())
}

fn validate_trimmed_text(raw: &str, max_bytes: usize) -> Result<String, Rejection> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > max_bytes {
        return Err(invalid());
    }
    Ok(trimmed.to_owned())
}

fn validate_bound_mission(
    tx: &Tx<'_>,
    project_id: &str,
    raw_mission_id: &str,
) -> Result<String, Rejection> {
    let mid = raw_mission_id.trim();
    if mid.is_empty() {
        return Err(invalid());
    }
    let mission = tx.get::<v1::Mission>(mid).ok_or_else(not_found)?;
    if mission.archived || mission.project_id != project_id {
        return Err(invalid());
    }
    Ok(mid.to_owned())
}

fn apply_max_iterations(
    current: &mut Option<u32>,
    req: &v1::UpsertScheduledTaskRequest,
) -> Result<(), Rejection> {
    if req.clear_max_iterations && req.max_iterations.is_some() {
        return Err(invalid());
    }
    if req.clear_max_iterations {
        *current = None;
    } else if let Some(max) = req.max_iterations {
        if max < 1 {
            return Err(invalid());
        }
        *current = Some(max);
    }
    Ok(())
}

fn apply_bound_mission(
    tx: &Tx<'_>,
    project_id: &str,
    current: &mut Option<String>,
    req: &v1::UpsertScheduledTaskRequest,
) -> Result<(), Rejection> {
    if req.clear_bound_mission
        && req
            .bound_mission_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
    {
        return Err(invalid());
    }
    if req.clear_bound_mission {
        *current = None;
    } else if let Some(raw_mid) = req.bound_mission_id.as_deref() {
        *current = Some(validate_bound_mission(tx, project_id, raw_mid)?);
    }
    Ok(())
}

fn create_mission_in_tx(
    tx: &mut Tx<'_>,
    project_id: &str,
    title: &str,
    archived: bool,
) -> (String, String) {
    let stages = tx.make_ref("stages", "guided", 1);
    let mission_id = tx.next_id("mission");
    let root_id = tx.next_id("agent");
    let env = tx.env.to_owned();
    tx.internal().missions.insert(
        mission_id.clone(),
        MissionMeta {
            owner_epoch: 1,
            owner_environment_id: env.clone(),
            checkpoint: None,
            runtime_mode: Some(v1::RuntimeMode::ApprovalRequired as i32),
            ..Default::default()
        },
    );
    let counts = v1::AgentCounts {
        waiting: 1,
        ..Default::default()
    };
    // Emit the mission before its root agent so event_scope resolves project_id on the agent.
    tx.put(v1::Mission {
        r#ref: Some(tx.make_ref("missions", &mission_id, 1)),
        project_id: project_id.to_owned(),
        root_id: root_id.clone(),
        title: title.to_owned(),
        archived,
        stage_ref: Some(stages.clone()),
        pause_phase: Some(v1::PausePhase::Live as i32),
        counts: Some(counts),
        request_count: 0,
        ..Default::default()
    });
    tx.internal().agents.insert(
        root_id.clone(),
        AgentMeta {
            mission_id: mission_id.clone(),
            turn_id: format!("turn-{root_id}-1"),
            turn_settled: true,
            ..Default::default()
        },
    );
    tx.put(v1::Agent {
        r#ref: Some(tx.make_ref("agents", &root_id, 1)),
        parent_id: None,
        thread_id: format!("thread-{root_id}"),
        title: "Coordinator".to_owned(),
        role_key: "coordinator".to_owned(),
        state: Some(v1::AgentState::Waiting as i32),
        stage_ref: Some(stages),
        execution_environment_id: env,
        ..Default::default()
    });
    (mission_id, root_id)
}

fn is_once_trigger(trigger: Option<&v1::ScheduledTaskTrigger>) -> bool {
    matches!(
        trigger.and_then(|t| t.kind.as_ref()),
        Some(v1::scheduled_task_trigger::Kind::Once(_))
    )
}

fn is_exhausted(task: &v1::ScheduledTask) -> bool {
    (is_once_trigger(task.trigger.as_ref()) && task.run_count >= 1)
        || task.max_iterations.is_some_and(|max| task.run_count >= max)
}

fn has_route_pin(tx: &Tx<'_>, agent_id: &str) -> bool {
    tx.get::<v1::Pin>(agent_id)
        .and_then(|pin| pin.route.as_ref())
        .is_some_and(|route| !route.harness_key.is_empty())
}

fn ensure_route_pin(tx: &mut Tx<'_>, agent_id: &str) -> Result<(), DispatchErr> {
    if !has_route_pin(tx, agent_id) {
        let _ = crate::mission::try_pin_migrated_route(tx, agent_id, None, None);
    }
    if !has_route_pin(tx, agent_id) {
        return Err(DispatchErr::Failed(
            "no eligible route available to run scheduled task".to_owned(),
        ));
    }
    Ok(())
}

fn truncate_utf8_bytes(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_owned()
}

pub fn decide_upsert(tx: &mut Tx<'_>, req: &v1::UpsertScheduledTaskRequest) -> Decision {
    let now_ms = tx.now.timestamp_millis();
    let existing_id = req
        .scheduled_task_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    match existing_id {
        None => decide_create(tx, req, now_ms),
        Some(id) => decide_update(tx, req, id, now_ms),
    }
}

fn compute_next_run(trigger: &v1::ScheduledTaskTrigger, now_ms: i64) -> Result<i64, Rejection> {
    schedule_calc::next_run_after_ms(trigger, now_ms)
        .map_err(|_| invalid())?
        .ok_or_else(invalid)
}

fn persist_task(tx: &mut Tx<'_>, task: v1::ScheduledTask) -> Decision {
    let id = task.id.clone();
    let rev = task.revision;
    upsert_scheduled_task_row(tx, &task).map_err(db_rejection)?;
    tx.put(task);
    Ok(Accepted::completed(
        rev,
        Some(tx.make_ref(v1::ScheduledTask::KIND, &id, rev)),
    ))
}

fn decide_create(tx: &mut Tx<'_>, req: &v1::UpsertScheduledTaskRequest, now_ms: i64) -> Decision {
    let project_id = req
        .project_id
        .as_deref()
        .or_else(|| {
            req.meta
                .as_ref()
                .and_then(|m| m.target.as_ref())
                .and_then(|t| t.project_id.as_deref())
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(invalid)?
        .to_owned();
    if tx.get::<v1::Project>(&project_id).is_none() {
        return Err(not_found());
    }
    let title = validate_trimmed_text(
        req.title.as_deref().ok_or_else(invalid)?,
        akort_proto::MAX_SCHEDULE_TITLE_BYTES,
    )?;
    let prompt = validate_trimmed_text(
        req.prompt.as_deref().ok_or_else(invalid)?,
        akort_proto::MAX_SCHEDULE_PROMPT_BYTES,
    )?;
    let mut trigger = req.trigger.clone().ok_or_else(invalid)?;
    schedule_calc::canonicalize_trigger(&mut trigger).map_err(|_| invalid())?;
    let enabled = req.enabled.unwrap_or(true);
    let fresh_session = req.fresh_session.unwrap_or(false);
    let mut max_iterations = None;
    apply_max_iterations(&mut max_iterations, req)?;
    let mut bound_mission_id = None;
    apply_bound_mission(tx, &project_id, &mut bound_mission_id, req)?;

    schedule_calc::validate_trigger(&trigger, now_ms, true).map_err(|_| invalid())?;
    let next_run_at_ms = enabled
        .then(|| compute_next_run(&trigger, now_ms))
        .transpose()?;
    let client_request_id = req
        .meta
        .as_ref()
        .map(|m| m.client_request_id.clone())
        .filter(|s| !s.is_empty())
        .or_else(|| tx.request_id.map(str::to_owned))
        .unwrap_or_default();

    let id = tx.next_id("sched");
    persist_task(
        tx,
        v1::ScheduledTask {
            id,
            project_id,
            bound_mission_id,
            title,
            prompt,
            trigger: Some(trigger),
            enabled,
            fresh_session,
            max_iterations,
            run_count: 0,
            next_run_at_ms,
            last_run_at_ms: None,
            last_run_status: Some(v1::ScheduledTaskRunStatus::Never as i32),
            last_run_mission_id: None,
            last_error: None,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            client_request_id,
            revision: 1,
        },
    )
}

fn decide_update(
    tx: &mut Tx<'_>,
    req: &v1::UpsertScheduledTaskRequest,
    id: &str,
    now_ms: i64,
) -> Decision {
    let mut task = tx
        .get::<v1::ScheduledTask>(id)
        .cloned()
        .ok_or_else(not_found)?;
    check_expected_revision(&req.meta, task.revision)?;
    if let Some(pid) = req
        .project_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && pid != task.project_id
    {
        return Err(invalid());
    }
    if let Some(raw) = req.title.as_deref() {
        task.title = validate_trimmed_text(raw, akort_proto::MAX_SCHEDULE_TITLE_BYTES)?;
    }
    if let Some(raw) = req.prompt.as_deref() {
        task.prompt = validate_trimmed_text(raw, akort_proto::MAX_SCHEDULE_PROMPT_BYTES)?;
    }
    if let Some(fresh) = req.fresh_session {
        task.fresh_session = fresh;
    }
    apply_max_iterations(&mut task.max_iterations, req)?;
    let project_id = task.project_id.clone();
    apply_bound_mission(tx, &project_id, &mut task.bound_mission_id, req)?;

    let trigger_changed = req.trigger.is_some();
    if let Some(mut new_trigger) = req.trigger.clone() {
        schedule_calc::canonicalize_trigger(&mut new_trigger).map_err(|_| invalid())?;
        // Replacing with a new future Once trigger cleanly rearms the one-shot counter.
        if is_once_trigger(Some(&new_trigger)) {
            task.run_count = 0;
        }
        task.trigger = Some(new_trigger);
    }

    let was_enabled = task.enabled;
    if is_exhausted(&task) {
        if req.enabled == Some(true) {
            return Err(invalid());
        }
        task.enabled = false;
        task.next_run_at_ms = None;
    } else if let Some(enabled) = req.enabled {
        task.enabled = enabled;
    }
    let newly_enabled = !was_enabled && task.enabled;

    let trigger = task.trigger.as_ref().ok_or_else(invalid)?;
    if trigger_changed || newly_enabled {
        schedule_calc::validate_trigger(trigger, now_ms, true).map_err(|_| invalid())?;
    }
    if !task.enabled {
        task.next_run_at_ms = None;
    } else if newly_enabled || trigger_changed || task.next_run_at_ms.is_none() {
        task.next_run_at_ms = Some(compute_next_run(trigger, now_ms)?);
    }

    task.revision = task.revision.saturating_add(1);
    task.updated_at_ms = now_ms;
    persist_task(tx, task)
}

fn resolve_id(raw: &str) -> Result<&str, Rejection> {
    let id = raw.trim();
    if id.is_empty() {
        Err(invalid())
    } else {
        Ok(id)
    }
}

pub fn decide_delete(tx: &mut Tx<'_>, req: &v1::DeleteScheduledTaskRequest) -> Decision {
    let id = resolve_id(&req.scheduled_task_id)?;
    let existing = tx
        .get::<v1::ScheduledTask>(id)
        .cloned()
        .ok_or_else(not_found)?;
    check_expected_revision(&req.meta, existing.revision)?;
    delete_scheduled_task_row(tx, id).map_err(db_rejection)?;
    let _ = tx.remove::<v1::ScheduledTask>(id);
    let next_rev = existing.revision.saturating_add(1);
    Ok(Accepted::completed(
        next_rev,
        Some(tx.make_ref(v1::ScheduledTask::KIND, id, next_rev)),
    ))
}

pub fn decide_run_now(tx: &mut Tx<'_>, req: &v1::RunScheduledTaskNowRequest) -> Decision {
    let id = resolve_id(&req.scheduled_task_id)?;
    let existing = tx
        .get::<v1::ScheduledTask>(id)
        .cloned()
        .ok_or_else(not_found)?;
    check_expected_revision(&req.meta, existing.revision)?;
    let _ = fire_task_in_tx(tx, id, true)?;
    let rev = tx
        .get::<v1::ScheduledTask>(id)
        .map_or(existing.revision.saturating_add(1), |t| t.revision);
    Ok(Accepted::completed(
        rev,
        Some(tx.make_ref(v1::ScheduledTask::KIND, id, rev)),
    ))
}

fn task_sort_key(task: &v1::ScheduledTask) -> (i64, i64, &str) {
    (
        task.next_run_at_ms.unwrap_or(i64::MAX),
        task.created_at_ms,
        task.id.as_str(),
    )
}

pub fn list_tasks(
    state: &DaemonState,
    req: &v1::ListScheduledTasksRequest,
) -> Vec<v1::ScheduledTask> {
    let project = req
        .project_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let id = req
        .scheduled_task_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let enabled_only = req.enabled_only.unwrap_or(false);
    let mut rows: Vec<v1::ScheduledTask> = state
        .rows::<v1::ScheduledTask>()
        .values()
        .filter(|t| project.is_none_or(|p| t.project_id == p))
        .filter(|t| id.is_none_or(|i| t.id == i))
        .filter(|t| !enabled_only || t.enabled)
        .cloned()
        .collect();
    rows.sort_by(|a, b| task_sort_key(a).cmp(&task_sort_key(b)));
    rows
}

enum DispatchErr {
    Failed(String),
    Fatal(DaemonError),
}

impl From<DaemonError> for DispatchErr {
    fn from(error: DaemonError) -> Self {
        Self::Fatal(error)
    }
}

struct FireOutcome {
    mission_id: Option<String>,
}

fn dispatch_prompt_in_savepoint(
    tx: &mut Tx<'_>,
    task: &v1::ScheduledTask,
    wake_key: &str,
) -> Result<String, DispatchErr> {
    let bound_mission = if !task.fresh_session {
        task.bound_mission_id
            .as_deref()
            .and_then(|mid| tx.get::<v1::Mission>(mid).cloned())
            .filter(|m| !m.archived && m.project_id == task.project_id)
    } else {
        None
    };

    if let Some(mission) = bound_mission {
        let mission_id = mission
            .r#ref
            .as_ref()
            .map(|r| r.id.clone())
            .unwrap_or_default();
        ensure_route_pin(tx, &mission.root_id)?;
        crate::mission::waves::enqueue_system_wake(
            tx,
            &mission.root_id,
            wake_key,
            task.prompt.clone(),
            None,
        )
        .map_err(|rej| {
            DispatchErr::Failed(format!("wake bound mission failed: {:?}", rej.code()))
        })?;
        return Ok(mission_id);
    }

    if tx.get::<v1::Project>(&task.project_id).is_none() {
        return Err(DispatchErr::Failed("project not found".to_owned()));
    }

    let (mission_id, root_id) = create_mission_in_tx(tx, &task.project_id, &task.title, false);
    ensure_route_pin(tx, &root_id)?;

    crate::mission::waves::enqueue_system_wake(tx, &root_id, wake_key, task.prompt.clone(), None)
        .map_err(|rej| DispatchErr::Failed(format!("wake new mission failed: {:?}", rej.code())))?;
    Ok(mission_id)
}

fn fire_task_at_ms(
    tx: &mut Tx<'_>,
    task_id: &str,
    now_ms: i64,
    manual_run_now: bool,
) -> Result<Option<FireOutcome>, Rejection> {
    let Some(mut task) = tx.get::<v1::ScheduledTask>(task_id).cloned() else {
        return Ok(None);
    };
    if is_exhausted(&task) {
        if manual_run_now {
            return Err(invalid());
        }
        if task.enabled || task.next_run_at_ms.is_some() {
            task.enabled = false;
            task.next_run_at_ms = None;
            task.updated_at_ms = now_ms;
            task.revision = task.revision.saturating_add(1);
            upsert_scheduled_task_row(tx, &task).map_err(db_rejection)?;
            tx.put(task);
        }
        return Ok(None);
    }
    if !manual_run_now && (!task.enabled || !task.next_run_at_ms.is_some_and(|due| due <= now_ms)) {
        return Ok(None);
    }

    task.run_count = task.run_count.saturating_add(1);

    let should_advance = if is_exhausted(&task) {
        task.enabled = false;
        task.next_run_at_ms = None;
        false
    } else {
        !manual_run_now || (task.enabled && task.next_run_at_ms.is_none_or(|next| next <= now_ms))
    };
    if should_advance {
        task.next_run_at_ms = task
            .trigger
            .as_ref()
            .and_then(|tr| schedule_calc::next_run_after_ms(tr, now_ms).ok().flatten());
        if task.next_run_at_ms.is_none() {
            task.enabled = false;
        }
    }

    let next_revision = task.revision.saturating_add(1);
    let wake_key = format!("sched:{}:rev:{}", task.id, next_revision);
    // Isolate dispatch in a savepoint so a dispatch failure never rolls back the schedule advance.
    let dispatch_result = tx
        .savepoint(|tx| dispatch_prompt_in_savepoint(tx, &task, &wake_key))
        .map_err(db_rejection)?;

    let dispatched_mission_id = match dispatch_result {
        Ok(mission_id) => {
            task.last_run_mission_id = Some(mission_id.clone());
            task.last_run_status = Some(v1::ScheduledTaskRunStatus::Succeeded as i32);
            task.last_error = None;
            Some(mission_id)
        }
        Err(err) => {
            let reason = match err {
                DispatchErr::Failed(msg) => msg,
                DispatchErr::Fatal(e) => e.to_string(),
            };
            task.last_run_mission_id = None;
            task.last_run_status = Some(v1::ScheduledTaskRunStatus::Failed as i32);
            task.last_error = Some(truncate_utf8_bytes(
                &reason,
                akort_proto::MAX_SCHEDULE_ERROR_BYTES,
            ));
            None
        }
    };

    task.last_run_at_ms = Some(now_ms);
    task.updated_at_ms = now_ms;
    task.revision = next_revision;

    upsert_scheduled_task_row(tx, &task).map_err(db_rejection)?;
    tx.put(task);
    if dispatched_mission_id.is_some() {
        tx.wake_outbox();
    }

    Ok(Some(FireOutcome {
        mission_id: dispatched_mission_id,
    }))
}

pub fn fire_task_in_tx(
    tx: &mut Tx<'_>,
    task_id: &str,
    manual_run_now: bool,
) -> Result<Option<String>, Rejection> {
    let now_ms = tx.now.timestamp_millis();
    Ok(fire_task_at_ms(tx, task_id, now_ms, manual_run_now)?.and_then(|o| o.mission_id))
}

pub fn earliest_next_run_ms(daemon: &AkortDaemon) -> Option<i64> {
    daemon.read(|state| {
        state
            .rows::<v1::ScheduledTask>()
            .values()
            .filter(|task| task.enabled)
            .filter_map(|task| task.next_run_at_ms)
            .min()
    })
}

enum FireStep {
    Fired,
    Skipped,
    Halted,
}

struct RunDueReport {
    fired: usize,
    tx_errors: usize,
    halted: bool,
}

fn retry_backoff(consecutive_failures: u32) -> Duration {
    let shift = consecutive_failures.saturating_sub(1).min(5);
    let secs = INITIAL_RETRY_BACKOFF_SECS
        .checked_shl(shift)
        .unwrap_or(MAX_RETRY_BACKOFF_SECS)
        .min(MAX_RETRY_BACKOFF_SECS);
    Duration::from_secs(secs)
}

#[derive(Clone)]
struct ClaimGate {
    draining: Arc<std::sync::atomic::AtomicBool>,
    shutdown: watch::Receiver<bool>,
    stop_rx: Option<watch::Receiver<bool>>,
}

impl ClaimGate {
    fn new(daemon: &AkortDaemon, stop_rx: Option<&watch::Receiver<bool>>) -> Self {
        Self {
            draining: daemon.draining_flag(),
            shutdown: daemon.shutdown_receiver(),
            stop_rx: stop_rx.cloned(),
        }
    }

    fn halted(&self) -> bool {
        self.draining.load(Ordering::Acquire)
            || *self.shutdown.borrow()
            || self.stop_rx.as_ref().is_some_and(|rx| *rx.borrow())
    }
}

async fn run_due_batch(
    daemon: &AkortDaemon,
    now: DateTime<Utc>,
    stop_rx: Option<&watch::Receiver<bool>>,
) -> RunDueReport {
    let gate = ClaimGate::new(daemon, stop_rx);
    if gate.halted() {
        return RunDueReport {
            fired: 0,
            tx_errors: 0,
            halted: true,
        };
    }
    let now_ms = now.timestamp_millis();
    let due_ids: Vec<String> = daemon.read(|state| {
        let mut due: Vec<&v1::ScheduledTask> = state
            .rows::<v1::ScheduledTask>()
            .values()
            .filter(|t| t.enabled && t.next_run_at_ms.is_some_and(|at| at <= now_ms))
            .collect();
        due.sort_by(|a, b| task_sort_key(a).cmp(&task_sort_key(b)));
        due.into_iter().map(|t| t.id.clone()).collect()
    });

    let mut report = RunDueReport {
        fired: 0,
        tx_errors: 0,
        halted: false,
    };
    for task_id in due_ids {
        if gate.halted() {
            report.halted = true;
            break;
        }
        let id = task_id.clone();
        let tx_gate = gate.clone();
        match daemon
            .host(move |tx| {
                // Serialize admission with the writer so drain/shutdown/stop_rx never races a claim.
                if tx_gate.halted() {
                    return Ok(FireStep::Halted);
                }
                match fire_task_at_ms(tx, &id, now_ms, false)? {
                    Some(_) => Ok(FireStep::Fired),
                    None => Ok(FireStep::Skipped),
                }
            })
            .await
        {
            Ok(Ok(FireStep::Fired)) => report.fired += 1,
            Ok(Ok(FireStep::Skipped)) => {}
            Ok(Ok(FireStep::Halted)) => {
                report.halted = true;
                break;
            }
            Ok(Err(rej)) => {
                report.tx_errors += 1;
                tracing::warn!(%task_id, code = ?rej.code(), "scheduled task fire rejected");
            }
            Err(status) => {
                report.tx_errors += 1;
                tracing::warn!(%task_id, %status, "scheduled task host tx failed");
            }
        }
    }
    report
}

pub async fn run_due(daemon: &AkortDaemon, now: DateTime<Utc>) -> usize {
    run_due_batch(daemon, now, None).await.fired
}

pub async fn run_due_with_stop(
    daemon: &AkortDaemon,
    now: DateTime<Utc>,
    stop_rx: &watch::Receiver<bool>,
) -> usize {
    run_due_batch(daemon, now, Some(stop_rx)).await.fired
}

pub async fn run_scheduled_tasks_loop(
    daemon: Arc<AkortDaemon>,
    notify: Arc<Notify>,
    mut stop_rx: watch::Receiver<bool>,
) {
    let mut consecutive_failures = 0u32;
    loop {
        if *stop_rx.borrow() || daemon.is_shutting_down() {
            break;
        }
        // Register notification interest before reading state so concurrent schedule or drain edits cannot be lost.
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        let sleep_dur = if daemon.is_draining_for_update() {
            consecutive_failures = 0;
            None
        } else {
            match earliest_next_run_ms(&daemon) {
                None => {
                    consecutive_failures = 0;
                    None
                }
                Some(next_ms) => {
                    let now = daemon.now();
                    let now_ms = now.timestamp_millis();
                    if next_ms <= now_ms {
                        if *stop_rx.borrow() || daemon.is_shutting_down() {
                            break;
                        }
                        let report = run_due_batch(&daemon, now, Some(&stop_rx)).await;
                        if *stop_rx.borrow() || daemon.is_shutting_down() {
                            break;
                        }
                        if report.halted {
                            consecutive_failures = 0;
                            continue;
                        }
                        if report.tx_errors > 0 {
                            consecutive_failures = consecutive_failures.saturating_add(1);
                            Some(retry_backoff(consecutive_failures))
                        } else {
                            consecutive_failures = 0;
                            continue;
                        }
                    } else {
                        consecutive_failures = 0;
                        Some(Duration::from_millis(
                            (next_ms - now_ms).min(MAX_LOOP_SLEEP_MS) as u64,
                        ))
                    }
                }
            }
        };

        let sleep_fut = async {
            match sleep_dur {
                Some(dur) => tokio::time::sleep(dur).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            res = stop_rx.changed() => {
                if res.is_err() || *stop_rx.borrow() {
                    break;
                }
            }
            _ = &mut notified => {}
            _ = sleep_fut => {}
        }
    }
}

#[cfg(test)]
mod tests;
