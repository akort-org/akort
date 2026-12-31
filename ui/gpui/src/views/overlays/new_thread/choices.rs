//! Worktree, environment and route choices offered by the new-thread popover.

use crate::v1;
use akort_accounts::{account_health_admits, default_model_rank};
use akort_ui_session::session::{DesktopSession, resolve_agent_route_view};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WorktreeChoice {
    pub(crate) label: String,
    pub(crate) policy: v1::WorktreePolicy,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EnvChoice {
    pub(crate) id: String,
    pub(crate) label: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StartingRouteChoice {
    pub(crate) label: String,
    pub(crate) route: Option<v1::RouteTarget>,
}

pub(crate) fn available_worktrees(_session: &DesktopSession) -> Vec<WorktreeChoice> {
    vec![
        WorktreeChoice {
            label: "New worktree".to_owned(),
            policy: v1::WorktreePolicy::IsolatedPerLane,
        },
        WorktreeChoice {
            label: "Project folder".to_owned(),
            policy: v1::WorktreePolicy::SharedCheckout,
        },
    ]
}

pub(crate) fn available_environments(session: &DesktopSession) -> Vec<EnvChoice> {
    vec![EnvChoice {
        id: session.snapshot.environment_id.clone(),
        label: "Local".to_owned(),
    }]
}

fn has_usable_account(session: &DesktopSession, harness_key: &str) -> bool {
    session.snapshot.accounts.values().any(|acc| {
        acc.harness_key == harness_key
            && acc.status == Some(v1::AccountLifecycleStatus::AccountStatusActive as i32)
            && account_health_admits(acc)
    })
}

fn pool_for_harness<'a>(session: &'a DesktopSession, harness_key: &str) -> Option<&'a str> {
    session
        .snapshot
        .pools
        .values()
        .find(|p| p.harness_key == harness_key)
        .map(|p| p.pool_key.as_str())
        .filter(|k| !k.is_empty())
}

pub(crate) fn available_starting_routes(
    session: &DesktopSession,
    selected_env_id: &str,
) -> Vec<StartingRouteChoice> {
    let coord_route = session
        .coordinator_agent_id()
        .map(|id| resolve_agent_route_view(&session.snapshot, &id))
        .filter(|view| !view.harness_key.is_empty() && !view.model_key.is_empty());

    let mut connected_models: Vec<&v1::Model> = session
        .snapshot
        .models
        .values()
        .filter(|model| {
            session
                .snapshot
                .harnesses
                .get(&model.harness_key)
                .is_some_and(|h| h.connection == Some(v1::HarnessConnection::Connected as i32))
                && pool_for_harness(session, &model.harness_key).is_some()
                && has_usable_account(session, &model.harness_key)
        })
        .collect();
    connected_models.sort_by(|a, b| {
        a.harness_key
            .cmp(&b.harness_key)
            .then_with(|| {
                default_model_rank(&[], &a.model_key).cmp(&default_model_rank(&[], &b.model_key))
            })
            .then_with(|| a.label.cmp(&b.label))
            .then_with(|| a.model_key.cmp(&b.model_key))
    });

    let build_target = |model: &v1::Model| -> Option<v1::RouteTarget> {
        let pool_key = pool_for_harness(session, &model.harness_key)?;
        let local_env = session.snapshot.environment_id.as_str();
        let remote_gpu_model = !model.host_environment_id.is_empty()
            && model.host_environment_id != local_env
            && model.host_environment_id != selected_env_id;
        let (environment_id, exec_mode) = if remote_gpu_model {
            (
                model.host_environment_id.clone(),
                v1::RouteExecutionMode::RemoteInferenceLocalExecution,
            )
        } else {
            let env = if !selected_env_id.is_empty() {
                selected_env_id.to_owned()
            } else if !model.host_environment_id.is_empty() {
                model.host_environment_id.clone()
            } else {
                local_env.to_owned()
            };
            (env, v1::RouteExecutionMode::LocalExecution)
        };
        Some(v1::RouteTarget {
            environment_id,
            harness_key: model.harness_key.clone(),
            model_key: model.model_key.clone(),
            pool_key: pool_key.to_owned(),
            effort_key: None,
            execution_mode: Some(exec_mode as i32),
        })
    };

    let default_model = coord_route
        .as_ref()
        .and_then(|view| {
            connected_models
                .iter()
                .copied()
                .find(|m| m.harness_key == view.harness_key && m.model_key == view.model_key)
        })
        .or_else(|| connected_models.first().copied());

    let mut choices = Vec::new();
    if let Some(primary) = default_model {
        let model_label = if primary.label.is_empty() {
            primary.model_key.as_str()
        } else {
            primary.label.as_str()
        };
        choices.push(StartingRouteChoice {
            label: format!("Default · {model_label}"),
            route: build_target(primary),
        });
    } else {
        let fallback_label = coord_route
            .as_ref()
            .map(|r| format!("Default · {}", r.display_pill))
            .unwrap_or_else(|| "Default route".to_owned());
        choices.push(StartingRouteChoice {
            label: fallback_label,
            route: None,
        });
    }

    for model in connected_models {
        // The same model on another host is another route.
        if default_model.is_some_and(|default| std::ptr::eq(default, model)) {
            continue;
        }
        let model_label = if model.label.is_empty() {
            model.model_key.as_str()
        } else {
            model.label.as_str()
        };
        let harness_label = session
            .snapshot
            .harnesses
            .get(&model.harness_key)
            .map(|h| h.label.as_str())
            .filter(|l| !l.is_empty())
            .unwrap_or(model.harness_key.as_str());
        let route = build_target(model);
        let host = route
            .as_ref()
            .filter(|route| route.environment_id != session.snapshot.environment_id)
            .and_then(|route| session.snapshot.environments.get(&route.environment_id))
            .map_or_else(String::new, |env| format!(" · {}", env.name));
        choices.push(StartingRouteChoice {
            label: format!("{model_label} · {harness_label}{host}"),
            route,
        });
    }
    choices
}

#[cfg(test)]
#[path = "choices_tests.rs"]
mod tests;
