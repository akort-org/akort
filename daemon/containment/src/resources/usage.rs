//! Live memory usage and read-back limits for `EnvironmentService.GetResourceUsage`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use akort_proto::v1;

use super::slices::{Names, SliceFs, SliceUsage};
use super::{LimitState, ProjectState, Resources};

#[cfg(test)]
mod tests;

fn proto_limit_state(state: LimitState) -> v1::LimitState {
    match state {
        LimitState::None => v1::LimitState::None,
        LimitState::Applied => v1::LimitState::Applied,
        LimitState::Capped => v1::LimitState::Capped,
        LimitState::WaitingForAgents => v1::LimitState::WaitingForAgents,
        LimitState::WaitingForMemory => v1::LimitState::WaitingForMemory,
        LimitState::Failed => v1::LimitState::Failed,
    }
}

/// A failed or waiting-for-agents project may live in either slice; its home is the one with the limit that was read back.
fn ambiguous_limit(state: Option<&ProjectState>) -> Option<(Option<u64>, Option<u64>)> {
    state
        .filter(|state| {
            matches!(
                state.limit,
                LimitState::Failed | LimitState::WaitingForAgents
            )
        })
        .map(|state| (state.max_bytes, state.high_bytes))
        .filter(|limit| *limit != (None, None))
}

fn read_project_slice(
    slices: &dyn SliceFs,
    names: &Names,
    project_id: &str,
    state: Option<&ProjectState>,
) -> Result<Option<SliceUsage>, (String, std::io::Error)> {
    let prefer_shared =
        state.is_none_or(|s| matches!(s.limit, LimitState::None | LimitState::Capped));
    let (primary, secondary) = if prefer_shared {
        (names.shared_child(project_id), names.own(project_id))
    } else {
        (names.own(project_id), names.shared_child(project_id))
    };
    match slices.read(&primary) {
        Ok(Some(usage)) => {
            let Some(limit) =
                ambiguous_limit(state).filter(|limit| *limit != (usage.max, usage.high))
            else {
                return Ok(Some(usage));
            };
            let other = slices
                .read(&secondary)
                .map_err(|error| (secondary, error))?;
            let home = other.filter(|other| limit == (other.max, other.high));
            Ok(Some(home.unwrap_or(usage)))
        }
        Ok(None) => slices.read(&secondary).map_err(|error| (secondary, error)),
        Err(error) => Err((primary, error)),
    }
}

pub(crate) fn read_blocking(
    slices: &dyn SliceFs,
    names: &Names,
    pool_bytes: u64,
    states: &BTreeMap<String, ProjectState>,
    project_ids: Vec<String>,
) -> v1::GetResourceUsageResponse {
    let shared_slice = names.shared();
    let mut shared_error = None;
    let shared_max_bytes = match slices.read(&shared_slice) {
        Ok(Some(usage)) => usage.max.unwrap_or(0),
        Ok(None) => 0,
        Err(error) => {
            tracing::warn!(
                code = "resource_usage_shared_read_failed",
                slice = %shared_slice,
                %error,
                "failed to read shared slice memory limit"
            );
            shared_error = Some(format!("failed to read {shared_slice}: {error}"));
            0
        }
    };

    let mut all_projects: BTreeSet<String> = project_ids.into_iter().collect();
    all_projects.extend(states.keys().cloned());

    let mut rows = Vec::with_capacity(all_projects.len());
    for project_id in all_projects {
        let state = states.get(&project_id);
        match read_project_slice(slices, names, &project_id, state) {
            Ok(Some(usage)) => rows.push(v1::ProjectMemory {
                project_id,
                used_bytes: usage.current,
                max_bytes: usage.max,
                high_bytes: usage.high,
                state: Some(proto_limit_state(state.map_or(LimitState::None, |s| s.limit)) as i32),
                detail: state.map(|s| s.detail.clone()).unwrap_or_default(),
            }),
            Ok(None) => {
                if let Some(state) = state {
                    rows.push(v1::ProjectMemory {
                        project_id,
                        used_bytes: 0,
                        max_bytes: None,
                        high_bytes: None,
                        state: Some(proto_limit_state(state.limit) as i32),
                        detail: state.detail.clone(),
                    });
                }
            }
            Err((slice, error)) => {
                tracing::warn!(
                    code = "resource_usage_slice_read_failed",
                    project_id = %project_id,
                    slice = %slice,
                    %error,
                    "failed to read project slice memory usage"
                );
                let limited = state.is_some_and(|s| s.max_bytes.is_some());
                if !limited && slice == names.shared_child(&project_id) {
                    shared_error.get_or_insert_with(|| format!("failed to read {slice}: {error}"));
                }
                rows.push(v1::ProjectMemory {
                    project_id,
                    used_bytes: 0,
                    max_bytes: None,
                    high_bytes: None,
                    state: Some(v1::LimitState::Failed as i32),
                    detail: format!("failed to read {slice}: {error}"),
                });
            }
        }
    }

    v1::GetResourceUsageResponse {
        unavailable_reason: None,
        pool_bytes,
        shared_max_bytes,
        rows,
        shared_error,
    }
}

/// Reads live memory usage and read-back limits for `project_ids` (plus any projects tracked by the keeper).
pub async fn read(
    resources: &Resources,
    project_ids: Vec<String>,
) -> Result<v1::GetResourceUsageResponse, String> {
    let support = match resources.support() {
        Ok(support) => support,
        Err(unavailable) => {
            return Ok(v1::GetResourceUsageResponse {
                unavailable_reason: Some(unavailable.to_string()),
                pool_bytes: 0,
                shared_max_bytes: 0,
                rows: Vec::new(),
                shared_error: None,
            });
        }
    };
    let slices = Arc::clone(&support.slices);
    let names = support.names.clone();
    let pool_bytes = support.pool_bytes;
    let states = resources.project_states();
    tokio::task::spawn_blocking(move || {
        read_blocking(slices.as_ref(), &names, pool_bytes, &states, project_ids)
    })
    .await
    .map_err(|error| format!("reading resource usage failed: {error}"))
}
