use akort_proto::v1;
use akort_proto::v1::IssueCode;

use crate::error::{invalid, issue};
use crate::staging::{STAGED_BATCH_KIND, read_sealed, target_key};
use crate::state::ReviewBinding;
use crate::storage::Tx;

/// The child's initial task: a pre-staged `task_ref` (CAS-rebound on delivery) or inline `task_text`.
pub(super) enum SpawnTask {
    None,
    Staged {
        task: v1::Ref,
        bound_key: String,
        /// Review binding text queued after the sealed body, which cannot carry the footer.
        binding_notice: Option<String>,
    },
    Inline(String),
}

/// Inline task cap; larger bodies must be pre-staged and passed as `task_ref`.
pub const MAX_SPAWN_TASK_TEXT: usize = 32 * 1024;

impl SpawnTask {
    /// Appends the resolved review slot/round so the reviewer knows what to submit; a sealed staged body gets a separate notice message.
    pub(super) fn with_review_binding(
        self,
        binding: &ReviewBinding,
    ) -> Result<Self, crate::error::Rejection> {
        let footer = review_binding_footer(binding);
        let text = match self {
            Self::None => footer.trim_start().to_owned(),
            Self::Inline(text) => text + &footer,
            Self::Staged {
                task, bound_key, ..
            } => {
                return Ok(Self::Staged {
                    task,
                    bound_key,
                    binding_notice: Some(footer.trim_start().to_owned()),
                });
            }
        };
        if text.len() > MAX_SPAWN_TASK_TEXT {
            return Err(invalid());
        }
        Ok(Self::Inline(text))
    }
}

fn review_binding_footer(binding: &ReviewBinding) -> String {
    let subject = if binding.plan_id.is_empty() {
        format!("lane_id={}, head_sha={}", binding.lane_id, binding.head_sha)
    } else {
        format!("plan_id={}", binding.plan_id)
    };
    format!(
        "\n\nReview binding: {subject}, review_slot_id={}, review_round={}",
        binding.review_slot_id, binding.round
    )
}

pub(super) fn spawn_task(
    tx: &Tx,
    request: &v1::SpawnRequest,
    spawn_target: &v1::Target,
) -> Result<SpawnTask, crate::error::Rejection> {
    let task = request.task_ref.clone().filter(|r| !r.id.is_empty());
    let text = request.task_text.clone().filter(|text| !text.is_empty());
    match (task, text) {
        (Some(_), Some(_)) => Err(invalid()),
        (None, Some(text)) if text.len() > MAX_SPAWN_TASK_TEXT => Err(invalid()),
        (None, Some(text)) => Ok(SpawnTask::Inline(text)),
        (Some(task), None) => {
            let bound_key = validate_task_ref(tx, &task, spawn_target)?;
            Ok(SpawnTask::Staged {
                task,
                bound_key,
                binding_notice: None,
            })
        }
        (None, None) => Ok(SpawnTask::None),
    }
}

/// Stages (inline) or rebinds (staged) the task onto `child` and queues it there, inside the spawn tx.
pub(super) fn deliver_task(
    tx: &mut Tx,
    agent_id: &str,
    child: &v1::Target,
    round: u32,
    task: SpawnTask,
) -> Result<(), crate::error::Rejection> {
    match task {
        SpawnTask::None => Ok(()),
        SpawnTask::Staged {
            task,
            bound_key,
            binding_notice,
        } => {
            rebind_task(tx, &task.id, &bound_key, child)?;
            crate::mission::park_spawn_task(tx, child, task)?;
            match binding_notice {
                Some(notice) => stage_and_queue_text(
                    tx,
                    child,
                    format!("spawn-task-{agent_id}-r{round}-binding"),
                    notice,
                ),
                None => Ok(()),
            }
        }
        SpawnTask::Inline(text) => {
            stage_and_queue_text(tx, child, format!("spawn-task-{agent_id}-r{round}"), text)
        }
    }
}

fn stage_and_queue_text(
    tx: &mut Tx,
    child: &v1::Target,
    batch_id: String,
    text: String,
) -> Result<(), crate::error::Rejection> {
    crate::staging::stage_batch(
        tx,
        &v1::StageBatchRequest {
            meta: Some(v1::CommandMeta {
                target: Some(child.clone()),
                ..Default::default()
            }),
            batch_id: batch_id.clone(),
            purpose: Some(v1::StagePurpose::MessageBody as i32),
            ordinal: 0,
            digest: crate::staging::digest(text.as_bytes()),
            chunk: text.into_bytes(),
            final_chunk: true,
        },
    )?;
    let message = tx.make_ref(STAGED_BATCH_KIND, &batch_id, 1);
    crate::mission::park_spawn_task(tx, child, message)
}

pub(super) fn agent_target(env: &str, agent_id: &str, thread_id: &str) -> v1::Target {
    v1::Target {
        environment_id: env.to_owned(),
        thread_id: Some(thread_id.to_owned()),
        entity_id: Some(agent_id.to_owned()),
        ..Default::default()
    }
}

/// A staged task must be the caller's own `MessageBody`, unbound or bound to this spawn's target; returns its current key.
fn validate_task_ref(
    tx: &Tx,
    task: &v1::Ref,
    spawn_target: &v1::Target,
) -> Result<String, crate::error::Rejection> {
    read_sealed(tx, task, v1::StagePurpose::MessageBody, spawn_target)?;
    let bound_key = tx
        .internal_ref()
        .staged_bindings
        .get(&task.id)
        .map(|binding| binding.target_key.clone())
        .ok_or_else(|| issue(IssueCode::PermissionDenied))?;
    if !bound_key.is_empty() && bound_key != target_key(spawn_target) {
        return Err(issue(IssueCode::PermissionDenied));
    }
    Ok(bound_key)
}

/// CAS-rebinds the task batch from the spawn target to the child thread so later queue promotion can read it.
fn rebind_task(
    tx: &mut Tx,
    batch_id: &str,
    expected_key: &str,
    child: &v1::Target,
) -> Result<(), crate::error::Rejection> {
    let child_key = target_key(child);
    let binding = tx
        .internal()
        .staged_bindings
        .get_mut(batch_id)
        .filter(|binding| binding.target_key == expected_key)
        .ok_or_else(|| issue(IssueCode::RevisionConflict))?;
    binding.target_key = child_key;
    Ok(())
}
