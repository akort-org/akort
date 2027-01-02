use akort_daemon_authz::authz::ActorKind;
use akort_daemon_workspace::artifacts::staged::stage_artifact_blob;
use akort_daemon_workspace::design::source::RootedFs;
use akort_daemon_workspace::harness::workspace::{CheckoutFence, agent_checkout_fence};
use akort_design::ErrorCode;
use akort_design_host::{Companions, DesignHostError, capture};
use akort_proto::v1;
use tonic::Status;

use crate::adopt_command::AdmittedAdopt;
use crate::daemon::{Actor, AkortDaemon};
use crate::design::gate::{
    AdmittedDesignAttachment, NativeBindingMeta, VerifiedDesign, agent_may_attach,
    design_capture_blocked,
};
use crate::design::preview::WorkspaceSelectors;
use crate::error::{Rejection, invalid, issue, not_found, revision_conflict, unsupported};

#[cfg(any(test, feature = "test-support"))]
mod test_support;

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
            };
        }
    };
    let target_mission = akort_daemon_mission::mission::target(&request.meta)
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
    let evidence = if live_replay {
        None
    } else {
        Some(
            crate::plan_engine::collect_adopt_evidence(daemon, &request.agent_id, Some(&node_id))
                .await,
        )
    };
    AdmittedAdopt {
        actor: actor.clone(),
        evidence,
    }
}

impl AkortDaemon {
    /// Submits `AttachDesign` for `path` in the caller's folder; the daemon takes the digest of what it reads.
    pub async fn attach_workspace_design(
        &self,
        actor: &Actor,
        meta: v1::CommandMeta,
        path: String,
    ) -> Result<v1::Receipt, Status> {
        let request = v1::AttachDesignRequest {
            meta: Some(meta),
            source: Some(v1::attach_design_request::Source::Path(path)),
            content_digest: String::new(),
        };
        self.submit(actor, request).await
    }
}

pub(crate) async fn admit_attach_design(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: &v1::AttachDesignRequest,
) -> AdmittedDesignAttachment {
    let agent_id = match &actor.kind {
        ActorKind::Agent { agent_id, .. } => Some(agent_id.as_str()),
        ActorKind::Owner | ActorKind::Device | ActorKind::Bridge { .. } => None,
    };
    let (fence, result) = match verify_attachment(daemon, actor, agent_id, request).await {
        Ok((fence, verified)) => (fence, Ok(verified)),
        Err(rejection) => (None, Err(rejection)),
    };
    let admitted = AdmittedDesignAttachment {
        agent_id: agent_id.map(str::to_owned),
        fence,
        result,
    };
    #[cfg(any(test, feature = "test-support"))]
    test_support::reached(daemon.state_dir(), test_support::Point::Admitted);
    admitted
}

async fn verify_attachment(
    daemon: &AkortDaemon,
    actor: &Actor,
    agent_id: Option<&str>,
    request: &v1::AttachDesignRequest,
) -> Result<(Option<CheckoutFence>, VerifiedDesign), Rejection> {
    let request_id = &request.meta.as_ref().ok_or_else(invalid)?.client_request_id;
    let is_answered = daemon
        .has_receipt_for_request(actor, request_id)
        .await
        .map_err(|error| ledger_unreadable("receipts", &error))?;
    if is_answered {
        return Ok((None, VerifiedDesign::Answered));
    }
    let node_id = crate::plan_engine::node_target(&request.meta)?;
    let source = request.source.as_ref().ok_or_else(invalid)?;
    let is_external = matches!(source, v1::attach_design_request::Source::ExternalRef(_));
    if agent_id.is_some() && is_external {
        return Err(issue(v1::IssueCode::PermissionDenied));
    }
    // The owner and devices must name what they reviewed.
    if agent_id.is_none() && request.content_digest.is_empty() {
        return Err(invalid());
    }
    let target_mission = akort_daemon_mission::mission::target(&request.meta)
        .ok()
        .and_then(|t| t.mission_id.clone())
        .filter(|id| !id.is_empty());
    let workspaces = daemon.workspaces().cloned();
    let state_dir = daemon.state_dir().to_path_buf();
    let selected = daemon.read(|state| {
        let meta = state.internal.nodes.get(&node_id).filter(|meta| {
            target_mission
                .as_deref()
                .is_none_or(|mission| mission == meta.mission_id)
        });
        let fence = if let Some(agent_id) = agent_id {
            let node = state.get::<v1::PlanNode>(&node_id);
            let may_attach = meta.zip(node).is_some_and(|(meta, node)| {
                agent_may_attach(state, agent_id, &meta.mission_id, node)
            });
            if !may_attach {
                return Err(issue(v1::IssueCode::PermissionDenied));
            }
            agent_checkout_fence(state, agent_id).map_err(|error| {
                tracing::warn!(
                    code = "design_attach_checkout_unavailable",
                    agent_id,
                    %error,
                    "agent worktree is not ready for design attachment"
                );
                unsupported().with_reason(&error.to_string())
            })?
        } else {
            None
        };
        let meta = meta.ok_or_else(not_found)?;
        let project_id = state
            .get::<v1::Mission>(&meta.mission_id)
            .map(|m| m.project_id.clone())
            .filter(|id| !id.is_empty());
        Ok(project_id.map(|project_id| {
            let workspace = WorkspaceSelectors::collect(
                state,
                workspaces,
                state_dir.clone(),
                project_id.clone(),
                Some(meta.mission_id.clone()),
            );
            (project_id, workspace, fence)
        }))
    })?;
    let path = match source {
        v1::attach_design_request::Source::ExternalRef(_) => {
            return Ok((None, VerifiedDesign::External));
        }
        v1::attach_design_request::Source::Path(path) => path.clone(),
    };
    let (project_id, workspace, fence) = selected.ok_or_else(unsupported)?;
    let bound_project = project_id.clone();
    let repo_root = daemon
        .query_ledger(move |sql| Ok(crate::docs::bound_root(sql, &bound_project)?))
        .await
        .map_err(|error| ledger_unreadable("repo binding", &error))?;
    let expected_digest = request.content_digest.clone();
    let folder_key = fence
        .as_ref()
        .map(|fence| fence.cwd.to_string_lossy().into_owned())
        .unwrap_or_default();
    let source_key = format!("attach\0{project_id}\0{folder_key}\0{path}");
    let checkout_cwd = fence.as_ref().map(|fence| fence.cwd.clone());
    // Equal keys only wait for each other, so every request gets a blob of its own.
    let attached = daemon
        .design_jobs()
        .run(source_key, move || {
            let root = match checkout_cwd {
                Some(cwd) => cwd,
                None => match workspace.resolve() {
                    Ok(root) => root,
                    Err(error) => {
                        tracing::warn!(code = "design_attach_failed", %error, "the mission has no usable folder");
                        return Ok(Err(unsupported()));
                    }
                },
            };
            #[cfg(any(test, feature = "test-support"))]
            test_support::reached(&state_dir, test_support::Point::Capture);
            let captured = capture(&RootedFs::open(&root)?, &path, Companions::default())?;
            if !expected_digest.is_empty() && captured.bundle.digest() != expected_digest {
                return Ok(Err(revision_conflict(0)));
            }
            let bundle = captured.bundle.encode();
            Ok(Ok(VerifiedDesign::Local {
                binding: Box::new(NativeBindingMeta {
                    project_id,
                    root,
                    repo_root,
                    witness: captured.witness,
                }),
                blob: stage_artifact_blob(&state_dir, &bundle)?,
                bundle_bytes: bundle.len() as u64,
            }))
        })
        .await;
    attached
        .unwrap_or_else(|error| Err(refused(&error)))
        .map(|verified| (fence, verified))
}

fn ledger_unreadable(what: &str, error: &dyn std::fmt::Display) -> Rejection {
    refused(&DesignHostError::Io(format!(
        "cannot read the {what}: {error}"
    )))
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
        | DesignHostError::Io(_) => design_capture_blocked(error.code()),
        DesignHostError::Engine { .. }
        | DesignHostError::Bundle(_)
        | DesignHostError::Capture(_) => invalid(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::test_support::{TempDir, open_seeded};
    use crate::fixture::ids;

    /// The daemon has no workspaces, so an admission that goes on to read the folder ends as `Unsupported`.
    #[tokio::test]
    async fn adoption_reads_the_folder_neither_for_a_live_replay_nor_for_another_mission() {
        let dir = TempDir::new("adopt-admission");
        let daemon = open_seeded(&dir);
        let node = v1::PlanNode {
            id: "admitted".into(),
            kind: Some(v1::PlanNodeKind::Lane as i32),
            requires_pr: Some(false),
            ..Default::default()
        };
        let added = daemon.plan_add_node(ids::MISSION_LIVE, "atlas-app", node);
        added.await.expect("add node");
        let admit = async |mission_id: &str| {
            let request = v1::AdoptAgentRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: akort_proto::new_request_id(),
                    target: Some(v1::Target {
                        environment_id: daemon.environment_id().to_owned(),
                        mission_id: Some(mission_id.to_owned()),
                        node_id: Some("admitted".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                agent_id: ids::AGENT_QUALITY.into(),
            };
            let admitted = admit_adopt_agent(&daemon, &Actor::owner(), &request).await;
            let refused = |read: Result<_, Rejection>| read.expect_err("no workspaces").code();
            admitted.evidence.map(refused)
        };

        let (unsupported, not_found) = (v1::IssueCode::Unsupported, v1::IssueCode::NotFound);
        assert_eq!(admit(ids::MISSION_LIVE).await, Some(Some(unsupported)));
        assert_eq!(admit("mission-other").await, Some(Some(not_found)));

        let recorded = daemon.host(|tx| {
            let request = crate::plan_engine::AdoptRequest {
                agent_id: ids::AGENT_QUALITY,
                node_id: "admitted",
                mission_id: ids::MISSION_LIVE,
            };
            let evidence = crate::plan_engine::AdoptEvidence {
                head_sha: "b".repeat(40),
                workspace_id: Some("atlas-app+atlas-api".into()),
                workspace_path: None,
                git_dir: None,
                observed_node_revision: None,
                observed_agent_stamp: None,
            };
            crate::plan_engine::adopt_agent(tx, &Actor::owner(), &request, &evidence)
        });
        recorded.await.expect("host").expect("adopt");
        assert_eq!(
            admit(ids::MISSION_LIVE).await,
            None,
            "a replay reads nothing"
        );
        assert_eq!(admit("mission-other").await, Some(Some(not_found)));
        daemon.shutdown();
    }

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
