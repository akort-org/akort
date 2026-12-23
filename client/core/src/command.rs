use akort_proto::account_name::named_account;
use prost::Message;

use crate::ClientError;
use crate::client::{AkortClient, Rpc};
use crate::v1;

macro_rules! define_commands {
    (
        meta { $( $variant:ident ( $req:ident ) => $method:ident , )* }
        keyed { $( $kvariant:ident ( $kreq:ident ) => $kmethod:ident , )* }
    ) => {
        /// Every receipt-returning write, wrapping its generated request unchanged.
        #[derive(Debug, Clone, PartialEq)]
        #[allow(clippy::large_enum_variant)]
        pub enum Command {
            $( $variant(v1::$req), )*
            $( $kvariant(v1::$kreq), )*
        }

        impl Command {
            /// The generated snake_case RPC name.
            pub fn method(&self) -> &'static str {
                match self {
                    $( Self::$variant(_) => stringify!($method), )*
                    $( Self::$kvariant(_) => stringify!($kmethod), )*
                }
            }

            /// The full gRPC path a `ForwardedCommandEnvelope.method` must carry for this command.
            pub fn grpc_path(&self) -> String {
                crate::client::grpc_path(self.method())
                    .expect("every command is a generated unary RPC")
            }

            /// `CommandMeta` for envelope commands; `None` for explicit recovery envelopes keyed by `idempotency_key`.
            pub fn meta(&self) -> Option<&v1::CommandMeta> {
                match self {
                    $( Self::$variant(request) => request.meta.as_ref(), )*
                    $( Self::$kvariant(_) => None, )*
                }
            }

            pub fn meta_mut(&mut self) -> Option<&mut v1::CommandMeta> {
                match self {
                    $( Self::$variant(request) => Some(request.meta.get_or_insert_with(Default::default)), )*
                    $( Self::$kvariant(_) => None, )*
                }
            }

            fn key_mut(&mut self) -> Option<&mut String> {
                match self {
                    $( Self::$variant(_) => None, )*
                    $( Self::$kvariant(request) => Some(&mut request.idempotency_key), )*
                }
            }

            pub fn encode(&self) -> Vec<u8> {
                match self {
                    $( Self::$variant(request) => request.encode_to_vec(), )*
                    $( Self::$kvariant(request) => request.encode_to_vec(), )*
                }
            }

            pub fn decode(method: &str, bytes: &[u8]) -> Option<Self> {
                match method {
                    $( stringify!($method) => v1::$req::decode(bytes).ok().map(Self::$variant), )*
                    $( stringify!($kmethod) => v1::$kreq::decode(bytes).ok().map(Self::$kvariant), )*
                    _ => None,
                }
            }

            pub fn dispatch(self, client: &dyn AkortClient) -> Rpc<v1::Receipt> {
                match self {
                    $( Self::$variant(request) => client.$method(request), )*
                    $( Self::$kvariant(request) => client.$kmethod(request), )*
                }
            }
        }
    };
}

define_commands! {
    meta {
        StageBatch(StageBatchRequest) => stage_batch,
        CreateProject(CreateProjectRequest) => create_project,
        PreviewImport(PreviewImportRequest) => preview_import,
        StageImport(StageImportRequest) => stage_import,
        CommitImport(CommitImportRequest) => commit_import,
        CancelImport(CancelImportRequest) => cancel_import,
        RemoveImport(RemoveImportRequest) => remove_import,
        CreateMission(CreateMissionRequest) => create_mission,
        ArchiveMission(ArchiveMissionRequest) => archive_mission,
        Send(SendRequest) => send,
        Queue(QueueRequest) => queue,
        EditQueue(EditQueueRequest) => edit_queue,
        Steer(SteerRequest) => steer,
        AnswerRequest(AnswerRequestRequest) => answer_request,
        UpdateStage(UpdateStageRequest) => update_stage,
        UpdateTodo(UpdateTodoRequest) => update_todo,
        AskParent(AskParentRequest) => ask_parent,
        Escalate(EscalateRequest) => escalate,
        SetPermissions(SetPermissionsRequest) => set_permissions,
        Spawn(SpawnRequest) => spawn,
        StopAgent(StopAgentRequest) => stop_agent,
        StopSubtree(StopSubtreeRequest) => stop_subtree,
        StopAll(StopAllRequest) => stop_all,
        ResumeAgent(ResumeAgentRequest) => resume_agent,
        RestartAgent(RestartAgentRequest) => restart_agent,
        PauseTree(PauseTreeRequest) => pause_tree,
        ResumeTree(ResumeTreeRequest) => resume_tree,
        SetWatcher(SetWatcherRequest) => set_watcher,
        KillProcess(KillProcessRequest) => kill_process,
        EditNode(EditNodeRequest) => edit_node,
        ReviewDelta(ReviewDeltaRequest) => review_delta,
        RunReady(RunReadyRequest) => run_ready,
        GrantFiles(GrantFilesRequest) => grant_files,
        ReleaseFiles(ReleaseFilesRequest) => release_files,
        PublishContract(PublishContractRequest) => publish_contract,
        PlanVerifyLane(PlanVerifyLaneRequest) => plan_verify_lane,
        ReviewSubmit(ReviewSubmitRequest) => review_submit,
        TriageFinding(TriageFindingRequest) => triage_finding,
        UpdateFinding(UpdateFindingRequest) => update_finding,
        MarkDone(MarkDoneRequest) => mark_done,
        LandLane(LandLaneRequest) => land_lane,
        RetryLanding(RetryLandingRequest) => retry_landing,
        CompactPlan(CompactPlanRequest) => compact_plan,
        LinkPr(LinkPrRequest) => link_pr,
        UnlinkPr(UnlinkPrRequest) => unlink_pr,
        WatchPr(WatchPrRequest) => watch_pr,
        GenerateGuide(GenerateGuideRequest) => generate_guide,
        Reply(ReplyRequest) => reply,
        ResolveThread(ResolveThreadRequest) => resolve_thread,
        ApprovePr(ApprovePrRequest) => approve_pr,
        WithdrawMerge(WithdrawMergeRequest) => withdraw_merge,
        RegisterHarness(RegisterHarnessRequest) => register_harness,
        DiscoverModels(DiscoverModelsRequest) => discover_models,
        ConnectAccount(ConnectAccountRequest) => connect_account,
        SetFallbackPolicy(SetFallbackPolicyRequest) => set_fallback_policy,
        Failback(FailbackRequest) => failback,
        UpdateRole(UpdateRoleRequest) => update_role,
        SetMcpServer(SetMcpServerRequest) => set_mcp_server,
        SetAgentRoute(SetAgentRouteRequest) => set_agent_route,
        BeginPairing(BeginPairingRequest) => begin_pairing,
        PairDevice(PairDeviceRequest) => pair_device,
        RevokeDevice(RevokeDeviceRequest) => revoke_device,
        LinkEnvironment(LinkEnvironmentRequest) => link_environment,
        UnlinkEnvironment(UnlinkEnvironmentRequest) => unlink_environment,
        DispatchBranch(DispatchBranchRequest) => dispatch_branch,
        HandoffMission(HandoffMissionRequest) => handoff_mission,
        PrepareTransfer(PrepareTransferRequest) => prepare_transfer,
        DeliverPeerMessage(DeliverPeerMessageRequest) => deliver_peer_message,
        AcquireLease(AcquireLeaseRequest) => acquire_lease,
        ReleaseLease(ReleaseLeaseRequest) => release_lease,
        CancelWait(CancelWaitRequest) => cancel_wait,
        ForceRelease(ForceReleaseRequest) => force_release,
        CreateThreadReadGrant(CreateThreadReadGrantRequest) => create_thread_read_grant,
        RevokeThreadReadGrant(RevokeThreadReadGrantRequest) => revoke_thread_read_grant,
        OpenWave(OpenWaveRequest) => open_wave,
        SealWave(SealWaveRequest) => seal_wave,
        NotifyWatcherParent(NotifyWatcherParentRequest) => notify_watcher_parent,
        UpdateScope(UpdateScopeRequest) => update_scope,
        AdoptAgent(AdoptAgentRequest) => adopt_agent,
        AttachDesign(AttachDesignRequest) => attach_design,
        ApproveDesign(ApproveDesignRequest) => approve_design,
        ReviseDesign(ReviseDesignRequest) => revise_design,
        WaiveDesignGate(WaiveDesignGateRequest) => waive_design_gate,
        SetModelApprovalPolicy(SetModelApprovalPolicyRequest) => set_model_approval_policy,
        ApproveModel(ApproveModelRequest) => approve_model,
        DenyModel(DenyModelRequest) => deny_model,
        AddAccountSource(AddAccountSourceRequest) => add_account_source,
        UpdateAccountSource(UpdateAccountSourceRequest) => update_account_source,
        RemoveAccountSource(RemoveAccountSourceRequest) => remove_account_source,
        ReorderAccountSources(ReorderAccountSourcesRequest) => reorder_account_sources,
        DeclareResource(DeclareResourceRequest) => declare_resource,
        BindTab(BindTabRequest) => bind_tab,
        UnbindTab(UnbindTabRequest) => unbind_tab,
        RevokeBridgeToken(RevokeBridgeTokenRequest) => revoke_bridge_token,
        CheckForUpdate(CheckForUpdateRequest) => check_for_update,
        StageUpdate(StageUpdateRequest) => stage_update,
        ApplyUpdate(ApplyUpdateRequest) => apply_update,
        CancelUpdate(CancelUpdateRequest) => cancel_update,
        SetUpdatePolicy(SetUpdatePolicyRequest) => set_update_policy,
        DocsUpsert(DocsUpsertRequest) => docs_upsert,
        DocsMarkVerified(DocsMarkVerifiedRequest) => docs_mark_verified,
        DocsRebuildIndex(DocsRebuildIndexRequest) => docs_rebuild_index,
        SetProjectRepo(SetProjectRepoRequest) => set_project_repo,
        SendWithAttachments(SendWithAttachmentsRequest) => send_with_attachments,
        RenameMission(RenameMissionRequest) => rename_mission,
        RegenerateMissionTitle(RegenerateMissionTitleRequest) => regenerate_mission_title,
        ClearContext(ClearContextRequest) => clear_context,
        RegisterPushToken(RegisterPushTokenRequest) => register_push_token,
        LaunchLocalAccountLogin(LaunchLocalAccountLoginRequest) => launch_local_account_login,
        UpsertScheduledTask(UpsertScheduledTaskRequest) => upsert_scheduled_task,
        DeleteScheduledTask(DeleteScheduledTaskRequest) => delete_scheduled_task,
        RunScheduledTaskNow(RunScheduledTaskNowRequest) => run_scheduled_task_now,
        UpsertProject(UpsertProjectRequest) => upsert_project,
        UpdateProject(UpdateProjectRequest) => update_project,
        ReconcileUpstream(ReconcileUpstreamRequest) => reconcile_upstream,
    }
    keyed {
        SetAccountStatus(SetAccountStatusRequest) => set_account_status,
    }
}

pub(crate) const MIN_SCHEDULED_TASK_INTERVAL_MS: u64 = 60_000;

#[doc(hidden)]
pub fn validate_scheduled_task_trigger(
    trigger: Option<&v1::ScheduledTaskTrigger>,
) -> Result<(), ClientError> {
    if let Some(v1::ScheduledTaskTrigger {
        kind: Some(v1::scheduled_task_trigger::Kind::Interval(interval)),
    }) = trigger
        && interval.every_ms < MIN_SCHEDULED_TASK_INTERVAL_MS
    {
        return Err(ClientError::InvalidArgument(format!(
            "interval trigger every_ms must be at least {MIN_SCHEDULED_TASK_INTERVAL_MS}"
        )));
    }
    Ok(())
}

pub(crate) fn require_nonempty(
    field: &'static str,
    value: impl Into<String>,
) -> Result<String, ClientError> {
    let value = value.into();
    if value.trim().is_empty() {
        return Err(ClientError::InvalidArgument(format!("{field} is required")));
    }
    Ok(value)
}

pub(crate) fn require_ref_id(
    field: &'static str,
    reference: v1::Ref,
) -> Result<v1::Ref, ClientError> {
    if reference.id.trim().is_empty() {
        return Err(ClientError::InvalidArgument(format!(
            "{field}.id is required"
        )));
    }
    Ok(reference)
}

pub(crate) fn require_ref_kind(
    field: &'static str,
    reference: v1::Ref,
    allowed: &[&str],
) -> Result<v1::Ref, ClientError> {
    let reference = require_ref_id(field, reference)?;
    if !allowed.contains(&reference.kind.as_str()) {
        return Err(ClientError::InvalidArgument(format!(
            "{field}.kind must be one of: {}",
            allowed.join(", ")
        )));
    }
    Ok(reference)
}

pub(crate) const IMPORT_SOURCE_PROVIDERS: [&str; 2] = ["claude", "codex"];

#[doc(hidden)]
pub fn validate_single_path_component(field: &'static str, value: &str) -> Result<(), ClientError> {
    if value.is_empty() || value.contains(['/', '\\', '\0']) {
        return Err(ClientError::InvalidArgument(format!(
            "{field} must be a single path component"
        )));
    }
    let mut components = std::path::Path::new(value).components();
    match (components.next(), components.next()) {
        (Some(std::path::Component::Normal(part)), None) if part == value => Ok(()),
        _ => Err(ClientError::InvalidArgument(format!(
            "{field} must be a single path component"
        ))),
    }
}

#[doc(hidden)]
pub fn validate_import_source_path(
    is_local: bool,
    harness_key: &str,
    raw: &str,
) -> Result<String, ClientError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ClientError::InvalidArgument(
            "import_source_path must not be empty or whitespace".into(),
        ));
    }
    if !is_local {
        return Err(ClientError::InvalidArgument(
            "import_source_path is only valid for Local account sources".into(),
        ));
    }
    if !IMPORT_SOURCE_PROVIDERS.contains(&harness_key) {
        return Err(ClientError::InvalidArgument(format!(
            "import_source_path is not supported for provider {harness_key:?}"
        )));
    }
    if trimmed.contains('\0') || trimmed.len() > akort_proto::MAX_ACCOUNT_HOME_PATH_BYTES {
        return Err(ClientError::InvalidArgument(
            "import_source_path must not contain NUL bytes or exceed 4096 bytes".into(),
        ));
    }
    let path = std::path::Path::new(trimmed);
    if !path.is_absolute() {
        return Err(ClientError::InvalidArgument(
            "import_source_path must be an absolute path".into(),
        ));
    }
    if path.components().any(|c| {
        matches!(
            c,
            std::path::Component::CurDir | std::path::Component::ParentDir
        )
    }) || trimmed.split(['/', '\\']).any(|s| matches!(s, "." | ".."))
    {
        return Err(ClientError::InvalidArgument(
            "import_source_path must not contain `.` or `..` components".into(),
        ));
    }
    Ok(trimmed.to_owned())
}

const MAX_DOCS_UPSERT_BODY_BYTES: usize = 64 * 1024;
const MAX_DOC_REL_PATH_BYTES: usize = 512;

/// Mirrors the daemon's `DocPath::parse`: a `.md` file path under `.akort/docs/` with no hidden or empty parts.
fn require_doc_rel_path(rel_path: &str) -> Result<(), ClientError> {
    let name = rel_path.rsplit('/').next().unwrap_or_default();
    let ok = rel_path.len() <= MAX_DOC_REL_PATH_BYTES
        && rel_path.split('/').all(|part| {
            !part.is_empty() && !part.starts_with('.') && !part.contains(['\0', '\\', ':'])
        })
        && name.len() > 3
        && name.ends_with(".md");
    if ok {
        Ok(())
    } else {
        Err(ClientError::InvalidArgument(
            "rel_path must be a relative .md path without empty, hidden, or invalid components"
                .into(),
        ))
    }
}

fn require_meta_entity_id(meta: &Option<v1::CommandMeta>) -> Result<(), ClientError> {
    let meta = meta
        .as_ref()
        .ok_or_else(|| ClientError::InvalidArgument("meta is required".into()))?;
    let target = meta
        .target
        .as_ref()
        .ok_or_else(|| ClientError::InvalidArgument("meta.target is required".into()))?;
    if target
        .entity_id
        .as_deref()
        .is_none_or(|id| id.trim().is_empty())
    {
        return Err(ClientError::InvalidArgument(
            "meta.target.entity_id is required".into(),
        ));
    }
    Ok(())
}

impl Command {
    pub fn update_scope(
        meta: Option<v1::CommandMeta>,
        expected_revision: u64,
        patch: v1::LeadScopePatch,
    ) -> Result<Self, ClientError> {
        if patch.clear_plan_node_id && patch.plan_node_id.is_some() {
            return Err(ClientError::InvalidArgument(
                "plan_node_id and clear_plan_node_id are mutually exclusive".into(),
            ));
        }
        if patch
            .plan_node_id
            .as_deref()
            .is_some_and(|id| id.trim().is_empty())
        {
            return Err(ClientError::InvalidArgument(
                "plan_node_id must not be empty".into(),
            ));
        }
        if patch.criteria.iter().any(|c| c.id.trim().is_empty()) {
            return Err(ClientError::InvalidArgument(
                "criterion id is required".into(),
            ));
        }
        Ok(Self::UpdateScope(v1::UpdateScopeRequest {
            meta,
            expected_revision,
            patch: Some(patch),
        }))
    }

    pub fn open_wave(
        meta: Option<v1::CommandMeta>,
        wave_id: impl Into<String>,
        parent_id: impl Into<String>,
        rule: Option<v1::WaveRule>,
        expected_count: Option<u64>,
        failure_policy: Option<v1::WaveFailurePolicy>,
    ) -> Result<Self, ClientError> {
        let parent_id = require_nonempty("parent_id", parent_id)?;
        if expected_count == Some(0) {
            return Err(ClientError::InvalidArgument(
                "expected_count must be at least 1".into(),
            ));
        }
        Ok(Self::OpenWave(v1::OpenWaveRequest {
            meta,
            wave_id: wave_id.into(),
            parent_id,
            rule: rule.map(|value| value as i32),
            expected_count,
            failure_policy: failure_policy.map(|value| value as i32),
        }))
    }

    pub fn seal_wave(
        meta: Option<v1::CommandMeta>,
        wave_id: impl Into<String>,
        expected_generation: u64,
    ) -> Result<Self, ClientError> {
        Ok(Self::SealWave(v1::SealWaveRequest {
            meta,
            wave_id: require_nonempty("wave_id", wave_id)?,
            expected_generation,
        }))
    }

    pub fn notify_watcher_parent(
        meta: Option<v1::CommandMeta>,
        watcher_id: impl Into<String>,
        watcher_generation: u64,
        trigger_key: impl Into<String>,
        notification_idempotency_key: impl Into<String>,
        result_ref: Option<v1::Ref>,
    ) -> Result<Self, ClientError> {
        Ok(Self::NotifyWatcherParent(v1::NotifyWatcherParentRequest {
            meta,
            watcher_id: require_nonempty("watcher_id", watcher_id)?,
            watcher_generation,
            trigger_key: require_nonempty("trigger_key", trigger_key)?,
            notification_idempotency_key: require_nonempty(
                "notification_idempotency_key",
                notification_idempotency_key,
            )?,
            result_ref: result_ref
                .map(|reference| require_ref_id("result_ref", reference))
                .transpose()?,
        }))
    }

    pub fn declare_resource(
        meta: Option<v1::CommandMeta>,
        resource_key: impl Into<String>,
        capacity: u32,
    ) -> Result<Self, ClientError> {
        if capacity == 0 {
            return Err(ClientError::InvalidArgument(
                "capacity must be at least 1".into(),
            ));
        }
        Ok(Self::DeclareResource(v1::DeclareResourceRequest {
            meta,
            resource_key: require_nonempty("resource_key", resource_key)?,
            capacity,
        }))
    }

    pub fn add_account_source(
        meta: Option<v1::CommandMeta>,
        source: v1::AccountSource,
    ) -> Result<Self, ClientError> {
        akort_proto::validate_account_source(&source)?;
        Self::add_account_source_with_import(meta, source, None)
    }

    pub fn add_account_source_with_import(
        meta: Option<v1::CommandMeta>,
        mut source: v1::AccountSource,
        import_source_path: Option<String>,
    ) -> Result<Self, ClientError> {
        let is_local = source.kind == Some(v1::AccountSourceKind::Local as i32);
        if is_local && source.home_path.as_deref().is_none_or(str::is_empty) {
            validate_single_path_component("harness_key", &source.harness_key)?;
            if let Some(id) = source
                .r#ref
                .as_ref()
                .map(|r| r.id.as_str())
                .filter(|id| !id.is_empty())
            {
                validate_single_path_component("account_id", id)?;
            }
            source.home_path = None;
            let mut probe = source.clone();
            probe.home_path = Some(if cfg!(windows) {
                r"C:\akort-server-derived".to_owned()
            } else {
                "/akort-server-derived".to_owned()
            });
            akort_proto::validate_account_source(&probe)?;
        } else {
            akort_proto::validate_account_source(&source)?;
        }
        let import_source_path = import_source_path
            .map(|raw| validate_import_source_path(is_local, &source.harness_key, &raw))
            .transpose()?;
        Ok(Self::AddAccountSource(v1::AddAccountSourceRequest {
            meta,
            source: Some(source),
            import_source_path,
        }))
    }

    pub fn update_account_source(
        meta: Option<v1::CommandMeta>,
        source: v1::AccountSource,
    ) -> Result<Self, ClientError> {
        akort_proto::validate_account_source(&source)?;
        Ok(Self::UpdateAccountSource(v1::UpdateAccountSourceRequest {
            meta,
            source: Some(source),
        }))
    }

    pub fn remove_account_source(
        meta: Option<v1::CommandMeta>,
        source_id: impl Into<String>,
    ) -> Result<Self, ClientError> {
        Ok(Self::RemoveAccountSource(v1::RemoveAccountSourceRequest {
            meta,
            source_id: require_nonempty("source_id", source_id)?,
        }))
    }

    pub fn reorder_account_sources(
        meta: Option<v1::CommandMeta>,
        harness_key: impl Into<String>,
        source_ids: Vec<String>,
    ) -> Result<Self, ClientError> {
        let harness_key = require_nonempty("harness_key", harness_key)?;
        if source_ids.is_empty() {
            return Err(ClientError::InvalidArgument(
                "source_ids must not be empty".into(),
            ));
        }
        let mut seen = std::collections::HashSet::with_capacity(source_ids.len());
        for id in &source_ids {
            if id.trim().is_empty() {
                return Err(ClientError::InvalidArgument(
                    "source_ids must not contain an empty id".into(),
                ));
            }
            if !seen.insert(id.as_str()) {
                return Err(ClientError::InvalidArgument(format!(
                    "source_ids names {id} twice"
                )));
            }
        }
        Ok(Self::ReorderAccountSources(
            v1::ReorderAccountSourcesRequest {
                meta,
                harness_key,
                source_ids,
            },
        ))
    }

    pub fn set_model_approval_policy(
        meta: Option<v1::CommandMeta>,
        policy: v1::ModelApprovalPolicy,
    ) -> Result<Self, ClientError> {
        akort_proto::validate_model_approval_policy(&policy)?;
        Ok(Self::SetModelApprovalPolicy(
            v1::SetModelApprovalPolicyRequest {
                meta,
                policy: Some(policy),
            },
        ))
    }

    pub fn approve_model(
        meta: Option<v1::CommandMeta>,
        request_id: impl Into<String>,
        binding: v1::ModelApprovalBinding,
    ) -> Result<Self, ClientError> {
        let request = v1::ApproveModelRequest {
            meta,
            request_id: request_id.into(),
            binding: Some(binding),
        };
        akort_proto::validate_approve_model(&request)?;
        Ok(Self::ApproveModel(request))
    }

    pub fn deny_model(
        meta: Option<v1::CommandMeta>,
        request_id: impl Into<String>,
    ) -> Result<Self, ClientError> {
        Ok(Self::DenyModel(v1::DenyModelRequest {
            meta,
            request_id: require_nonempty("request_id", request_id)?,
        }))
    }

    pub fn answer_browser_origin_approval(
        meta: Option<v1::CommandMeta>,
        request_id: impl Into<String>,
        decision: v1::ApprovalDecision,
    ) -> Result<Self, ClientError> {
        Ok(Self::AnswerRequest(v1::AnswerRequestRequest {
            meta,
            request_id: require_nonempty("request_id", request_id)?,
            answer: Some(v1::RequestAnswer {
                answer: Some(v1::request_answer::Answer::Approval(decision as i32)),
            }),
        }))
    }

    pub fn create_thread_read_grant(
        meta: Option<v1::CommandMeta>,
        thread_id: impl Into<String>,
        grantee_id: impl Into<String>,
        grantee_kind: v1::ThreadReadGranteeKind,
    ) -> Result<Self, ClientError> {
        let request = v1::CreateThreadReadGrantRequest {
            meta,
            thread_id: thread_id.into(),
            grantee_id: grantee_id.into(),
            grantee_kind: Some(grantee_kind as i32),
        };
        akort_proto::validate_create_thread_read_grant(&request)?;
        Ok(Self::CreateThreadReadGrant(request))
    }

    pub fn revoke_thread_read_grant(
        meta: Option<v1::CommandMeta>,
        grant_id: impl Into<String>,
    ) -> Result<Self, ClientError> {
        Ok(Self::RevokeThreadReadGrant(
            v1::RevokeThreadReadGrantRequest {
                meta,
                grant_id: require_nonempty("grant_id", grant_id)?,
            },
        ))
    }

    pub fn adopt_agent(
        meta: Option<v1::CommandMeta>,
        agent_id: impl Into<String>,
    ) -> Result<Self, ClientError> {
        Ok(Self::AdoptAgent(v1::AdoptAgentRequest {
            meta,
            agent_id: require_nonempty("agent_id", agent_id)?,
        }))
    }

    pub fn mark_done_with_attestation(
        meta: Option<v1::CommandMeta>,
        attestation: v1::LaneAttestation,
    ) -> Result<Self, ClientError> {
        akort_proto::validate_lane_attestation(&attestation)?;
        Ok(Self::MarkDone(v1::MarkDoneRequest {
            meta,
            attestation: Some(attestation),
        }))
    }

    pub fn attach_design_path(
        meta: Option<v1::CommandMeta>,
        path: impl Into<String>,
        content_digest: impl Into<String>,
    ) -> Result<Self, ClientError> {
        let request = v1::AttachDesignRequest {
            meta,
            source: Some(v1::attach_design_request::Source::Path(path.into())),
            content_digest: content_digest.into(),
        };
        akort_proto::validate_attach_design(&request)?;
        Ok(Self::AttachDesign(request))
    }

    pub fn attach_design_external(
        meta: Option<v1::CommandMeta>,
        external_ref: impl Into<String>,
        content_digest: impl Into<String>,
    ) -> Result<Self, ClientError> {
        let request = v1::AttachDesignRequest {
            meta,
            source: Some(v1::attach_design_request::Source::ExternalRef(
                external_ref.into(),
            )),
            content_digest: content_digest.into(),
        };
        akort_proto::validate_attach_design(&request)?;
        Ok(Self::AttachDesign(request))
    }

    pub fn approve_design(
        meta: Option<v1::CommandMeta>,
        artifact_revision: u64,
        content_digest: impl Into<String>,
    ) -> Result<Self, ClientError> {
        let request = v1::ApproveDesignRequest {
            meta,
            artifact_revision,
            content_digest: content_digest.into(),
        };
        akort_proto::validate_approve_design(&request)?;
        Ok(Self::ApproveDesign(request))
    }

    pub fn revise_design(
        meta: Option<v1::CommandMeta>,
        artifact_revision: u64,
        feedback: impl Into<String>,
    ) -> Result<Self, ClientError> {
        let request = v1::ReviseDesignRequest {
            meta,
            artifact_revision,
            feedback: feedback.into(),
        };
        akort_proto::validate_revise_design(&request)?;
        Ok(Self::ReviseDesign(request))
    }

    pub fn waive_design_gate(
        meta: Option<v1::CommandMeta>,
        reason: impl Into<String>,
    ) -> Result<Self, ClientError> {
        let request = v1::WaiveDesignGateRequest {
            meta,
            reason: reason.into(),
        };
        akort_proto::validate_waive_design_gate(&request)?;
        Ok(Self::WaiveDesignGate(request))
    }

    pub fn bind_tab(
        meta: Option<v1::CommandMeta>,
        binding: v1::BrowserTabBinding,
    ) -> Result<Self, ClientError> {
        let request = v1::BindTabRequest {
            meta,
            binding: Some(binding),
        };
        akort_proto::validate_bind_tab(&request)?;
        Ok(Self::BindTab(request))
    }

    pub fn unbind_tab(
        meta: Option<v1::CommandMeta>,
        binding_id: impl Into<String>,
    ) -> Result<Self, ClientError> {
        Ok(Self::UnbindTab(v1::UnbindTabRequest {
            meta,
            binding_id: require_nonempty("binding_id", binding_id)?,
        }))
    }

    pub fn revoke_bridge_token(
        meta: Option<v1::CommandMeta>,
        token_id: impl Into<String>,
    ) -> Result<Self, ClientError> {
        Ok(Self::RevokeBridgeToken(v1::RevokeBridgeTokenRequest {
            meta,
            token_id: require_nonempty("token_id", token_id)?,
        }))
    }

    pub fn check_for_update(
        meta: Option<v1::CommandMeta>,
        manifest_url: Option<String>,
    ) -> Result<Self, ClientError> {
        if let Some(url) = manifest_url.as_deref() {
            if url.is_empty() {
                return Err(ClientError::InvalidArgument(
                    "manifest_url must not be empty".into(),
                ));
            }
            if url.len() > akort_proto::MAX_ACCOUNT_BASE_URL_BYTES {
                return Err(ClientError::InvalidArgument(format!(
                    "manifest_url longer than {} bytes",
                    akort_proto::MAX_ACCOUNT_BASE_URL_BYTES
                )));
            }
        }
        Ok(Self::CheckForUpdate(v1::CheckForUpdateRequest {
            meta,
            manifest_url,
        }))
    }

    pub fn stage_update(
        meta: Option<v1::CommandMeta>,
        version: impl Into<String>,
    ) -> Result<Self, ClientError> {
        Ok(Self::StageUpdate(v1::StageUpdateRequest {
            meta,
            version: require_nonempty("version", version)?,
        }))
    }

    pub fn apply_update(
        meta: Option<v1::CommandMeta>,
        version: impl Into<String>,
        apply_target: Option<v1::UpdateApplyTarget>,
        drain_mode: Option<v1::UpdateDrainMode>,
        grace_secs: Option<u32>,
    ) -> Result<Self, ClientError> {
        Ok(Self::ApplyUpdate(v1::ApplyUpdateRequest {
            meta,
            version: require_nonempty("version", version)?,
            apply_target: apply_target.map(|value| value as i32),
            drain_mode: drain_mode.map(|value| value as i32),
            grace_secs,
        }))
    }

    pub fn cancel_update(meta: Option<v1::CommandMeta>, version: Option<String>) -> Self {
        Self::CancelUpdate(v1::CancelUpdateRequest { meta, version })
    }

    pub fn set_update_policy(meta: Option<v1::CommandMeta>, policy: v1::UpdatePolicy) -> Self {
        Self::SetUpdatePolicy(v1::SetUpdatePolicyRequest {
            meta,
            policy: Some(policy),
        })
    }

    pub fn create_project(
        meta: Option<v1::CommandMeta>,
        workspace_ref: v1::Ref,
    ) -> Result<Self, ClientError> {
        Ok(Self::CreateProject(v1::CreateProjectRequest {
            meta,
            workspace_ref: Some(require_ref_id("workspace_ref", workspace_ref)?),
        }))
    }

    pub fn preview_import(
        meta: Option<v1::CommandMeta>,
        source_ref: v1::Ref,
    ) -> Result<Self, ClientError> {
        Ok(Self::PreviewImport(v1::PreviewImportRequest {
            meta,
            source_ref: Some(require_ref_id("source_ref", source_ref)?),
        }))
    }

    pub fn stage_import(
        meta: Option<v1::CommandMeta>,
        manifest_ref: v1::Ref,
        duplicate_policy: v1::DuplicatePolicy,
    ) -> Result<Self, ClientError> {
        Self::stage_import_selected(meta, manifest_ref, duplicate_policy, Vec::new())
    }

    pub fn stage_import_selected(
        meta: Option<v1::CommandMeta>,
        manifest_ref: v1::Ref,
        duplicate_policy: v1::DuplicatePolicy,
        selected_item_ids: Vec<String>,
    ) -> Result<Self, ClientError> {
        Ok(Self::StageImport(v1::StageImportRequest {
            meta,
            manifest_ref: Some(require_ref_kind(
                "manifest_ref",
                manifest_ref,
                &["imports"],
            )?),
            duplicate_policy: Some(duplicate_policy as i32),
            selected_item_ids,
        }))
    }

    pub fn commit_import(
        meta: Option<v1::CommandMeta>,
        manifest_ref: v1::Ref,
    ) -> Result<Self, ClientError> {
        Ok(Self::CommitImport(v1::CommitImportRequest {
            meta,
            manifest_ref: Some(require_ref_kind(
                "manifest_ref",
                manifest_ref,
                &["imports"],
            )?),
        }))
    }

    pub fn cancel_import(
        meta: Option<v1::CommandMeta>,
        manifest_ref: v1::Ref,
    ) -> Result<Self, ClientError> {
        Ok(Self::CancelImport(v1::CancelImportRequest {
            meta,
            manifest_ref: Some(require_ref_kind(
                "manifest_ref",
                manifest_ref,
                &["imports"],
            )?),
        }))
    }

    pub fn remove_import(
        meta: Option<v1::CommandMeta>,
        copy_ref: v1::Ref,
    ) -> Result<Self, ClientError> {
        Ok(Self::RemoveImport(v1::RemoveImportRequest {
            meta,
            copy_ref: Some(require_ref_kind(
                "copy_ref",
                copy_ref,
                &["projects", "threads", "missions", "mcp_servers", "imports"],
            )?),
        }))
    }

    pub fn unlink_pr(meta: Option<v1::CommandMeta>) -> Result<Self, ClientError> {
        require_meta_entity_id(&meta)?;
        Ok(Self::UnlinkPr(v1::UnlinkPrRequest { meta }))
    }

    pub fn withdraw_merge(
        meta: Option<v1::CommandMeta>,
        head_sha: impl Into<String>,
    ) -> Result<Self, ClientError> {
        require_meta_entity_id(&meta)?;
        Ok(Self::WithdrawMerge(v1::WithdrawMergeRequest {
            meta,
            head_sha: require_nonempty("head_sha", head_sha)?,
        }))
    }

    pub fn generate_guide(
        meta: Option<v1::CommandMeta>,
        head_sha: impl Into<String>,
    ) -> Result<Self, ClientError> {
        let head_sha = require_nonempty("head_sha", head_sha)?;
        akort_proto::validate_git_sha("head_sha", &head_sha)?;
        Ok(Self::GenerateGuide(v1::GenerateGuideRequest {
            meta,
            head_sha,
        }))
    }

    pub fn docs_upsert(
        meta: Option<v1::CommandMeta>,
        rel_path: impl Into<String>,
        body: Vec<u8>,
        expected_revision: u64,
    ) -> Result<Self, ClientError> {
        let rel_path = require_nonempty("rel_path", rel_path)?;
        require_doc_rel_path(&rel_path)?;
        if body.len() > MAX_DOCS_UPSERT_BODY_BYTES {
            return Err(ClientError::InvalidArgument(format!(
                "body is {} bytes; max {MAX_DOCS_UPSERT_BODY_BYTES}",
                body.len()
            )));
        }
        Ok(Self::DocsUpsert(v1::DocsUpsertRequest {
            meta,
            rel_path,
            body,
            expected_revision,
        }))
    }

    pub fn docs_mark_verified(
        meta: Option<v1::CommandMeta>,
        doc_id: impl Into<String>,
        commit: impl Into<String>,
    ) -> Result<Self, ClientError> {
        let doc_id = require_nonempty("doc_id", doc_id)?;
        let valid_id = doc_id.len() <= 128
            && doc_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
        if !valid_id {
            return Err(ClientError::InvalidArgument(
                "doc_id must be 1..=128 bytes of [A-Za-z0-9._-]".into(),
            ));
        }
        let commit = commit.into();
        if !(4..=64).contains(&commit.len()) || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ClientError::InvalidArgument(
                "commit must be 4..=64 hex characters".into(),
            ));
        }
        Ok(Self::DocsMarkVerified(v1::DocsMarkVerifiedRequest {
            meta,
            doc_id,
            commit,
        }))
    }

    pub fn docs_rebuild_index(meta: Option<v1::CommandMeta>) -> Self {
        Self::DocsRebuildIndex(v1::DocsRebuildIndexRequest { meta })
    }

    pub fn set_project_repo(
        meta: Option<v1::CommandMeta>,
        project_id: impl Into<String>,
        repo_root: impl Into<String>,
    ) -> Result<Self, ClientError> {
        Ok(Self::SetProjectRepo(v1::SetProjectRepoRequest {
            meta,
            project_id: require_nonempty("project_id", project_id)?,
            repo_root: require_nonempty("repo_root", repo_root)?,
        }))
    }

    pub fn send(meta: Option<v1::CommandMeta>, message_ref: v1::Ref) -> Result<Self, ClientError> {
        Self::send_with_options(meta, message_ref, Vec::new(), None, false)
    }

    pub fn send_with_options(
        meta: Option<v1::CommandMeta>,
        message_ref: v1::Ref,
        citations: Vec<v1::MessageCitation>,
        delivery_mode: Option<v1::SendDeliveryMode>,
        fresh_context: bool,
    ) -> Result<Self, ClientError> {
        let message_ref = require_ref_id("message_ref", message_ref)?;
        let request = v1::SendRequest {
            meta,
            message_ref: Some(message_ref),
            citations,
            delivery_mode: delivery_mode.map(|mode| mode as i32),
            fresh_context,
            expected_turn_id: None,
        };
        akort_proto::validate_send_request(&request)?;
        Ok(Self::Send(request))
    }

    /// Makes a Steer or Restart apply only while `turn_id` is still the agent's current turn.
    pub fn expecting_turn(mut self, turn_id: String) -> Result<Self, ClientError> {
        let send = match &mut self {
            Self::Send(send) => Some(send),
            Self::SendWithAttachments(request) => request.send.as_mut(),
            _ => None,
        };
        let send = send
            .ok_or_else(|| ClientError::InvalidArgument("only a send can expect a turn".into()))?;
        send.expected_turn_id = Some(turn_id);
        akort_proto::validate_send_request(send)?;
        Ok(self)
    }

    pub fn upsert_project(
        meta: Option<v1::CommandMeta>,
        name: impl Into<String>,
        workspace_ref: Option<v1::Ref>,
        settings: v1::ProjectSettings,
    ) -> Result<Self, ClientError> {
        let name = require_nonempty("name", name)?;
        if name.chars().any(char::is_control) {
            return Err(ClientError::InvalidArgument(
                "name must not contain control characters".into(),
            ));
        }
        let workspace_ref = workspace_ref
            .map(|r| require_ref_id("workspace_ref", r))
            .transpose()?;
        akort_proto::validate_project_settings(&settings)?;
        Ok(Self::UpsertProject(v1::UpsertProjectRequest {
            meta,
            name,
            workspace_ref,
            settings: Some(settings),
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_project(
        meta: Option<v1::CommandMeta>,
        name: Option<String>,
        archived: Option<bool>,
        set_icon: bool,
        icon: Option<v1::ProjectIcon>,
        favicon_path: Option<String>,
        set_tracked_folders: bool,
        tracked_folders: Vec<v1::TrackedFolder>,
    ) -> Result<Self, ClientError> {
        if let Some(ref name) = name {
            require_nonempty("name", name)?;
            if name.chars().any(char::is_control) {
                return Err(ClientError::InvalidArgument(
                    "name must not contain control characters".into(),
                ));
            }
        }
        if !set_icon && icon.is_some() {
            return Err(ClientError::InvalidArgument(
                "icon requires set_icon = true".into(),
            ));
        }
        if let Some(ref icon) = icon {
            akort_proto::validate_project_icon(icon)?;
        }
        if let Some(ref favicon_path) = favicon_path {
            akort_proto::validate_favicon_path(favicon_path)?;
        }
        if !set_tracked_folders && !tracked_folders.is_empty() {
            return Err(ClientError::InvalidArgument(
                "tracked_folders requires set_tracked_folders = true".into(),
            ));
        }
        if set_tracked_folders {
            akort_proto::validate_tracked_folders(&tracked_folders)?;
        }
        Ok(Self::UpdateProject(v1::UpdateProjectRequest {
            meta,
            name,
            archived,
            set_icon,
            icon,
            favicon_path,
            set_tracked_folders,
            tracked_folders,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_mission(
        meta: Option<v1::CommandMeta>,
        goal: impl Into<String>,
        stages_ref: Option<v1::Ref>,
        runtime_mode: v1::RuntimeMode,
        interaction_mode: v1::InteractionMode,
        worktree_policy: v1::WorktreePolicy,
        title: Option<String>,
        initial_route: Option<v1::RouteTarget>,
    ) -> Result<Self, ClientError> {
        Self::create_mission_with_folders(
            meta,
            goal,
            stages_ref,
            runtime_mode,
            interaction_mode,
            worktree_policy,
            title,
            initial_route,
            Vec::new(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_mission_with_folders(
        meta: Option<v1::CommandMeta>,
        goal: impl Into<String>,
        stages_ref: Option<v1::Ref>,
        runtime_mode: v1::RuntimeMode,
        interaction_mode: v1::InteractionMode,
        worktree_policy: v1::WorktreePolicy,
        title: Option<String>,
        initial_route: Option<v1::RouteTarget>,
        target_folders: Vec<String>,
    ) -> Result<Self, ClientError> {
        akort_proto::validate_target_folders(&target_folders)?;
        Ok(Self::CreateMission(v1::CreateMissionRequest {
            meta,
            goal: goal.into(),
            stages_ref,
            runtime_mode: Some(runtime_mode as i32),
            interaction_mode: Some(interaction_mode as i32),
            worktree_policy: Some(worktree_policy as i32),
            title,
            initial_route,
            target_folders,
        }))
    }

    /// The inner `SendRequest` carries no meta: the daemon sends with the outer meta, and an inner target
    /// that `bind` has not also filled in would make the daemon refuse the request.
    pub fn send_with_attachments(
        meta: Option<v1::CommandMeta>,
        message_ref: v1::Ref,
        attachment_refs: Vec<v1::Ref>,
    ) -> Result<Self, ClientError> {
        Self::send_with_attachments_and_options(
            meta,
            message_ref,
            attachment_refs,
            Vec::new(),
            None,
            false,
        )
    }

    pub fn send_with_attachments_and_options(
        meta: Option<v1::CommandMeta>,
        message_ref: v1::Ref,
        attachment_refs: Vec<v1::Ref>,
        citations: Vec<v1::MessageCitation>,
        delivery_mode: Option<v1::SendDeliveryMode>,
        fresh_context: bool,
    ) -> Result<Self, ClientError> {
        let message_ref = require_ref_id("message_ref", message_ref)?;
        if attachment_refs.len() > akort_proto::MAX_ATTACHMENTS_PER_ITEM {
            return Err(ClientError::InvalidArgument(format!(
                "attachment_refs has {} entries; maximum is {}",
                attachment_refs.len(),
                akort_proto::MAX_ATTACHMENTS_PER_ITEM
            )));
        }
        let mut seen = std::collections::HashSet::with_capacity(attachment_refs.len());
        for reference in &attachment_refs {
            require_ref_kind("attachment_refs", reference.clone(), &["artifacts"])?;
            if !seen.insert(reference.id.as_str()) {
                return Err(ClientError::InvalidArgument(format!(
                    "attachment_refs names {} twice",
                    reference.id
                )));
            }
        }
        let send = v1::SendRequest {
            meta: None,
            message_ref: Some(message_ref),
            citations,
            delivery_mode: delivery_mode.map(|mode| mode as i32),
            fresh_context,
            expected_turn_id: None,
        };
        akort_proto::validate_send_request(&send)?;
        Ok(Self::SendWithAttachments(v1::SendWithAttachmentsRequest {
            meta,
            send: Some(send),
            attachment_refs,
        }))
    }

    pub fn rename_mission(
        meta: Option<v1::CommandMeta>,
        title: impl Into<String>,
    ) -> Result<Self, ClientError> {
        let request = v1::RenameMissionRequest {
            meta,
            title: title.into(),
        };
        akort_proto::validate_rename_mission_request(&request)?;
        Ok(Self::RenameMission(request))
    }

    pub fn regenerate_mission_title(meta: Option<v1::CommandMeta>) -> Result<Self, ClientError> {
        let request = v1::RegenerateMissionTitleRequest { meta };
        akort_proto::validate_regenerate_mission_title_request(&request)?;
        Ok(Self::RegenerateMissionTitle(request))
    }

    pub fn clear_context(meta: Option<v1::CommandMeta>) -> Result<Self, ClientError> {
        let request = v1::ClearContextRequest { meta };
        akort_proto::validate_clear_context_request(&request)?;
        Ok(Self::ClearContext(request))
    }

    pub fn register_push_token(
        meta: Option<v1::CommandMeta>,
        device_id: impl Into<String>,
        platform: impl Into<String>,
        token: impl Into<String>,
        endpoint: Option<String>,
        topic: Option<String>,
        unregister: bool,
    ) -> Result<Self, ClientError> {
        let device_id = require_nonempty("device_id", device_id)?;
        let platform = platform.into();
        let token = token.into();
        if !(platform.is_empty() && unregister) && !matches!(platform.as_str(), "ios" | "android") {
            return Err(ClientError::InvalidArgument(
                "platform must be \"ios\" or \"android\"".into(),
            ));
        }
        if !unregister && token.is_empty() {
            return Err(ClientError::InvalidArgument("token is required".into()));
        }
        Ok(Self::RegisterPushToken(v1::RegisterPushTokenRequest {
            meta,
            device_id,
            platform,
            token,
            endpoint,
            topic,
            unregister,
        }))
    }

    pub fn launch_local_account_login(
        meta: Option<v1::CommandMeta>,
        source_id: impl Into<String>,
        provider_key: impl Into<String>,
        login_profile: Option<String>,
        callback_uri: Option<String>,
    ) -> Result<Self, ClientError> {
        let source_id = source_id.into();
        let provider_key = provider_key.into();
        if source_id.is_empty() && provider_key.is_empty() {
            return Err(ClientError::InvalidArgument(
                "source_id or provider_key is required".into(),
            ));
        }
        if !provider_key.is_empty()
            && !akort_proto::ACCOUNT_PROVIDERS.contains(&provider_key.as_str())
        {
            return Err(ClientError::InvalidArgument(format!(
                "provider_key must be one of: {}",
                akort_proto::ACCOUNT_PROVIDERS.join(", ")
            )));
        }
        Ok(Self::LaunchLocalAccountLogin(
            v1::LaunchLocalAccountLoginRequest {
                meta,
                source_id,
                provider_key,
                login_profile,
                callback_uri,
                account_name: None,
            },
        ))
    }

    /// Signs in a new account called `account_name`; the host adds it once the provider's login succeeds.
    pub fn launch_named_account_login(
        meta: Option<v1::CommandMeta>,
        provider_key: impl Into<String>,
        account_name: impl Into<String>,
    ) -> Result<Self, ClientError> {
        let account_name = account_name.into();
        let mut command = Self::launch_local_account_login(meta, "", provider_key, None, None)?;
        if let Self::LaunchLocalAccountLogin(request) = &mut command {
            named_account(&request.provider_key, &account_name)
                .map_err(|reason| ClientError::InvalidArgument(reason.into()))?;
            request.account_name = Some(account_name);
        }
        Ok(command)
    }

    pub fn upsert_scheduled_task(
        mut request: v1::UpsertScheduledTaskRequest,
        meta: Option<v1::CommandMeta>,
    ) -> Result<Self, ClientError> {
        if request.meta.is_none() {
            request.meta = meta;
        }
        if let Some(id) = request.scheduled_task_id.as_deref()
            && id.trim().is_empty()
        {
            return Err(ClientError::InvalidArgument(
                "scheduled_task_id must not be empty".into(),
            ));
        }
        if let Some(title) = request.title.as_deref()
            && title.trim().is_empty()
        {
            return Err(ClientError::InvalidArgument(
                "title must not be empty".into(),
            ));
        }
        if let Some(prompt) = request.prompt.as_deref()
            && prompt.trim().is_empty()
        {
            return Err(ClientError::InvalidArgument(
                "prompt must not be empty".into(),
            ));
        }
        validate_scheduled_task_trigger(request.trigger.as_ref())?;
        Ok(Self::UpsertScheduledTask(request))
    }

    pub fn delete_scheduled_task(
        meta: Option<v1::CommandMeta>,
        scheduled_task_id: impl Into<String>,
    ) -> Result<Self, ClientError> {
        Ok(Self::DeleteScheduledTask(v1::DeleteScheduledTaskRequest {
            meta,
            scheduled_task_id: require_nonempty("scheduled_task_id", scheduled_task_id)?,
        }))
    }

    pub fn run_scheduled_task_now(
        meta: Option<v1::CommandMeta>,
        scheduled_task_id: impl Into<String>,
    ) -> Result<Self, ClientError> {
        Ok(Self::RunScheduledTaskNow(v1::RunScheduledTaskNowRequest {
            meta,
            scheduled_task_id: require_nonempty("scheduled_task_id", scheduled_task_id)?,
        }))
    }

    /// The request identity: `meta.client_request_id`, or `idempotency_key` for keyed envelopes.
    pub fn client_request_id(&self) -> &str {
        match self {
            Self::SetAccountStatus(request) => &request.idempotency_key,
            other => other
                .meta()
                .map_or("", |meta| meta.client_request_id.as_str()),
        }
    }

    /// Allocates a UUIDv7 identity when absent and binds environment and device.
    pub fn bind(&mut self, environment_id: &str, device_id: &str) -> String {
        if let Some(key) = self.key_mut() {
            if key.is_empty() {
                *key = akort_proto::new_request_id();
            }
            return key.clone();
        }
        let meta = self
            .meta_mut()
            .expect("envelope commands carry CommandMeta");
        if meta.client_request_id.is_empty() {
            meta.client_request_id = akort_proto::new_request_id();
        }
        if meta.device_id.is_empty() {
            meta.device_id = device_id.to_owned();
        }
        let target = meta.target.get_or_insert_with(Default::default);
        if target.environment_id.is_empty() {
            target.environment_id = environment_id.to_owned();
        }
        meta.client_request_id.clone()
    }

    /// Whether explicit receipt absence permits resending the identical intent under the same ID.
    pub fn resend_eligible(&self) -> bool {
        matches!(
            self,
            Self::StageBatch(_)
                | Self::Queue(_)
                | Self::EditQueue(_)
                | Self::UpdateTodo(_)
                | Self::TriageFinding(_)
                | Self::UpdateFinding(_)
                | Self::Reply(_)
                | Self::ResolveThread(_)
                | Self::WatchPr(_)
                | Self::ArchiveMission(_)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta() -> Option<v1::CommandMeta> {
        Some(v1::CommandMeta {
            expected_revision: 3,
            ..Default::default()
        })
    }

    fn entity_meta(entity_id: &str) -> Option<v1::CommandMeta> {
        Some(v1::CommandMeta {
            expected_revision: 3,
            target: Some(v1::Target {
                environment_id: "env-1".into(),
                entity_id: Some(entity_id.into()),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    fn digest() -> String {
        "a".repeat(64)
    }

    fn git_sha() -> String {
        "b".repeat(40)
    }

    fn assert_round_trip(command: Command) {
        let method = command.method();
        let path = command.grpc_path();
        assert!(path.starts_with("/akort.v1."), "{method} -> {path}");
        let encoded = command.encode();
        let decoded = Command::decode(method, &encoded).expect("decode");
        assert_eq!(decoded, command);
        assert_eq!(decoded.method(), method);
        assert_eq!(decoded.grpc_path(), path);
        let mut bound = command.clone();
        let id = bound.bind("env-1", "dev-1");
        assert!(!id.is_empty());
        let bound_meta = bound.meta().expect("envelope command meta");
        assert_eq!(bound_meta.client_request_id, id);
        assert_eq!(bound_meta.device_id, "dev-1");
        assert_eq!(
            bound_meta
                .target
                .as_ref()
                .map(|t| t.environment_id.as_str()),
            Some("env-1")
        );
        assert_eq!(Command::decode(method, &bound.encode()).unwrap(), bound);
    }

    fn valid_account_source() -> v1::AccountSource {
        v1::AccountSource {
            kind: Some(v1::AccountSourceKind::Custom as i32),
            refresh_owner: Some(v1::AccountRefreshOwner::None as i32),
            harness_key: "claude".into(),
            upstream_identity: "acct-1".into(),
            base_url: Some("https://api.example.com".into()),
            generation: 1,
            ..Default::default()
        }
    }

    fn valid_policy() -> v1::ModelApprovalPolicy {
        v1::ModelApprovalPolicy {
            role_key: "probe".into(),
            model_key: "model".into(),
            require_owner_approval: true,
            min_remaining_quota_pct: Some(50),
            policy_revision: 1,
        }
    }

    fn valid_binding() -> v1::ModelApprovalBinding {
        v1::ModelApprovalBinding {
            route_spec: "route".into(),
            selected_model: "model".into(),
            reasoning_effort: "high".into(),
            account_id: "acct-1".into(),
            account_generation: 1,
            policy_revision: 1,
            role_key: "probe".into(),
        }
    }

    fn valid_tab_binding() -> v1::BrowserTabBinding {
        v1::BrowserTabBinding {
            origin: "https://example.test".into(),
            attachment: Some(v1::BrowserTabAttachment::AkortTabGroup as i32),
            external_origin_approval: Some(v1::ExternalOriginApproval::NotRequired as i32),
            ..Default::default()
        }
    }

    fn valid_attestation() -> v1::LaneAttestation {
        v1::LaneAttestation {
            head_sha: git_sha(),
            ..Default::default()
        }
    }

    fn workspace_ref() -> v1::Ref {
        v1::Ref {
            kind: "workspace".into(),
            id: "workspace-1".into(),
            ..Default::default()
        }
    }

    fn import_ref() -> v1::Ref {
        v1::Ref {
            kind: "imports".into(),
            id: "import-1".into(),
            ..Default::default()
        }
    }

    fn copy_ref(kind: &str) -> v1::Ref {
        v1::Ref {
            kind: kind.into(),
            id: "copy-1".into(),
            ..Default::default()
        }
    }

    #[test]
    fn every_receipt_rpc_has_a_command_variant_and_path() {
        let mut receipts = 0;
        macro_rules! check {
            ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
                $($(
                    if stringify!($resp) == "Receipt" {
                        let command = Command::decode(stringify!($method), &[])
                            .unwrap_or_else(|| panic!("missing Command for {}", stringify!($method)));
                        assert_eq!(command.method(), stringify!($method));
                        let path = command.grpc_path();
                        assert!(path.starts_with("/akort.v1."), "unexpected path {path} for {}", stringify!($method));
                        assert_eq!(
                            crate::client::grpc_path(stringify!($method)).as_deref(),
                            Some(path.as_str())
                        );
                        receipts += 1;
                    }
                )*)*
            };
        }
        crate::client::for_each_unary_rpc!(check);
        assert_eq!(receipts, 100);
    }

    #[test]
    fn wave4_commands_round_trip_and_bind() {
        let commands = vec![
            Command::create_thread_read_grant(
                meta(),
                "thread-1",
                "agent-1",
                v1::ThreadReadGranteeKind::Agent,
            )
            .unwrap(),
            Command::revoke_thread_read_grant(meta(), "grant-1").unwrap(),
            Command::open_wave(
                meta(),
                "wave-1",
                "parent-1",
                Some(v1::WaveRule::All),
                Some(2),
                Some(v1::WaveFailurePolicy::FailFast),
            )
            .unwrap(),
            Command::seal_wave(meta(), "wave-1", 1).unwrap(),
            Command::notify_watcher_parent(
                meta(),
                "watcher-1",
                2,
                "trigger-1",
                "notify-1",
                Some(import_ref()),
            )
            .unwrap(),
            Command::update_scope(
                meta(),
                3,
                v1::LeadScopePatch {
                    objective: Some("ship it".into()),
                    ..Default::default()
                },
            )
            .unwrap(),
            Command::adopt_agent(meta(), "agent-1").unwrap(),
            Command::attach_design_path(meta(), "designs/flow.akort.design.json", digest())
                .unwrap(),
            Command::attach_design_external(meta(), "fig://flow", digest()).unwrap(),
            Command::approve_design(meta(), 1, digest()).unwrap(),
            Command::revise_design(meta(), 1, "tighten layout").unwrap(),
            Command::waive_design_gate(meta(), "owner waiver").unwrap(),
            Command::set_model_approval_policy(meta(), valid_policy()).unwrap(),
            Command::approve_model(meta(), "req-1", valid_binding()).unwrap(),
            Command::deny_model(meta(), "req-1").unwrap(),
            Command::add_account_source(meta(), valid_account_source()).unwrap(),
            Command::update_account_source(meta(), valid_account_source()).unwrap(),
            Command::remove_account_source(meta(), "source-1").unwrap(),
            Command::reorder_account_sources(meta(), "claude", vec!["source-1".into()]).unwrap(),
            Command::declare_resource(meta(), "gpu", 2).unwrap(),
            Command::bind_tab(meta(), valid_tab_binding()).unwrap(),
            Command::unbind_tab(meta(), "binding-1").unwrap(),
            Command::revoke_bridge_token(meta(), "token-1").unwrap(),
            Command::check_for_update(meta(), Some("https://updates.example.com".into())).unwrap(),
            Command::stage_update(meta(), "1.2.3").unwrap(),
            Command::apply_update(
                meta(),
                "1.2.3",
                Some(v1::UpdateApplyTarget::Daemon),
                Some(v1::UpdateDrainMode::HibernateNow),
                Some(30),
            )
            .unwrap(),
            Command::cancel_update(meta(), Some("1.2.3".into())),
            Command::set_update_policy(meta(), v1::UpdatePolicy::default()),
        ];
        assert_eq!(commands.len(), 28);
        for command in commands {
            assert_round_trip(command);
        }
        let waived = Command::waive_design_gate(meta(), "owner waiver").unwrap();
        assert!(waived.meta().is_some());
    }

    #[test]
    fn wave4_builders_cover_existing_variants_and_reject_bad_inputs() {
        assert_round_trip(
            Command::mark_done_with_attestation(meta(), valid_attestation()).unwrap(),
        );
        assert_round_trip(
            Command::answer_browser_origin_approval(
                meta(),
                "req-1",
                v1::ApprovalDecision::AllowOnce,
            )
            .unwrap(),
        );
        assert_round_trip(Command::preview_import(meta(), import_ref()).unwrap());
        assert_round_trip(
            Command::stage_import(meta(), import_ref(), v1::DuplicatePolicy::Skip).unwrap(),
        );
        assert_round_trip(Command::commit_import(meta(), import_ref()).unwrap());
        assert_round_trip(Command::cancel_import(meta(), import_ref()).unwrap());
        assert_round_trip(Command::remove_import(meta(), copy_ref("projects")).unwrap());
        assert_round_trip(Command::remove_import(meta(), copy_ref("threads")).unwrap());
        assert_round_trip(Command::remove_import(meta(), copy_ref("missions")).unwrap());
        assert_round_trip(Command::remove_import(meta(), copy_ref("mcp_servers")).unwrap());
        assert_round_trip(Command::remove_import(meta(), copy_ref("imports")).unwrap());
        assert_round_trip(Command::unlink_pr(entity_meta("pr-1")).unwrap());
        assert_round_trip(Command::withdraw_merge(entity_meta("pr-1"), git_sha()).unwrap());
        assert_round_trip(Command::create_project(meta(), workspace_ref()).unwrap());
        assert_round_trip(Command::generate_guide(meta(), git_sha()).unwrap());
        assert!(Command::generate_guide(meta(), "").is_err());
        assert!(Command::generate_guide(meta(), "   ").is_err());
        let answer =
            Command::answer_browser_origin_approval(meta(), "req-1", v1::ApprovalDecision::Deny)
                .unwrap();
        assert_eq!(answer.method(), "answer_request");

        let bad_source = v1::AccountSource {
            harness_key: "unknown".into(),
            ..Default::default()
        };
        assert!(Command::add_account_source(meta(), bad_source.clone()).is_err());
        assert!(Command::update_account_source(meta(), bad_source).is_err());
        let local_source = v1::AccountSource {
            r#ref: Some(v1::Ref {
                kind: "account_sources".into(),
                id: "claude-personal".into(),
                ..Default::default()
            }),
            harness_key: "claude".into(),
            kind: Some(v1::AccountSourceKind::Local as i32),
            refresh_owner: Some(v1::AccountRefreshOwner::LocalHarness as i32),
            home_path: None,
            upstream_identity: "local:claude:personal".into(),
            generation: 1,
            enabled: true,
            ..Default::default()
        };
        let with_import = Command::add_account_source_with_import(
            meta(),
            local_source.clone(),
            Some("  /home/user/.claude  ".into()),
        )
        .unwrap();
        assert_round_trip(with_import.clone());
        match with_import {
            Command::AddAccountSource(req) => {
                assert_eq!(
                    req.import_source_path.as_deref(),
                    Some("/home/user/.claude")
                );
                assert_eq!(
                    req.source.as_ref().and_then(|s| s.home_path.as_deref()),
                    None
                );
            }
            other => panic!("expected AddAccountSource, got {other:?}"),
        }
        assert!(
            Command::add_account_source_with_import(
                meta(),
                valid_account_source(),
                Some("/home/user/.claude".into()),
            )
            .is_err()
        );
        for bad_path in [
            "",
            "   ",
            "relative/.claude",
            "/home/user/./.claude",
            "/home/user/../.claude",
            "/bad\0path",
            &format!("/{}", "a".repeat(akort_proto::MAX_ACCOUNT_HOME_PATH_BYTES)),
        ] {
            assert!(
                Command::add_account_source_with_import(
                    meta(),
                    local_source.clone(),
                    Some(bad_path.to_owned()),
                )
                .is_err(),
                "expected reject for import_source_path {bad_path:?}"
            );
        }
        for unsupported in ["opencode", "antigravity", "local_v1"] {
            let mut other = local_source.clone();
            other.harness_key = unsupported.into();
            assert!(
                Command::add_account_source_with_import(
                    meta(),
                    other,
                    Some("/home/user/.cli".into()),
                )
                .is_err(),
                "expected reject for unsupported provider {unsupported}"
            );
        }
        let mut codex_local = local_source.clone();
        codex_local.harness_key = "codex".into();
        assert!(
            Command::add_account_source_with_import(
                meta(),
                codex_local,
                Some("/home/user/.codex".into()),
            )
            .is_ok()
        );
        for bad_id in ["../escape", "a/b", "a\\b", "."] {
            let mut bad_account = local_source.clone();
            bad_account.r#ref = Some(v1::Ref {
                kind: "account_sources".into(),
                id: bad_id.into(),
                ..Default::default()
            });
            assert!(
                Command::add_account_source_with_import(meta(), bad_account, None).is_err(),
                "expected reject for account_id {bad_id:?}"
            );
        }
        assert!(Command::remove_account_source(meta(), "  ").is_err());
        assert!(Command::reorder_account_sources(meta(), "", vec!["a".into()]).is_err());
        assert!(Command::reorder_account_sources(meta(), "claude", vec![]).is_err());
        assert!(
            Command::reorder_account_sources(meta(), "claude", vec!["a".into(), "a".into()])
                .is_err()
        );
        assert!(
            Command::reorder_account_sources(meta(), "claude", vec!["a".into(), " ".into()])
                .is_err()
        );
        assert!(
            Command::set_model_approval_policy(meta(), v1::ModelApprovalPolicy::default()).is_err()
        );
        assert!(Command::approve_model(meta(), "", valid_binding()).is_err());
        assert!(
            Command::approve_model(meta(), "req-1", v1::ModelApprovalBinding::default()).is_err()
        );
        assert!(Command::deny_model(meta(), " ").is_err());
        assert!(
            Command::answer_browser_origin_approval(meta(), "", v1::ApprovalDecision::AllowOnce)
                .is_err()
        );
        assert!(
            Command::create_thread_read_grant(
                meta(),
                "",
                "agent",
                v1::ThreadReadGranteeKind::Agent
            )
            .is_err()
        );
        assert!(Command::revoke_thread_read_grant(meta(), "").is_err());
        assert!(Command::adopt_agent(meta(), "").is_err());
        assert!(Command::attach_design_path(meta(), "designs/flow.json", digest()).is_err());
        assert!(
            Command::attach_design_path(meta(), "designs/flow.akort.design.json", "bad").is_err()
        );
        assert!(Command::attach_design_external(meta(), "", digest()).is_err());
        assert!(Command::approve_design(meta(), 0, digest()).is_err());
        assert!(Command::approve_design(meta(), 1, "bad").is_err());
        assert!(Command::revise_design(meta(), 0, "feedback").is_err());
        assert!(Command::waive_design_gate(meta(), "").is_err());
        assert!(Command::waive_design_gate(meta(), "x".repeat(1025)).is_err());
        assert!(Command::bind_tab(meta(), v1::BrowserTabBinding::default()).is_err());
        assert!(Command::unbind_tab(meta(), "").is_err());
        assert!(Command::revoke_bridge_token(meta(), "").is_err());
        assert!(Command::check_for_update(meta(), Some(String::new())).is_err());
        assert!(
            Command::check_for_update(
                meta(),
                Some(format!(
                    "https://x/{}",
                    "a".repeat(akort_proto::MAX_ACCOUNT_BASE_URL_BYTES)
                ))
            )
            .is_err()
        );
        assert!(Command::stage_update(meta(), "").is_err());
        assert!(Command::apply_update(meta(), " ", None, None, None).is_err());
        assert!(Command::open_wave(meta(), "", "", None, None, None).is_err());
        assert!(Command::open_wave(meta(), "", "parent", None, Some(0), None).is_err());
        assert!(Command::seal_wave(meta(), "", 1).is_err());
        assert!(Command::notify_watcher_parent(meta(), "", 1, "t", "n", None).is_err());
        assert!(Command::declare_resource(meta(), "gpu", 0).is_err());
        assert!(Command::declare_resource(meta(), " ", 1).is_err());
        assert!(
            Command::mark_done_with_attestation(meta(), v1::LaneAttestation::default()).is_err()
        );
        let empty_ref = v1::Ref::default();
        assert!(Command::preview_import(meta(), empty_ref.clone()).is_err());
        assert!(
            Command::stage_import(meta(), empty_ref.clone(), v1::DuplicatePolicy::Skip).is_err()
        );
        assert!(Command::commit_import(meta(), empty_ref.clone()).is_err());
        assert!(Command::cancel_import(meta(), empty_ref.clone()).is_err());
        assert!(Command::remove_import(meta(), empty_ref).is_err());
        let wrong_kind_import = v1::Ref {
            kind: "projects".into(),
            id: "import-1".into(),
            ..Default::default()
        };
        assert!(
            Command::stage_import(meta(), wrong_kind_import.clone(), v1::DuplicatePolicy::Skip)
                .is_err()
        );
        assert!(Command::commit_import(meta(), wrong_kind_import.clone()).is_err());
        assert!(Command::cancel_import(meta(), wrong_kind_import).is_err());
        let wrong_kind_copy = v1::Ref {
            kind: "prs".into(),
            id: "copy-1".into(),
            ..Default::default()
        };
        assert!(Command::remove_import(meta(), wrong_kind_copy).is_err());
        let empty_id_copy = v1::Ref {
            kind: "projects".into(),
            id: "  ".into(),
            ..Default::default()
        };
        assert!(Command::remove_import(meta(), empty_id_copy).is_err());
        assert!(Command::unlink_pr(None).is_err());
        assert!(Command::unlink_pr(meta()).is_err());
        assert!(
            Command::unlink_pr(Some(v1::CommandMeta {
                target: Some(v1::Target {
                    entity_id: Some(" ".into()),
                    ..Default::default()
                }),
                ..Default::default()
            }))
            .is_err()
        );
        assert!(Command::withdraw_merge(entity_meta("pr-1"), "").is_err());
        assert!(Command::withdraw_merge(entity_meta("pr-1"), " ").is_err());
        assert!(Command::withdraw_merge(meta(), git_sha()).is_err());
        assert!(Command::withdraw_merge(None, git_sha()).is_err());
        assert!(Command::generate_guide(meta(), "not-a-sha").is_err());
        assert!(Command::generate_guide(meta(), "").is_err());
        assert!(Command::generate_guide(meta(), "   ").is_err());
        assert!(Command::generate_guide(meta(), git_sha().to_uppercase()).is_err());
        assert!(Command::create_project(meta(), workspace_ref()).is_ok());
        assert!(
            Command::create_project(
                meta(),
                v1::Ref {
                    kind: "workspace".into(),
                    id: String::new(),
                    ..Default::default()
                }
            )
            .is_err()
        );
        assert!(
            Command::create_project(
                meta(),
                v1::Ref {
                    kind: "workspace".into(),
                    id: "   ".into(),
                    ..Default::default()
                }
            )
            .is_err()
        );
        let mut patch = v1::LeadScopePatch {
            clear_plan_node_id: true,
            plan_node_id: Some("node-1".into()),
            ..Default::default()
        };
        assert!(Command::update_scope(meta(), 0, patch.clone()).is_err());
        patch.clear_plan_node_id = false;
        patch.plan_node_id = Some(" ".into());
        assert!(Command::update_scope(meta(), 0, patch.clone()).is_err());
        patch.plan_node_id = Some("node-1".into());
        assert!(Command::update_scope(meta(), 0, patch).is_ok());
        assert!(Command::update_scope(meta(), 0, v1::LeadScopePatch::default()).is_ok());
    }

    fn artifact_ref(id: &str) -> v1::Ref {
        v1::Ref {
            kind: "artifacts".into(),
            id: id.into(),
            ..Default::default()
        }
    }

    fn remediation_commands() -> Vec<Command> {
        vec![
            Command::docs_upsert(meta(), "domain/overview.md", b"---\n".to_vec(), 2).unwrap(),
            Command::docs_mark_verified(meta(), "doc-1", "ABCDEF1").unwrap(),
            Command::docs_rebuild_index(meta()),
            Command::set_project_repo(meta(), "project-1", "/srv/repo").unwrap(),
            Command::send_with_attachments(
                meta(),
                import_ref(),
                vec![artifact_ref("a-1"), artifact_ref("a-2")],
            )
            .unwrap(),
            Command::register_push_token(
                meta(),
                "device-1",
                "ios",
                "tok",
                Some("https://push.example".into()),
                Some("topic".into()),
                false,
            )
            .unwrap(),
            Command::launch_local_account_login(meta(), "", "claude", Some("profile".into()), None)
                .unwrap(),
            Command::upsert_project(
                meta(),
                "Atlas",
                Some(workspace_ref()),
                v1::ProjectSettings::default(),
            )
            .unwrap(),
            Command::update_project(
                meta(),
                Some("Atlas Renamed".into()),
                Some(true),
                false,
                None,
                Some("favicon.svg".into()),
                false,
                Vec::new(),
            )
            .unwrap(),
        ]
    }

    #[test]
    fn every_extended_receipt_rpc_has_a_command_variant_and_path() {
        let mut receipts = 0;
        macro_rules! check {
            ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
                $($(
                    if stringify!($resp) == "Receipt" {
                        let command = Command::decode(stringify!($method), &[])
                            .unwrap_or_else(|| panic!("missing Command for {}", stringify!($method)));
                        assert_eq!(command.method(), stringify!($method));
                        let path = command.grpc_path();
                        assert!(path.starts_with("/akort.v1."), "unexpected path {path}");
                        assert_eq!(
                            crate::client::grpc_path(stringify!($method)).as_deref(),
                            Some(path.as_str())
                        );
                        receipts += 1;
                    }
                )*)*
            };
        }
        crate::client::for_each_extended_unary_rpc!(check);
        assert_eq!(receipts, 16);
    }

    #[test]
    fn remediation_commands_round_trip_bind_and_are_not_resend_eligible() {
        let commands = remediation_commands();
        assert_eq!(commands.len(), 9);
        for command in commands {
            assert!(!command.resend_eligible(), "{}", command.method());
            assert_round_trip(command);
        }
    }

    #[test]
    fn send_with_attachments_keeps_the_target_only_on_the_outer_meta() {
        let command = Command::send_with_attachments(
            entity_meta("entity-1"),
            import_ref(),
            vec![artifact_ref("a-1")],
        )
        .unwrap();
        let Command::SendWithAttachments(request) = &command else {
            panic!("wrong variant");
        };
        let send = request.send.as_ref().unwrap();
        assert!(send.meta.is_none());
        assert_eq!(send.message_ref, Some(import_ref()));
        let mut bound = command.clone();
        bound.bind("env-9", "dev-1");
        let Command::SendWithAttachments(request) = &bound else {
            panic!("wrong variant");
        };
        assert!(request.send.as_ref().unwrap().meta.is_none());
        assert_eq!(
            request
                .meta
                .as_ref()
                .unwrap()
                .target
                .as_ref()
                .unwrap()
                .environment_id,
            "env-1"
        );
    }

    #[test]
    fn remediation_builders_reject_bad_inputs() {
        assert!(Command::docs_upsert(meta(), "", vec![], 0).is_err());
        assert!(Command::docs_upsert(meta(), "/abs.md", vec![], 0).is_err());
        assert!(Command::docs_upsert(meta(), "\\abs.md", vec![], 0).is_err());
        assert!(Command::docs_upsert(meta(), "a/../b.md", vec![], 0).is_err());
        assert!(Command::docs_upsert(meta(), "a//b.md", vec![], 0).is_err());
        assert!(Command::docs_upsert(meta(), ".hidden/b.md", vec![], 0).is_err());
        assert!(Command::docs_upsert(meta(), "notes.txt", vec![], 0).is_err());
        assert!(Command::docs_upsert(meta(), "a/.md", vec![], 0).is_err());
        assert!(Command::docs_upsert(meta(), "a".repeat(513) + ".md", vec![], 0).is_err());
        assert!(Command::docs_upsert(meta(), "a.md", vec![0; 64 * 1024], 0).is_ok());
        assert!(Command::docs_upsert(meta(), "a.md", vec![0; 64 * 1024 + 1], 0).is_err());

        assert!(Command::docs_mark_verified(meta(), "doc-1", git_sha()).is_ok());
        assert!(Command::docs_mark_verified(meta(), "doc-1", "abcd").is_ok());
        assert!(Command::docs_mark_verified(meta(), "", git_sha()).is_err());
        assert!(Command::docs_mark_verified(meta(), "doc/1", git_sha()).is_err());
        assert!(Command::docs_mark_verified(meta(), "doc-1", "abc").is_err());
        assert!(Command::docs_mark_verified(meta(), "doc-1", "g".repeat(40)).is_err());
        assert!(Command::docs_mark_verified(meta(), "doc-1", "a".repeat(65)).is_err());

        assert!(Command::set_project_repo(meta(), "", "/srv/repo").is_err());
        assert!(Command::set_project_repo(meta(), "project-1", " ").is_err());

        let message = import_ref();
        assert!(Command::send_with_attachments(meta(), v1::Ref::default(), vec![]).is_err());
        assert!(Command::send_with_attachments(meta(), message.clone(), vec![]).is_ok());
        assert!(
            Command::send_with_attachments(meta(), message.clone(), vec![artifact_ref(" ")])
                .is_err()
        );
        assert!(
            Command::send_with_attachments(
                meta(),
                message.clone(),
                vec![artifact_ref("a-1"), artifact_ref("a-1")]
            )
            .is_err()
        );
        assert!(
            Command::send_with_attachments(meta(), message.clone(), vec![import_ref()]).is_err()
        );
        let max = akort_proto::MAX_ATTACHMENTS_PER_ITEM;
        let refs = |n: usize| (0..n).map(|i| artifact_ref(&format!("a-{i}"))).collect();
        assert!(Command::send_with_attachments(meta(), message.clone(), refs(max)).is_ok());
        assert!(Command::send_with_attachments(meta(), message, refs(max + 1)).is_err());

        let push = |platform: &str, token: &str, unregister: bool| {
            Command::register_push_token(
                meta(),
                "device-1",
                platform,
                token,
                None,
                None,
                unregister,
            )
        };
        assert!(push("android", "tok", false).is_ok());
        assert!(push("web", "tok", false).is_err());
        assert!(push("", "tok", false).is_err());
        assert!(push("ios", "", false).is_err());
        assert!(push("", "", true).is_ok());
        assert!(push("ios", "", true).is_ok());
        assert!(push("web", "", true).is_err());
        assert!(
            Command::register_push_token(meta(), " ", "ios", "tok", None, None, false).is_err()
        );

        let login = |source: &str, provider: &str| {
            Command::launch_local_account_login(meta(), source, provider, None, None)
        };
        assert!(login("source-1", "").is_ok());
        assert!(login("", "codex").is_ok());
        assert!(login("source-1", "local_v1").is_ok());
        assert!(login("", "").is_err());
        assert!(login("", "unknown").is_err());
        assert!(login("source-1", "unknown").is_err());

        assert!(
            Command::upsert_project(meta(), " ", None, v1::ProjectSettings::default()).is_err()
        );
        assert!(
            Command::upsert_project(
                meta(),
                "Atlas",
                None,
                v1::ProjectSettings {
                    favicon_path: "../bad.png".into(),
                    ..Default::default()
                },
            )
            .is_err()
        );
        assert!(
            Command::update_project(
                meta(),
                None,
                None,
                false,
                Some(v1::ProjectIcon {
                    kind: Some(v1::project_icon::Kind::Lucide(v1::ProjectIconLucide {
                        name: "folder".into(),
                        color: "blue".into(),
                    })),
                }),
                None,
                false,
                Vec::new(),
            )
            .is_err()
        );
        assert!(
            Command::update_project(
                meta(),
                None,
                None,
                false,
                None,
                Some("../bad.svg".into()),
                false,
                Vec::new(),
            )
            .is_err()
        );
        assert!(
            Command::update_project(
                meta(),
                None,
                None,
                false,
                None,
                None,
                false,
                vec![v1::TrackedFolder {
                    path: "/repo/app".into(),
                    name: "app".into(),
                }],
            )
            .is_err()
        );
        assert!(
            Command::create_mission_with_folders(
                meta(),
                "ship it",
                None,
                v1::RuntimeMode::FullAccess,
                v1::InteractionMode::Default,
                v1::WorktreePolicy::IsolatedPerLane,
                None,
                None,
                vec!["relative/bad".into()],
            )
            .is_err()
        );
    }

    #[test]
    fn wave4_destructive_commands_are_not_resend_eligible() {
        for command in [
            Command::apply_update(meta(), "1.2.3", None, None, None).unwrap(),
            Command::stage_update(meta(), "1.2.3").unwrap(),
            Command::adopt_agent(meta(), "agent-1").unwrap(),
            Command::bind_tab(meta(), valid_tab_binding()).unwrap(),
            Command::add_account_source(meta(), valid_account_source()).unwrap(),
            Command::create_thread_read_grant(
                meta(),
                "thread-1",
                "agent-1",
                v1::ThreadReadGranteeKind::Agent,
            )
            .unwrap(),
            Command::approve_model(meta(), "req-1", valid_binding()).unwrap(),
            Command::deny_model(meta(), "req-1").unwrap(),
            Command::revoke_thread_read_grant(meta(), "grant-1").unwrap(),
            Command::remove_account_source(meta(), "source-1").unwrap(),
            Command::rename_mission(meta(), "Ship Chat UX Trio").unwrap(),
            Command::regenerate_mission_title(meta()).unwrap(),
            Command::clear_context(meta()).unwrap(),
        ] {
            assert!(!command.resend_eligible(), "{}", command.method());
        }
    }

    #[test]
    fn chat_ux_trio_command_builders_round_trip_and_validate() {
        let cite = v1::MessageCitation {
            id: "c1".into(),
            source_item_id: "ti-1".into(),
            quoted_text: "hello".into(),
            ..Default::default()
        };
        assert_round_trip(Command::send(meta(), import_ref()).unwrap());
        assert_round_trip(
            Command::send_with_options(
                meta(),
                import_ref(),
                vec![cite.clone()],
                Some(v1::SendDeliveryMode::Auto),
                true,
            )
            .unwrap(),
        );
        assert_round_trip(
            Command::send_with_attachments_and_options(
                meta(),
                import_ref(),
                vec![artifact_ref("a-1")],
                vec![cite.clone()],
                Some(v1::SendDeliveryMode::Restart),
                true,
            )
            .unwrap(),
        );
        let restart = |mode| {
            Command::send_with_options(meta(), import_ref(), vec![cite.clone()], Some(mode), true)
                .and_then(|command| command.expecting_turn("turn-7".into()))
        };
        assert_round_trip(restart(v1::SendDeliveryMode::Restart).unwrap());
        assert!(restart(v1::SendDeliveryMode::Queue).is_err());
        assert!(
            Command::clear_context(meta())
                .unwrap()
                .expecting_turn("turn-7".into())
                .is_err()
        );
        assert_round_trip(Command::rename_mission(meta(), "Renamed Mission").unwrap());
        assert_round_trip(Command::regenerate_mission_title(meta()).unwrap());
        assert_round_trip(Command::clear_context(meta()).unwrap());

        assert!(
            Command::send_with_options(
                meta(),
                import_ref(),
                vec![cite],
                Some(v1::SendDeliveryMode::Steer),
                true,
            )
            .is_err()
        );
        assert!(Command::rename_mission(meta(), "   ").is_err());
        assert!(Command::rename_mission(meta(), "A\nB").is_err());
        assert!(Command::regenerate_mission_title(None).is_err());
        assert!(Command::clear_context(None).is_err());
    }
}
