use std::path::PathBuf;

use akort_daemon_workspace::design::source::RootedFs;
use akort_design::ErrorCode;
use akort_design_host::{Companions, DesignHostError, capture};
use akort_proto::v1;

use crate::adopt_command::AdmittedAdopt;
use crate::design::gate::{AdmittedDesignAttachment, NativeBindingMeta, VerifiedDesign};
use crate::error::{Rejection, gate_blocked, invalid, not_found, revision_conflict, unsupported};
use crate::harness::workspace::WorkspaceResolver;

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
    AdmittedDesignAttachment {
        result: verify_attachment(daemon, request).await,
    }
}

async fn verify_attachment(
    daemon: &crate::daemon::AkortDaemon,
    request: &v1::AttachDesignRequest,
) -> Result<VerifiedDesign, Rejection> {
    let node_id = crate::plan_engine::node_target(&request.meta)?;
    let target_mission = crate::mission::target(&request.meta)
        .ok()
        .and_then(|t| t.mission_id.clone())
        .filter(|id| !id.is_empty());
    let (project_id, workspace_id) = daemon.read(|state| {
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
    })?;
    let path = match request.source.as_ref().ok_or_else(invalid)? {
        v1::attach_design_request::Source::ExternalRef(_) => return Ok(VerifiedDesign::External),
        v1::attach_design_request::Source::Path(path) => path.clone(),
    };
    let project_id = project_id.ok_or_else(unsupported)?;
    let bound_project = project_id.clone();
    let bound_root = daemon
        .query_ledger(move |sql| Ok(crate::docs::bound_root(sql, &bound_project)?))
        .await
        .map_err(|error| {
            refused(&DesignHostError::Io(format!(
                "cannot read the repo binding: {error}"
            )))
        })?;
    let workspaces = daemon.workspaces().cloned();
    let expected_digest = request.content_digest.clone();
    let state_dir = daemon.state_dir().to_path_buf();
    let source_key = format!("attach\0{project_id}\0{path}");
    let attached = daemon
        .design_jobs()
        .run(source_key, move || {
            let from_repo_binding = bound_root.is_some();
            let root = match bound_root {
                Some(root) => root,
                None => match workspace_root(workspaces.as_deref(), workspace_id.as_deref()) {
                    Ok(root) => root,
                    Err(rejection) => return Ok(Err(rejection)),
                },
            };
            let captured = capture(&RootedFs::open(&root)?, &path, Companions::default())?;
            if captured.bundle.digest() != expected_digest {
                return Ok(Err(revision_conflict(0)));
            }
            let bundle = captured.bundle.encode();
            crate::artifacts::store_artifact_blob(&state_dir, &bundle)?;
            Ok(Ok(VerifiedDesign::Local {
                binding: NativeBindingMeta {
                    project_id,
                    root,
                    workspace_id,
                    from_repo_binding,
                    witness: captured.witness,
                },
                bundle_bytes: bundle.len() as u64,
            }))
        })
        .await;
    attached.unwrap_or_else(|error| Err(refused(&error)))
}

fn workspace_root(
    workspaces: Option<&WorkspaceResolver>,
    workspace_id: Option<&str>,
) -> Result<PathBuf, Rejection> {
    let (Some(workspaces), Some(workspace_id)) = (workspaces, workspace_id) else {
        return Err(unsupported());
    };
    workspaces.resolve(workspace_id).map_err(|error| {
        tracing::warn!(code = "design_attach_failed", %error, "cannot open the project workspace");
        unsupported()
    })
}

/// `design_capture` blockers mean the host failed and a retry can work; the log keeps the reason.
fn refused(error: &DesignHostError) -> Rejection {
    tracing::warn!(code = error.code(), %error, "design attachment refused");
    match error {
        DesignHostError::Engine {
            code: ErrorCode::NotFound,
            ..
        } => not_found(),
        DesignHostError::Engine {
            code:
                ErrorCode::UnsupportedFeature
                | ErrorCode::UnsupportedFilesystemAtomics
                | ErrorCode::UnsupportedPlatformJail,
            ..
        } => unsupported(),
        // A merge conflict is a file or folder that changed while it was read.
        DesignHostError::Engine {
            code: ErrorCode::IoError | ErrorCode::InternalError | ErrorCode::MergeConflict,
            ..
        }
        | DesignHostError::Busy
        | DesignHostError::DeadlineExceeded
        | DesignHostError::Stalled
        | DesignHostError::Panicked { .. }
        | DesignHostError::Io(_) => gate_blocked(
            v1::Ref {
                kind: "design_capture".into(),
                id: error.code().into(),
                ..Default::default()
            },
            1,
        ),
        DesignHostError::Engine { .. }
        | DesignHostError::Bundle(_)
        | DesignHostError::Capture(_) => invalid(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_failures_are_blocked_with_their_code_and_bad_designs_are_not() {
        let engine = |code| DesignHostError::Engine {
            code,
            message: "x".into(),
        };
        for (error, id) in [
            (engine(ErrorCode::IoError), "IO_ERROR"),
            (engine(ErrorCode::InternalError), "INTERNAL_ERROR"),
            (engine(ErrorCode::MergeConflict), "MERGE_CONFLICT"),
            (DesignHostError::Busy, "BUSY"),
            (DesignHostError::DeadlineExceeded, "DEADLINE_EXCEEDED"),
            (DesignHostError::Stalled, "STALLED"),
            (
                DesignHostError::Panicked {
                    message: "x".into(),
                },
                "PANICKED",
            ),
            (DesignHostError::Io("x".into()), "IO_ERROR"),
        ] {
            let rejection = refused(&error);
            assert_eq!(rejection.code(), Some(v1::IssueCode::GateBlocked));
            let blockers = rejection.issue().blockers.as_ref().expect("blockers");
            assert_eq!(
                (blockers.kind.as_str(), blockers.id.as_str()),
                ("design_capture", id)
            );
        }
        for (code, expected) in [
            (ErrorCode::NotFound, v1::IssueCode::NotFound),
            (ErrorCode::ParseError, v1::IssueCode::InvalidArgument),
            (ErrorCode::LimitExceeded, v1::IssueCode::InvalidArgument),
            (ErrorCode::UnsupportedFeature, v1::IssueCode::Unsupported),
            (
                ErrorCode::UnsupportedFilesystemAtomics,
                v1::IssueCode::Unsupported,
            ),
            (
                ErrorCode::UnsupportedPlatformJail,
                v1::IssueCode::Unsupported,
            ),
        ] {
            let rejection = refused(&engine(code));
            assert_eq!(rejection.code(), Some(expected));
            assert_eq!(rejection.issue().blockers, None);
        }
    }
}
