use akort_daemon_authz::authz::{self, ActorKind, ReadScope};
use akort_proto::v1;
use serde_json::{Map, Value, json};

use super::{build_meta, default_target, opt_bool, opt_str, reject_unknown_keys, req_str, req_u64};
use crate::daemon::{Actor, AkortDaemon};
use crate::mcp::McpError;

fn req_i64(args: &Map<String, Value>, key: &str) -> Result<i64, McpError> {
    match args.get(key) {
        Some(Value::Number(n)) => n
            .as_i64()
            .ok_or_else(|| McpError::InvalidArgument(format!("{key} must be a 64-bit integer"))),
        Some(_) => Err(McpError::InvalidArgument(format!(
            "{key} must be a 64-bit integer"
        ))),
        None => Err(McpError::InvalidArgument(format!("{key} is required"))),
    }
}

fn opt_non_empty_str(args: &Map<String, Value>, key: &str) -> Result<Option<String>, McpError> {
    match opt_str(args, key)? {
        None => Ok(None),
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(McpError::InvalidArgument(format!(
                    "{key} must not be empty"
                )));
            }
            Ok(Some(trimmed.to_owned()))
        }
    }
}

fn parse_weekdays(map: &Map<String, Value>) -> Result<Vec<u32>, McpError> {
    match map.get("weekdays") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            if items.len() > akort_proto::MAX_SCHEDULE_WEEKDAYS {
                return Err(McpError::InvalidArgument(format!(
                    "schedule.weekdays must contain at most {} entries",
                    akort_proto::MAX_SCHEDULE_WEEKDAYS
                )));
            }
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let raw = item.as_u64().ok_or_else(|| {
                    McpError::InvalidArgument(
                        "schedule.weekdays items must be integers in 0..=6".into(),
                    )
                })?;
                let day = u32::try_from(raw).map_err(|_| {
                    McpError::InvalidArgument(
                        "schedule.weekdays items must be integers in 0..=6".into(),
                    )
                })?;
                if day > 6 {
                    return Err(McpError::InvalidArgument(
                        "schedule.weekdays items must be integers in 0..=6".into(),
                    ));
                }
                out.push(day);
            }
            Ok(out)
        }
        Some(_) => Err(McpError::InvalidArgument(
            "schedule.weekdays must be an array of integers".into(),
        )),
    }
}

fn parse_schedule_trigger(raw: &Value) -> Result<v1::ScheduledTaskTrigger, McpError> {
    use v1::scheduled_task_trigger::Kind;
    let map = raw
        .as_object()
        .ok_or_else(|| McpError::InvalidArgument("schedule must be a JSON object".into()))?;
    let schedule_type = req_str(map, "type")?;
    let kind = match schedule_type {
        "interval" => {
            reject_unknown_keys(map, &["type", "every_ms"])?;
            let every_ms = req_u64(map, "every_ms")?;
            Kind::Interval(v1::IntervalTrigger { every_ms })
        }
        "fixed_time" => {
            reject_unknown_keys(map, &["type", "time_of_day", "weekdays", "timezone"])?;
            let time_of_day = req_str(map, "time_of_day")?.to_owned();
            let weekdays = parse_weekdays(map)?;
            let timezone = opt_str(map, "timezone")?.unwrap_or_default().to_owned();
            Kind::FixedTime(v1::FixedTimeTrigger {
                time_of_day,
                weekdays,
                timezone,
            })
        }
        "cron" => {
            reject_unknown_keys(map, &["type", "expression", "timezone"])?;
            let expression = req_str(map, "expression")?.to_owned();
            let timezone = opt_str(map, "timezone")?.unwrap_or_default().to_owned();
            Kind::Cron(v1::CronTrigger {
                expression,
                timezone,
            })
        }
        "once" => {
            reject_unknown_keys(map, &["type", "run_at_ms"])?;
            let run_at_ms = req_i64(map, "run_at_ms")?;
            Kind::Once(v1::OnceTrigger { run_at_ms })
        }
        other => {
            return Err(McpError::InvalidArgument(format!(
                "unknown schedule type {other:?}"
            )));
        }
    };
    Ok(v1::ScheduledTaskTrigger { kind: Some(kind) })
}

fn parse_max_iterations(
    args: &Map<String, Value>,
    is_update: bool,
) -> Result<(Option<u32>, bool), McpError> {
    let explicit_clear = opt_bool(args, "clear_max_iterations")?.unwrap_or(false);
    match args.get("max_iterations") {
        None => Ok((None, explicit_clear)),
        Some(Value::Null) => Ok((None, explicit_clear || is_update)),
        Some(Value::Number(n)) => {
            if explicit_clear {
                return Err(McpError::InvalidArgument(
                    "cannot set both max_iterations and clear_max_iterations".into(),
                ));
            }
            let raw = n.as_u64().ok_or_else(|| {
                McpError::InvalidArgument("max_iterations must be a positive integer".into())
            })?;
            let max = u32::try_from(raw)
                .map_err(|_| McpError::InvalidArgument("max_iterations overflows u32".into()))?;
            if max < 1 {
                return Err(McpError::InvalidArgument(
                    "max_iterations must be >= 1".into(),
                ));
            }
            Ok((Some(max), false))
        }
        Some(_) => Err(McpError::InvalidArgument(
            "max_iterations must be a positive integer or null".into(),
        )),
    }
}

fn ensure_receipt_accepted(receipt: &v1::Receipt) -> Result<(), McpError> {
    match receipt
        .phase
        .and_then(|raw| v1::ReceiptPhase::try_from(raw).ok())
    {
        Some(v1::ReceiptPhase::Accepted | v1::ReceiptPhase::Completed) => Ok(()),
        _ => match receipt.issue.as_ref() {
            Some(issue) => Err(McpError::from_issue(issue)),
            None => Err(McpError::Internal("scheduled task command rejected".into())),
        },
    }
}

fn serialize_trigger(trigger: Option<&v1::ScheduledTaskTrigger>) -> Value {
    use v1::scheduled_task_trigger::Kind;
    match trigger.and_then(|t| t.kind.as_ref()) {
        Some(Kind::Interval(iv)) => json!({
            "type": "interval",
            "every_ms": iv.every_ms,
        }),
        Some(Kind::FixedTime(ft)) => json!({
            "type": "fixed_time",
            "time_of_day": ft.time_of_day,
            "weekdays": ft.weekdays,
            "timezone": ft.timezone,
        }),
        Some(Kind::Cron(c)) => json!({
            "type": "cron",
            "expression": c.expression,
            "timezone": c.timezone,
        }),
        Some(Kind::Once(o)) => json!({
            "type": "once",
            "run_at_ms": o.run_at_ms,
        }),
        None => Value::Null,
    }
}

fn run_status_label(raw: Option<i32>) -> Option<&'static str> {
    raw.and_then(|v| v1::ScheduledTaskRunStatus::try_from(v).ok())
        .map(|s| match s {
            v1::ScheduledTaskRunStatus::Never => "never",
            v1::ScheduledTaskRunStatus::Succeeded => "succeeded",
            v1::ScheduledTaskRunStatus::Failed => "failed",
            v1::ScheduledTaskRunStatus::Running => "running",
        })
}

fn serialize_task(task: &v1::ScheduledTask) -> Value {
    json!({
        "id": task.id,
        "project_id": task.project_id,
        "bound_mission_id": task.bound_mission_id,
        "title": task.title,
        "prompt": task.prompt,
        "schedule": serialize_trigger(task.trigger.as_ref()),
        "enabled": task.enabled,
        "fresh_session": task.fresh_session,
        "max_iterations": task.max_iterations,
        "run_count": task.run_count,
        "next_run_at_ms": task.next_run_at_ms,
        "last_run_at_ms": task.last_run_at_ms,
        "last_run_status": run_status_label(task.last_run_status),
        "last_run_mission_id": task.last_run_mission_id,
        "last_error": task.last_error,
        "created_at_ms": task.created_at_ms,
        "updated_at_ms": task.updated_at_ms,
    })
}

pub(super) async fn handle_schedule_task(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(
        args,
        &[
            "scheduled_task_id",
            "project_id",
            "title",
            "prompt",
            "schedule",
            "enabled",
            "bind_to_current_thread",
            "fresh_session",
            "max_iterations",
            "clear_max_iterations",
            "client_request_id",
        ],
    )?;

    let scheduled_task_id = opt_non_empty_str(args, "scheduled_task_id")?;
    let is_update = scheduled_task_id.is_some();

    // Pass explicit project_id straight through so authz fails closed on cross-project access.
    let explicit_project_id = opt_non_empty_str(args, "project_id")?;
    let project_id = match explicit_project_id {
        Some(pid) => Some(pid),
        None if !is_update => match &actor.kind {
            ActorKind::Agent { mission_id, .. } => {
                daemon.read(|state| authz::mission_project(state, mission_id).map(str::to_owned))
            }
            _ => None,
        },
        None => None,
    };

    let title = opt_str(args, "title")?.map(str::to_owned);
    let prompt = opt_str(args, "prompt")?.map(str::to_owned);
    let trigger = match args.get("schedule") {
        None | Some(Value::Null) => None,
        Some(val) => Some(parse_schedule_trigger(val)?),
    };
    let enabled = opt_bool(args, "enabled")?;
    let fresh_session = opt_bool(args, "fresh_session")?;
    let (max_iterations, clear_max_iterations) = parse_max_iterations(args, is_update)?;

    let (bound_mission_id, clear_bound_mission) = match opt_bool(args, "bind_to_current_thread")? {
        Some(true) => {
            let mission_id = authz::agent_mission(actor)
                .filter(|m| !m.is_empty())
                .ok_or_else(|| {
                    McpError::InvalidArgument(
                        "bind_to_current_thread requires an agent caller with a mission".into(),
                    )
                })?;
            (Some(mission_id.to_owned()), false)
        }
        Some(false) => (None, is_update),
        None => (None, false),
    };

    let mut target = default_target(
        daemon,
        actor,
        None,
        None,
        None,
        None,
        scheduled_task_id.as_deref(),
    );
    target.project_id = project_id.clone();
    let meta = build_meta(request_id, actor, target, 0);

    let receipt = daemon
        .submit(
            actor,
            v1::UpsertScheduledTaskRequest {
                meta,
                scheduled_task_id: scheduled_task_id.clone(),
                project_id,
                bound_mission_id,
                title,
                prompt,
                trigger,
                enabled,
                fresh_session,
                max_iterations,
                clear_max_iterations,
                clear_bound_mission,
            },
        )
        .await?;
    ensure_receipt_accepted(&receipt)?;

    let task_id = receipt
        .result
        .as_ref()
        .map(|r| r.id.as_str())
        .filter(|id| !id.is_empty())
        .or(scheduled_task_id.as_deref())
        .ok_or_else(|| McpError::Internal("upsert receipt missing scheduled task id".into()))?
        .to_owned();

    let effective_request_id = if receipt.client_request_id.is_empty() {
        request_id
    } else {
        receipt.client_request_id.as_str()
    };

    // An idempotent replay can return an accepted receipt after the task was deleted.
    let Some(task) = daemon.read(|state| state.get::<v1::ScheduledTask>(&task_id).cloned()) else {
        return Ok((
            json!({
                "scheduled_task_id": task_id,
                "replayed": true,
                "deleted": true,
                "client_request_id": effective_request_id,
            }),
            false,
        ));
    };

    Ok((
        json!({
            "scheduled_task_id": task.id,
            "project_id": task.project_id,
            "title": task.title,
            "enabled": task.enabled,
            "next_run_at_ms": task.next_run_at_ms,
            "bound_mission_id": task.bound_mission_id,
            "fresh_session": task.fresh_session,
            "max_iterations": task.max_iterations,
            "run_count": task.run_count,
            "client_request_id": effective_request_id,
        }),
        false,
    ))
}

pub(super) async fn handle_list_scheduled_tasks(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(
        args,
        &[
            "project_id",
            "scheduled_task_id",
            "enabled_only",
            "client_request_id",
        ],
    )?;

    let project_id = opt_str(args, "project_id")?
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let scheduled_task_id = opt_str(args, "scheduled_task_id")?
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let enabled_only = opt_bool(args, "enabled_only")?;

    let scope = ReadScope::ScheduledTasks {
        project_id: project_id.clone(),
        scheduled_task_id: scheduled_task_id.clone(),
    };

    let tasks = daemon
        .read_visible(actor, scope, move |state, viewer| {
            let effective_project_id = match &viewer.actor.kind {
                ActorKind::Agent { mission_id, .. } => Some(
                    authz::mission_project(state, mission_id)
                        .ok_or_else(|| {
                            McpError::PermissionDenied("agent mission project not found".into())
                        })?
                        .to_owned(),
                ),
                _ => project_id,
            };
            let req = v1::ListScheduledTasksRequest {
                window: None,
                project_id: effective_project_id,
                scheduled_task_id,
                enabled_only,
            };
            Ok::<_, McpError>(crate::scheduled_tasks::list_tasks(state, &req))
        })
        .await??;

    let rows: Vec<Value> = tasks.iter().map(serialize_task).collect();
    Ok((json!({ "tasks": rows }), false))
}

pub(super) async fn handle_delete_scheduled_task(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(args, &["scheduled_task_id", "client_request_id"])?;

    let scheduled_task_id = req_str(args, "scheduled_task_id")?.trim().to_owned();
    if scheduled_task_id.is_empty() {
        return Err(McpError::InvalidArgument(
            "scheduled_task_id is required".into(),
        ));
    }

    let target = default_target(
        daemon,
        actor,
        None,
        None,
        None,
        None,
        Some(&scheduled_task_id),
    );
    let meta = build_meta(request_id, actor, target, 0);

    let receipt = daemon
        .submit(
            actor,
            v1::DeleteScheduledTaskRequest {
                meta,
                scheduled_task_id: scheduled_task_id.clone(),
            },
        )
        .await?;
    ensure_receipt_accepted(&receipt)?;

    Ok((
        json!({
            "scheduled_task_id": scheduled_task_id,
            "deleted": true,
        }),
        false,
    ))
}

#[cfg(test)]
#[path = "schedule_tests.rs"]
mod tests;
