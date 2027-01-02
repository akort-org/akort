use akort_daemon_authz::authz::CommandAction;
use akort_daemon_mission::{harness, mission, remote};
use akort_daemon_plan_engine::pr_links;
use akort_proto::v1;
use prost::Message;
use tonic::Status;

use super::{
    Actor, Admission, AdmitFuture, AkortDaemon, Command, CommandIdentity, LedgerRedact,
    SettledHook, admit, apply_update_settled, meta_identity, remediation, schedule_command_settled,
    send_auto_title_hook,
};
use crate::bound::{reconnect, title};
use crate::error::unsupported;
use crate::storage::{Decision, Tx};
use crate::{docs, mesh, mesh_rpc, plan_engine, process, release_files, scheduler, staging};

fn requires_admission<R>(_tx: &mut Tx, _request: &R) -> Decision {
    Err(unsupported())
}

macro_rules! commands {
    ($($ty:ident => $decide:path, auth |$req:ident, $id:ident| $auth:expr $(, peer_only $peer_only:literal)? $(, redact $secret:ident)? $(, validate $check:path)? $(, admit $admit:path => $admitted:path)? $(, settled $settled:path)?;)*) => {
        $(
            impl Command for v1::$ty {
                const METHOD: &'static str = stringify!($ty);
                $(const PEER_ONLY: bool = $peer_only;)?
                fn identity(&self, env: &str) -> Result<CommandIdentity, Status> {
                    meta_identity(self.meta.as_ref(), env)
                }
                fn decide(tx: &mut Tx, request: &Self) -> Decision {
                    $decide(tx, request)
                }
                fn auth_action(&self, $id: &CommandIdentity) -> CommandAction {
                    let $req = self;
                    $auth
                }
                $(fn ledger_bytes(&self) -> Option<Vec<u8>> {
                    let mut redacted = self.clone();
                    LedgerRedact::redact(&mut redacted.$secret);
                    Some(redacted.encode_to_vec())
                })?
                $(fn validate(&self) -> Result<(), Status> {
                    $check(self)
                })?
                $(fn admit<'a>(&'a self, daemon: &'a AkortDaemon, actor: &'a Actor) -> Option<AdmitFuture<'a>> {
                    Some(Box::pin(async move { Box::new($admit(daemon, actor, self).await) as Admission }))
                }
                fn decide_admitted(tx: &mut Tx, request: &Self, admission: Option<Admission>) -> Decision {
                    match admission.and_then(|admission| admission.downcast().ok()) {
                        Some(admitted) => $admitted(tx, request, *admitted),
                        None => Err(unsupported()),
                    }
                })?
                $(fn settled_hook(&self, daemon: &AkortDaemon, actor: &Actor) -> Option<SettledHook> {
                    $settled(self, daemon, actor)
                })?
            }
        )*
    };
}

commands! {
    StageBatchRequest => staging::stage_batch, auth |_r, _id| CommandAction::StageBatch, redact chunk;
    UpsertProjectRequest => requires_admission, auth |r, _id| {
        if r.workspace_ref.is_some() || r.settings.is_some() {
            CommandAction::OwnerOnly("UpsertProjectRequest")
        } else {
            CommandAction::OwnerOrDeviceOnly("UpsertProjectRequest")
        }
    }, admit crate::bound::projects::admit_upsert_project => akort_daemon_workspace::projects::upsert_project_admitted;
    UpdateProjectRequest => requires_admission, auth |r, _id| {
        if r.set_tracked_folders
            || !r.tracked_folders.is_empty()
            || r.memory_max_mib.is_some()
            || r.memory_high_mib.is_some()
        {
            CommandAction::OwnerOnly("UpdateProjectRequest")
        } else {
            CommandAction::OwnerOrDeviceOnly("UpdateProjectRequest")
        }
    }, admit crate::bound::projects::admit_update_project => akort_daemon_workspace::projects::update_project_admitted;
    OpenFolderRequest => requires_admission, auth |_r, _id| CommandAction::OwnerOnly("OpenFolderRequest"), admit crate::bound::projects::admit_open_folder => akort_daemon_workspace::projects::open_folder::open_folder;
    PreviewImportRequest => requires_admission, auth |_r, _id| CommandAction::OwnerOnly("PreviewImportRequest"), admit crate::bound::import::admit_preview => akort_daemon_import::import::preview_import;
    StageImportRequest => requires_admission, auth |_r, _id| CommandAction::OwnerOnly("StageImportRequest"), admit crate::bound::import::admit_stage => akort_daemon_import::import::stage_import;
    CommitImportRequest => requires_admission, auth |_r, _id| CommandAction::OwnerOnly("CommitImportRequest"), admit crate::bound::import::admit_commit => crate::bound::import::commit_import;
    CancelImportRequest => requires_admission, auth |_r, _id| CommandAction::OwnerOnly("CancelImportRequest"), admit crate::bound::import::admit_cancel => crate::bound::import::cancel_import;
    RemoveImportRequest => akort_daemon_import::import::remove_import, auth |_r, _id| CommandAction::OwnerOnly("RemoveImportRequest");
    CreateMissionRequest => mission::create_mission, auth |_r, _id| CommandAction::OwnerOrDeviceOnly("CreateMissionRequest"), admit crate::bound::mission::admit_create_mission => mission::create_mission_admitted;
    ArchiveMissionRequest => mission::archive_mission, auth |_r, _id| CommandAction::OwnerOrDeviceOnly("ArchiveMissionRequest");
    RenameMissionRequest => mission::title::rename_mission, auth |_r, _id| CommandAction::OwnerOrDeviceOnly("RenameMissionRequest"), validate admit::rename_mission;
    RegenerateMissionTitleRequest => mission::title::regenerate_mission_title, auth |_r, _id| CommandAction::OwnerOrDeviceOnly("RegenerateMissionTitleRequest"), validate admit::regenerate_mission_title, admit title::admit_regenerate_mission_title => mission::title::regenerate_mission_title_admitted;
    ClearContextRequest => mission::delivery::clear_context, auth |_r, _id| CommandAction::AgentControl {
        queue_item_id: None,
        allow_thread_fallback: true,
    }, validate admit::clear_context;
    SendRequest => mission::send, auth |_r, _id| CommandAction::AgentControl {
        queue_item_id: None,
        allow_thread_fallback: true,
    }, validate admit::send, settled send_auto_title_hook;
    EditQueueRequest => mission::edit_queue, auth |r, _id| CommandAction::AgentControl {
        queue_item_id: Some(r.item_id.clone()),
        allow_thread_fallback: false,
    };
    SteerRequest => mission::steer, auth |_r, _id| CommandAction::AgentControl {
        queue_item_id: None,
        allow_thread_fallback: true,
    };
    AnswerRequestRequest => mission::answer_request, auth |r, _id| CommandAction::AnswerRequest {
        request_id: r.request_id.clone(),
    }, redact answer;
    UpdateStageRequest => mission::control::update_stage, auth |r, _id| CommandAction::UpdateStage {
        check_id: r.check_id.clone(),
        waive: r.waive_reason.as_deref().is_some_and(|reason| !reason.trim().is_empty()),
        evidence_ref: r.evidence_ref.clone(),
    };
    UpdateTodoRequest => mission::update_todo, auth |r, _id| CommandAction::UpdateTodo { todo_id: r.todo_id.clone() };
    AskParentRequest => mission::control::ask_parent, auth |r, _id| CommandAction::AskParent {
        context_ref: r.context_ref.clone(),
    };
    EscalateRequest => mission::control::escalate, auth |_r, _id| CommandAction::Escalate;
    SetPermissionsRequest => mission::control::set_permissions, auth |_r, _id| CommandAction::SetPermissions;
    CreateThreadReadGrantRequest => akort_daemon_authz::authz::cross_read::create_thread_read_grant, auth |_r, _id| CommandAction::OwnerOnly("CreateThreadReadGrantRequest"), validate admit::create_thread_read_grant;
    RevokeThreadReadGrantRequest => akort_daemon_authz::authz::cross_read::revoke_thread_read_grant, auth |_r, _id| CommandAction::OwnerOnly("RevokeThreadReadGrantRequest");

    SpawnRequest => scheduler::spawn, auth |r, _id| CommandAction::Spawn {
        parent_id: r.parent_id.clone(),
        child_role_key: r.role_key.clone(),
        wave_id: r.wave_id.clone(),
        action: r.action,
        task_ref: r.task_ref.clone(),
    };
    StopAgentRequest => mission::stop_agent, auth |_r, _id| CommandAction::AgentControl {
        queue_item_id: None,
        allow_thread_fallback: false,
    };
    StopSubtreeRequest => mission::stop_subtree, auth |r, _id| CommandAction::StopSubtree {
        scope_ref: r.scope_ref.clone(),
    };
    StopAllRequest => mission::stop_all, auth |r, _id| CommandAction::StopAll {
        scope_ref: r.scope_ref.clone(),
    };
    ResumeAgentRequest => mission::resume_agent, auth |_r, _id| CommandAction::AgentControl {
        queue_item_id: None,
        allow_thread_fallback: false,
    };
    RestartAgentRequest => mission::restart_agent, auth |_r, _id| CommandAction::AgentControl {
        queue_item_id: None,
        allow_thread_fallback: false,
    };
    PauseTreeRequest => mission::pause_tree, auth |_r, _id| CommandAction::RootTreeControl;
    ResumeTreeRequest => mission::resume_tree, auth |_r, _id| CommandAction::RootTreeControl;
    SetWatcherRequest => mission::set_watcher, auth |r, _id| CommandAction::SetWatcher {
        rule_ref: r.rule_ref.clone(),
        action: r.action,
    };
    KillProcessRequest => process::kill_process, auth |_r, _id| CommandAction::OwnerOnly("KillProcessRequest");
    OpenWaveRequest => mission::waves::open_wave, auth |r, _id| CommandAction::OpenWave {
        parent_id: r.parent_id.clone(),
    };
    SealWaveRequest => mission::waves::seal_wave, auth |r, _id| CommandAction::SealWave {
        wave_id: r.wave_id.clone(),
    };
    NotifyWatcherParentRequest => mission::watchers::notify_watcher_parent, auth |r, _id| CommandAction::NotifyWatcherParent {
        watcher_id: r.watcher_id.clone(),
    };

    EditNodeRequest => plan_engine::edit_node, auth |r, _id| CommandAction::PlanEdit {
        patch_ref: r.patch_ref.clone(),
    };
    ReviewDeltaRequest => plan_engine::review_gates::review_delta, auth |_r, _id| CommandAction::ReviewDelta;
    RunReadyRequest => plan_engine::run_ready, auth |r, _id| CommandAction::RunReady {
        selection_ref: r.selection_ref.clone(),
    };
    GrantFilesRequest => plan_engine::grant_files, auth |_r, _id| CommandAction::GrantFiles;
    ReleaseFilesRequest => release_files::guarded_release_files, auth |r, _id| CommandAction::ReleaseFiles {
        grant_id: r.grant_ref.as_ref().map(|g| g.id.clone()),
    };
    PublishContractRequest => plan_engine::contracts::publish_contract, auth |r, _id| CommandAction::PublishContract {
        signature_ref: r.signature_ref.clone(),
    };
    PlanVerifyLaneRequest => plan_engine::plan_verify_lane, auth |_r, _id| CommandAction::PlanVerifyLane;
    ReviewSubmitRequest => plan_engine::review_submit, auth |r, _id| CommandAction::ReviewSubmit {
        reviewed_sha: r.reviewed_sha.clone(),
        review_slot_id: r.review_slot_id.clone(),
        review_round: r.review_round,
        verdict: r.verdict.clone(),
    };
    TriageFindingRequest => plan_engine::triage_finding, auth |r, _id| CommandAction::TriageFinding {
        disposition: r.disposition,
        assignee: r.assignee.clone(),
        prerequisite: r.prerequisite.clone(),
    };
    UpdateFindingRequest => plan_engine::update_finding, auth |r, _id| CommandAction::UpdateFinding {
        evidence_ref: r.evidence_ref.clone(),
    };
    MarkDoneRequest => plan_engine::mark_done, auth |_r, _id| CommandAction::LaneComplete, redact attestation, admit plan_engine::pipelining::command::admit_mark_done => plan_engine::mark_done_admitted;
    LandLaneRequest => plan_engine::land_lane, auth |_r, _id| CommandAction::LaneComplete;
    RetryLandingRequest => plan_engine::retry_landing, auth |r, _id| CommandAction::RetryLanding {
        stage_receipt: r.stage_receipt.clone(),
    };
    CompactPlanRequest => plan_engine::compact_plan, auth |r, _id| CommandAction::PlanCompact {
        selection: r.selection.clone(),
        selection_ref: r.selection_ref.clone(),
    };
    AdoptAgentRequest => requires_admission, auth |r, _id| CommandAction::PlanEdit {
        patch_ref: Some(v1::Ref {
            kind: "owner".into(),
            id: r.agent_id.clone(),
            ..Default::default()
        }),
    }, admit crate::design::gate::admit_adopt_agent => crate::design::gate::adopt_agent_command;
    AttachDesignRequest => requires_admission, auth |_r, _id| CommandAction::AttachDesign, redact source, validate admit::attach_design, admit crate::design::gate::admit_attach_design => crate::design::gate::attach_design_command;
    ApproveDesignRequest => crate::design::gate::approve_design_command, auth |_r, _id| CommandAction::OwnerOnly("ApproveDesignRequest"), validate admit::approve_design;
    ReviseDesignRequest => crate::design::gate::revise_design_command, auth |_r, _id| CommandAction::OwnerOnly("ReviseDesignRequest"), redact feedback, validate admit::revise_design;
    WaiveDesignGateRequest => crate::design::gate::waive_design_gate_command, auth |_r, _id| CommandAction::OwnerOnly("WaiveDesignGateRequest"), redact reason, validate admit::waive_design_gate;
    UpdateScopeRequest => plan_engine::scope::update_scope, auth |r, _id| CommandAction::UpdateScope {
        criteria: r.patch.as_ref().map(|p| p.criteria.clone()).unwrap_or_default(),
    };

    DocsUpsertRequest => docs::upsert, auth |_r, _id| CommandAction::DocsWrite;
    DocsMarkVerifiedRequest => docs::mark_verified, auth |_r, _id| CommandAction::DocsWrite;
    DocsRebuildIndexRequest => docs::rebuild_index, auth |_r, _id| CommandAction::DocsWrite;
    SetProjectRepoRequest => requires_admission, auth |_r, _id| CommandAction::OwnerOnly("SetProjectRepoRequest"), admit crate::bound::projects::admit_set_project_repo => docs::set_project_repo;

    LinkPrRequest => pr_links::link_pr, auth |_r, _id| CommandAction::OwnerOrDeviceOnly("LinkPrRequest");
    UnlinkPrRequest => pr_links::unlink_pr, auth |r, _id| CommandAction::PrMutate {
        pr_id: r.meta.as_ref().and_then(|m| m.target.as_ref()).and_then(|t| t.entity_id.clone()),
        thread_id: None,
    };
    WatchPrRequest => plan_engine::watch_pr, auth |_r, _id| CommandAction::OwnerOrDeviceOnly("WatchPrRequest");
    GenerateGuideRequest => mission::generate_guide, auth |r, _id| CommandAction::PrMutate {
        pr_id: r.meta.as_ref().and_then(|m| m.target.as_ref()).and_then(|t| t.entity_id.clone()),
        thread_id: None,
    };
    ReplyRequest => plan_engine::reply, auth |r, _id| CommandAction::PrMutate {
        pr_id: None,
        thread_id: Some(r.thread_id.clone()),
    };
    ResolveThreadRequest => plan_engine::resolve_thread, auth |r, _id| CommandAction::PrMutate {
        pr_id: None,
        thread_id: Some(r.thread_id.clone()),
    };
    ApprovePrRequest => plan_engine::approve_pr, auth |_r, _id| CommandAction::OwnerOrDeviceOnly("ApprovePrRequest");
    WithdrawMergeRequest => pr_links::withdraw_merge, auth |r, _id| CommandAction::PrMutate {
        pr_id: r.meta.as_ref().and_then(|m| m.target.as_ref()).and_then(|t| t.entity_id.clone()),
        thread_id: None,
    };

    RegisterHarnessRequest => harness::register_harness, auth |_r, _id| CommandAction::OwnerOnly("RegisterHarnessRequest");
    DiscoverModelsRequest => harness::discover_models, auth |_r, _id| CommandAction::OwnerOrDeviceOnly("DiscoverModelsRequest");
    SetFallbackPolicyRequest => scheduler::set_fallback_policy, auth |_r, _id| CommandAction::OwnerOrDeviceOnly("SetFallbackPolicyRequest");
    FailbackRequest => scheduler::failback, auth |_r, _id| CommandAction::OwnerOrDeviceOnly("FailbackRequest");
    UpdateRoleRequest => harness::update_role, auth |_r, _id| CommandAction::OwnerOnly("UpdateRoleRequest");
    SetMcpServerRequest => harness::set_mcp_server, auth |_r, _id| CommandAction::OwnerOnly("SetMcpServerRequest"), redact config, validate harness::admit_set_mcp_server;
    SetAgentRouteRequest => scheduler::set_agent_route, auth |_r, _id| CommandAction::OwnerOrDeviceOnly("SetAgentRouteRequest");
    SetModelApprovalPolicyRequest => crate::routing::governance::set_model_approval_policy, auth |_r, _id| CommandAction::OwnerOnly("SetModelApprovalPolicyRequest"), validate admit::set_model_approval_policy;
    ApproveModelRequest => crate::routing::governance::approve_model, auth |_r, _id| CommandAction::OwnerOnly("ApproveModelRequest"), validate admit::approve_model;
    DenyModelRequest => crate::routing::governance::deny_model, auth |_r, _id| CommandAction::OwnerOnly("DenyModelRequest");
    AddAccountSourceRequest => requires_admission, auth |_r, _id| CommandAction::OwnerOnly("AddAccountSourceRequest"), redact source, validate admit::add_account_source, admit crate::routing::accounts::admit_add_account_source => crate::routing::accounts::add_account_source;
    UpdateAccountSourceRequest => requires_admission, auth |_r, _id| CommandAction::OwnerOnly("UpdateAccountSourceRequest"), redact source, validate admit::update_account_source, admit crate::routing::accounts::admit_update_account_source => crate::routing::accounts::update_account_source;
    RemoveAccountSourceRequest => requires_admission, auth |_r, _id| CommandAction::OwnerOnly("RemoveAccountSourceRequest"), admit crate::routing::accounts::admit_remove_account_source => crate::routing::accounts::remove_account_source;
    ReorderAccountSourcesRequest => crate::routing::accounts::reorder_account_sources, auth |_r, _id| CommandAction::OwnerOnly("ReorderAccountSourcesRequest");
    BindTabRequest => requires_admission, auth |_r, _id| CommandAction::BrowserBinding("BindTabRequest"), validate admit::bind_tab, admit crate::browser::admit_bind_tab => crate::browser::bind_tab;
    UnbindTabRequest => requires_admission, auth |_r, _id| CommandAction::BrowserBinding("UnbindTabRequest"), admit crate::browser::admit_unbind_tab => crate::browser::unbind_tab;
    RevokeBridgeTokenRequest => akort_daemon_kernel::ipc::revoke_bridge_token, auth |_r, _id| CommandAction::OwnerOnly("RevokeBridgeTokenRequest");
    MintBridgeTokenRequest => requires_admission, auth |_r, _id| CommandAction::OwnerOnly("MintBridgeTokenRequest"), validate akort_daemon_kernel::ipc::validate_mint_bridge_token, admit crate::bound::bridge_token::admit_mint_bridge_token => akort_daemon_kernel::ipc::mint_bridge_token_tx;

    CheckForUpdateRequest => requires_admission, auth |_r, _id| CommandAction::OwnerOnly("CheckForUpdateRequest"), redact manifest_url, admit crate::bound::updates::admit_check_for_update => akort_daemon_updater::updater::control::check_for_update;
    StageUpdateRequest => requires_admission, auth |_r, _id| CommandAction::OwnerOnly("StageUpdateRequest"), admit crate::bound::updates::admit_stage_update => akort_daemon_updater::updater::control::stage_update;
    ApplyUpdateRequest => requires_admission, auth |_r, _id| CommandAction::OwnerOnly("ApplyUpdateRequest"), admit crate::bound::updates::admit_apply_update => akort_daemon_updater::updater::control::apply_update, settled apply_update_settled;
    CancelUpdateRequest => requires_admission, auth |_r, _id| CommandAction::OwnerOnly("CancelUpdateRequest"), admit crate::bound::updates::admit_cancel_update => akort_daemon_updater::updater::control::cancel_update;
    SetUpdatePolicyRequest => requires_admission, auth |_r, _id| CommandAction::OwnerOnly("SetUpdatePolicyRequest"), redact policy, admit crate::bound::updates::admit_set_update_policy => akort_daemon_updater::updater::control::set_update_policy;

    RevokeDeviceRequest => mesh::devices::revoke_device, auth |_r, _id| CommandAction::OwnerOnly("RevokeDeviceRequest");
    LaunchLocalAccountLoginRequest => requires_admission, auth |_r, _id| CommandAction::OwnerOnly("LaunchLocalAccountLoginRequest"), validate admit::launch_local_account_login, admit remediation::admit_local_account_login => remediation::launch_local_account_login, settled crate::routing::accounts::local_login_settled;
    LinkEnvironmentRequest => remote::link_environment, auth |_r, _id| CommandAction::OwnerOnly("LinkEnvironmentRequest"), peer_only true;
    UnlinkEnvironmentRequest => remote::unlink_environment, auth |_r, _id| CommandAction::OwnerOnly("UnlinkEnvironmentRequest");
    DispatchBranchRequest => mesh_rpc::service::dispatch_branch, auth |_r, _id| CommandAction::OwnerOnly("DispatchBranchRequest"), peer_only true;
    RunRemoteCommandRequest => mesh::remote_command::reserve_exec, auth |_r, _id| CommandAction::OwnerOnly("RunRemoteCommandRequest"), peer_only true;
    HandoffMissionRequest => remote::handoff_mission, auth |_r, _id| CommandAction::OwnerOnly("HandoffMissionRequest"), peer_only true;
    PrepareTransferRequest => remote::prepare_transfer, auth |_r, _id| CommandAction::OwnerOnly("PrepareTransferRequest"), peer_only true;
    DeliverPeerMessageRequest => crate::bound::remote::deliver_peer_message, auth |_r, _id| CommandAction::OwnerOnly("DeliverPeerMessageRequest"), peer_only true;
    AcquireLeaseRequest => process::acquire_lease, auth |r, _id| CommandAction::LeaseAcquire {
        holder_id: r.holder_id.clone(),
    };
    ReleaseLeaseRequest => process::release_lease, auth |r, _id| CommandAction::LeaseRelease {
        lease_id: r.lease_id.clone(),
    };
    CancelWaitRequest => process::cancel_wait, auth |r, _id| CommandAction::LeaseCancelWait {
        waiter_id: r.waiter_id.clone(),
    };
    ForceReleaseRequest => process::force_release, auth |r, _id| if r.confirm_quiesced { CommandAction::OwnerOnly("ForceReleaseRequest") } else { CommandAction::OwnerOrDeviceOnly("ForceReleaseRequest") };
    DeclareResourceRequest => process::declare_resource, auth |_r, _id| CommandAction::DeclareResource;

    UpsertScheduledTaskRequest => crate::scheduled_tasks::decide_upsert, auth |r, _id| CommandAction::UpsertScheduledTask {
        scheduled_task_id: r.scheduled_task_id.clone(),
        project_id: r.project_id.clone(),
        bound_mission_id: r.bound_mission_id.clone(),
        clear_bound_mission: r.clear_bound_mission,
    }, settled schedule_command_settled;
    DeleteScheduledTaskRequest => crate::scheduled_tasks::decide_delete, auth |r, _id| CommandAction::DeleteScheduledTask {
        scheduled_task_id: r.scheduled_task_id.clone(),
    }, settled schedule_command_settled;
    RunScheduledTaskNowRequest => crate::scheduled_tasks::decide_run_now, auth |r, _id| CommandAction::RunScheduledTaskNow {
        scheduled_task_id: r.scheduled_task_id.clone(),
    }, settled schedule_command_settled;
}

impl Command for v1::RegisterPushTokenRequest {
    const METHOD: &'static str = "RegisterPushTokenRequest";

    fn identity(&self, env: &str) -> Result<CommandIdentity, Status> {
        meta_identity(self.meta.as_ref(), env)
    }

    fn decide(_tx: &mut Tx, _request: &Self) -> Decision {
        Err(unsupported())
    }

    fn auth_action(&self, _identity: &CommandIdentity) -> CommandAction {
        CommandAction::OwnerOrDeviceOnly(Self::METHOD)
    }

    /// Relay endpoints can carry capability paths, so they are scrubbed alongside the token.
    fn ledger_bytes(&self) -> Option<Vec<u8>> {
        let mut redacted = self.clone();
        LedgerRedact::redact(&mut redacted.token);
        LedgerRedact::redact(&mut redacted.endpoint);
        Some(redacted.encode_to_vec())
    }

    fn admit<'a>(&'a self, daemon: &'a AkortDaemon, actor: &'a Actor) -> Option<AdmitFuture<'a>> {
        Some(Box::pin(async move {
            Box::new(remediation::admit_push_token(daemon, actor, self).await) as Admission
        }))
    }

    fn decide_admitted(tx: &mut Tx, request: &Self, admission: Option<Admission>) -> Decision {
        match admission.and_then(|admission| admission.downcast().ok()) {
            Some(admitted) => remediation::register_push_token(tx, request, *admitted),
            None => Err(unsupported()),
        }
    }
}

impl Command for v1::SetAccountStatusRequest {
    const METHOD: &'static str = "SetAccountStatusRequest";

    fn identity(&self, env: &str) -> Result<CommandIdentity, Status> {
        akort_proto::parse_request_id("idempotency_key", &self.idempotency_key)
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        Ok(CommandIdentity {
            request_id: self.idempotency_key.clone(),
            target: v1::Target {
                environment_id: env.to_owned(),
                entity_id: Some(self.account_id.clone()),
                ..Default::default()
            },
            device: None,
        })
    }

    fn decide(tx: &mut Tx, request: &Self) -> Decision {
        scheduler::set_account_status(tx, request, None)
    }

    fn auth_action(&self, _identity: &CommandIdentity) -> CommandAction {
        CommandAction::OwnerOrDeviceOnly(Self::METHOD)
    }

    fn admit<'a>(&'a self, daemon: &'a AkortDaemon, _actor: &'a Actor) -> Option<AdmitFuture<'a>> {
        if !reconnect::needs_evidence(daemon, self) {
            return None;
        }
        Some(Box::pin(async move {
            Box::new(reconnect::admit(daemon, &self.account_id).await) as Admission
        }))
    }

    /// Without evidence a reconnect is refused, so one that was not admitted never passes.
    fn decide_admitted(tx: &mut Tx, request: &Self, admission: Option<Admission>) -> Decision {
        let admitted = admission
            .and_then(|admission| admission.downcast::<reconnect::AdmittedReconnect>().ok());
        let evidence = admitted
            .as_ref()
            .and_then(|admitted| admitted.evidence.clone());
        scheduler::set_account_status(tx, request, evidence)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_project_memory_limits_require_owner() {
        let id = CommandIdentity {
            request_id: "req-1".into(),
            target: v1::Target::default(),
            device: None,
        };
        let plain = v1::UpdateProjectRequest {
            archived: Some(true),
            ..Default::default()
        };
        assert!(matches!(
            plain.auth_action(&id),
            CommandAction::OwnerOrDeviceOnly("UpdateProjectRequest")
        ));
        for req in [
            v1::UpdateProjectRequest {
                memory_max_mib: Some(2048),
                ..Default::default()
            },
            v1::UpdateProjectRequest {
                memory_high_mib: Some(1024),
                ..Default::default()
            },
            v1::UpdateProjectRequest {
                memory_max_mib: Some(0),
                ..Default::default()
            },
        ] {
            assert!(matches!(
                req.auth_action(&id),
                CommandAction::OwnerOnly("UpdateProjectRequest")
            ));
        }
    }
}
