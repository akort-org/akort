use akort_proto::v1;

use crate::adopt_command::AdmittedAdopt;
use crate::design::engine::{ArtifactPathError, artifact_sha256, parse_design, read_artifact};
use crate::design::gate::{AdmittedDesignAttachment, VerifiedDesign};
use crate::error::{invalid, not_found, revision_conflict, unsupported};

pub(crate) async fn admit_adopt_agent(
    daemon: &crate::daemon::AkortDaemon,
    actor: &crate::daemon::Actor,
    request: &v1::AdoptAgentRequest,
) -> AdmittedAdopt {
    let node_id = match crate::plan_engine::node_target(&request.meta) {
        Ok(id) => id,
        Err(rejection) => {
            return AdmittedAdopt {
                actor: actor.clone(),
                evidence: Some(Err(rejection)),
                fence: None,
            };
        }
    };
    let target_mission = crate::mission::target(&request.meta)
        .ok()
        .and_then(|t| t.mission_id.clone())
        .filter(|id| !id.is_empty());
    let precheck = daemon.read(|state| {
        let Some(meta) = state.internal.nodes.get(&node_id) else {
            return Err(not_found());
        };
        if target_mission
            .as_deref()
            .is_some_and(|mission| mission != meta.mission_id)
        {
            return Err(not_found());
        }
        Ok(meta.mission_id.clone())
    });
    let mission_id = match precheck {
        Ok(id) => id,
        Err(rejection) => {
            return AdmittedAdopt {
                actor: actor.clone(),
                evidence: Some(Err(rejection)),
                fence: None,
            };
        }
    };
    let node_for_sql = node_id.clone();
    let recorded_stamp = daemon
        .query_ledger(move |sql| Ok(crate::plan_engine::read_adoption_stamp(sql, &node_for_sql)))
        .await
        .ok()
        .and_then(|res| res.ok())
        .flatten();
    let live_replay = daemon.read(|state| {
        crate::plan_engine::adoption_stamp_valid(
            state,
            &mission_id,
            &node_id,
            recorded_stamp.as_deref(),
        )
    });
    if live_replay {
        AdmittedAdopt {
            actor: actor.clone(),
            evidence: None,
            fence: None,
        }
    } else {
        match crate::plan_engine::collect_adopt_evidence(daemon, &request.agent_id, Some(&node_id))
            .await
        {
            Ok((ev, fence)) => {
                match crate::plan_engine::verify_adopt_evidence_off_lock(&ev, &fence).await {
                    Ok(()) => AdmittedAdopt {
                        actor: actor.clone(),
                        evidence: Some(Ok(ev)),
                        fence: Some(fence),
                    },
                    Err(rejection) => AdmittedAdopt {
                        actor: actor.clone(),
                        evidence: Some(Err(rejection)),
                        fence: None,
                    },
                }
            }
            Err(rejection) => AdmittedAdopt {
                actor: actor.clone(),
                evidence: Some(Err(rejection)),
                fence: None,
            },
        }
    }
}

pub(crate) async fn admit_attach_design(
    daemon: &crate::daemon::AkortDaemon,
    _actor: &crate::daemon::Actor,
    request: &v1::AttachDesignRequest,
) -> AdmittedDesignAttachment {
    let node_id = match crate::plan_engine::node_target(&request.meta) {
        Ok(id) => id,
        Err(rejection) => {
            return AdmittedDesignAttachment {
                result: Err(rejection),
            };
        }
    };
    let target_mission = crate::mission::target(&request.meta)
        .ok()
        .and_then(|t| t.mission_id.clone())
        .filter(|id| !id.is_empty());
    let lookup = daemon.read(|state| {
        let Some(meta) = state.internal.nodes.get(&node_id) else {
            return Err(not_found());
        };
        if target_mission
            .as_deref()
            .is_some_and(|mission| mission != meta.mission_id)
        {
            return Err(not_found());
        }
        let project_id = state
            .get::<v1::Mission>(&meta.mission_id)
            .map(|m| m.project_id.clone())
            .filter(|id| !id.is_empty());
        let workspace_id = project_id
            .as_deref()
            .and_then(|pid| state.get::<v1::Project>(pid))
            .and_then(|p| p.workspace_ref.as_ref())
            .map(|ws| ws.id.clone())
            .filter(|id| !id.trim().is_empty());
        Ok((project_id, workspace_id))
    });
    let (project_id, workspace_id) = match lookup {
        Ok(found) => found,
        Err(rejection) => {
            return AdmittedDesignAttachment {
                result: Err(rejection),
            };
        }
    };
    let Some(source) = &request.source else {
        return AdmittedDesignAttachment {
            result: Err(invalid()),
        };
    };
    match source {
        v1::attach_design_request::Source::ExternalRef(_) => AdmittedDesignAttachment {
            result: Ok(VerifiedDesign::External),
        },
        v1::attach_design_request::Source::Path(rel_path) => {
            let Some(project_id) = project_id else {
                return AdmittedDesignAttachment {
                    result: Err(unsupported()),
                };
            };
            let pid_for_sql = project_id.clone();
            let bound = daemon
                .query_ledger(move |sql| Ok(crate::docs::bound_root(sql, &pid_for_sql)?))
                .await
                .ok()
                .flatten();
            let (root, from_repo_binding) = match bound {
                Some(path) => (Some(path), true),
                None => (
                    workspace_id.as_deref().and_then(|ws_id| {
                        daemon
                            .workspaces()
                            .and_then(|workspaces| workspaces.resolve(ws_id).ok())
                    }),
                    false,
                ),
            };
            let Some(root) = root else {
                return AdmittedDesignAttachment {
                    result: Err(unsupported()),
                };
            };
            let rel_path = rel_path.clone();
            let expected_digest = request.content_digest.clone();
            let root_for_read = root.clone();
            let state_dir = daemon.state_dir().to_path_buf();
            let verified = tokio::task::spawn_blocking(move || {
                let bytes = read_artifact(&root_for_read, &rel_path).map_err(|err| match err {
                    ArtifactPathError::NotFound => not_found(),
                    _ => invalid(),
                })?;
                parse_design(&bytes).map_err(|_| invalid())?;
                if artifact_sha256(&bytes) != expected_digest {
                    return Err(revision_conflict(0));
                }
                crate::artifacts::store_artifact_blob(&state_dir, &bytes)
                    .map_err(|_| unsupported())?;
                Ok(VerifiedDesign::Local {
                    project_id,
                    root: root_for_read,
                    workspace_id,
                    from_repo_binding,
                })
            })
            .await
            .map_err(|_| unsupported())
            .and_then(|inner| inner);
            AdmittedDesignAttachment { result: verified }
        }
    }
}
