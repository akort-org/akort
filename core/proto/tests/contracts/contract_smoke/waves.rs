//! Wave 2 and Wave 3 contract smoke tests.

use super::*;

#[test]
fn wave2_contract_extensions() {
    assert_enum(
        "RouteEventKind",
        &[
            "ROUTE_EVENT_KIND_PINNED",
            "ROUTE_EVENT_KIND_ROLLOVER",
            "ROUTE_EVENT_KIND_FAILBACK",
            "ROUTE_EVENT_KIND_STOPPED",
            "ROUTE_EVENT_KIND_RELEASED",
            "ROUTE_EVENT_KIND_MANUAL_SWITCH",
        ],
    );
    assert_enum(
        "RouteApplyTiming",
        &[
            "ROUTE_APPLY_TIMING_NEXT_TURN",
            "ROUTE_APPLY_TIMING_IMMEDIATE",
        ],
    );
    let set_route = message("SetAgentRouteRequest");
    assert_field(
        &set_route,
        "meta",
        1,
        Type::Message,
        Some(".akort.v1.CommandMeta"),
    );
    assert_field(&set_route, "agent_id", 2, Type::String, None);
    assert_field(
        &set_route,
        "target_route",
        3,
        Type::Message,
        Some(".akort.v1.RouteTarget"),
    );
    assert_field(
        &set_route,
        "context_policy",
        4,
        Type::Enum,
        Some(".akort.v1.ContextPolicy"),
    );
    assert!(field(&set_route, "context_policy").proto3_optional());
    assert_field(
        &set_route,
        "apply_timing",
        5,
        Type::Enum,
        Some(".akort.v1.RouteApplyTiming"),
    );
    assert!(field(&set_route, "apply_timing").proto3_optional());
    assert_field(&set_route, "expected_generation", 6, Type::Uint64, None);
    assert_field(&set_route, "target_account_key", 7, Type::String, None);
    assert!(field(&set_route, "target_account_key").proto3_optional());

    assert_enum(
        "TranscriptSpeakerRole",
        &[
            "TRANSCRIPT_SPEAKER_OWNER",
            "TRANSCRIPT_SPEAKER_COORDINATOR",
            "TRANSCRIPT_SPEAKER_AGENT",
            "TRANSCRIPT_SPEAKER_SYSTEM",
        ],
    );
    assert_enum(
        "HandoffReason",
        &[
            "HANDOFF_REASON_MANUAL",
            "HANDOFF_REASON_QUOTA",
            "HANDOFF_REASON_OUTAGE",
            "HANDOFF_REASON_FAILBACK",
        ],
    );
    assert_enum(
        "CacheImpact",
        &[
            "CACHE_IMPACT_WARM",
            "CACHE_IMPACT_PARTIAL",
            "CACHE_IMPACT_COLD",
        ],
    );

    let stats = message("HandoffSummaryStats");
    assert_field(&stats, "turns_compacted", 1, Type::Uint64, None);
    assert_field(&stats, "tokens_before", 2, Type::Uint64, None);
    assert_field(&stats, "tokens_after", 3, Type::Uint64, None);
    assert_field(&stats, "files_touched", 4, Type::Uint64, None);

    let handoff = message("HandoffNotice");
    assert_field(
        &handoff,
        "from_route",
        1,
        Type::Message,
        Some(".akort.v1.RouteTarget"),
    );
    assert_field(
        &handoff,
        "to_route",
        2,
        Type::Message,
        Some(".akort.v1.RouteTarget"),
    );
    assert_field(
        &handoff,
        "reason",
        3,
        Type::Enum,
        Some(".akort.v1.HandoffReason"),
    );
    assert!(field(&handoff, "reason").proto3_optional());
    assert_field(
        &handoff,
        "summary_stats",
        4,
        Type::Message,
        Some(".akort.v1.HandoffSummaryStats"),
    );
    assert_field(
        &handoff,
        "cache_impact",
        5,
        Type::Enum,
        Some(".akort.v1.CacheImpact"),
    );
    assert!(field(&handoff, "cache_impact").proto3_optional());
    assert_field(&handoff, "from_account_key", 6, Type::String, None);
    assert_field(&handoff, "to_account_key", 7, Type::String, None);
    assert_field(
        &handoff,
        "context_policy",
        8,
        Type::Enum,
        Some(".akort.v1.ContextPolicy"),
    );
    assert!(field(&handoff, "context_policy").proto3_optional());
    assert_field(&handoff, "pin_generation", 9, Type::Uint64, None);

    let text_seg = message("TextSegment");
    assert_field(
        &text_seg,
        "author_role",
        4,
        Type::Enum,
        Some(".akort.v1.TranscriptSpeakerRole"),
    );
    assert!(field(&text_seg, "author_role").proto3_optional());
    assert_field(&text_seg, "author_label", 5, Type::String, None);
    assert!(field(&text_seg, "author_label").proto3_optional());

    let transcript = message("TranscriptItem");
    assert_field(
        &transcript,
        "handoff",
        13,
        Type::Message,
        Some(".akort.v1.HandoffNotice"),
    );

    let queue_item = message("QueueItem");
    assert_field(&queue_item, "text_preview", 8, Type::String, None);

    let approval = message("ApprovalBody");
    assert_field(&approval, "command_preview", 4, Type::String, None);
    assert!(field(&approval, "command_preview").proto3_optional());
    assert_field(&approval, "payload_preview", 5, Type::String, None);
    assert!(field(&approval, "payload_preview").proto3_optional());

    let failed_ci = message("FailedCiBody");
    assert_field(&failed_ci, "location", 5, Type::String, None);
    assert!(field(&failed_ci, "location").proto3_optional());
    assert_field(&failed_ci, "excerpt", 6, Type::String, None);
    assert!(field(&failed_ci, "excerpt").proto3_optional());

    let owner_req = message("OwnerRequest");
    assert_field(&owner_req, "source_mission_id", 13, Type::String, None);
    assert!(field(&owner_req, "source_mission_id").proto3_optional());
    assert_field(&owner_req, "source_mission_title", 14, Type::String, None);
    assert!(field(&owner_req, "source_mission_title").proto3_optional());
    assert_field(&owner_req, "source_agent_title", 15, Type::String, None);
    assert!(field(&owner_req, "source_agent_title").proto3_optional());
    assert_field(&owner_req, "source_agent_role", 16, Type::String, None);
    assert!(field(&owner_req, "source_agent_role").proto3_optional());

    let create_mission = message("CreateMissionRequest");
    assert_field(&create_mission, "title", 7, Type::String, None);
    assert!(field(&create_mission, "title").proto3_optional());
    assert_field(
        &create_mission,
        "initial_route",
        8,
        Type::Message,
        Some(".akort.v1.RouteTarget"),
    );

    let plan_node = message("PlanNode");
    assert_field(&plan_node, "title", 14, Type::String, None);
    assert!(field(&plan_node, "title").proto3_optional());

    let pr = message("PullRequest");
    assert_field(&pr, "watched", 12, Type::Bool, None);
    assert_field(&pr, "approved_head_sha", 13, Type::String, None);
    assert!(field(&pr, "approved_head_sha").proto3_optional());

    let event = message("Event");
    assert_field(&event, "edge", 20, Type::Message, Some(".akort.v1.Edge"));
    assert_field(
        &event,
        "quota_window",
        21,
        Type::Message,
        Some(".akort.v1.QuotaWindow"),
    );
    assert_field(
        &event,
        "connection_route",
        22,
        Type::Message,
        Some(".akort.v1.ConnectionRoute"),
    );
    assert_field(
        &event,
        "pull_request",
        23,
        Type::Message,
        Some(".akort.v1.PullRequest"),
    );
}

#[test]
fn validate_outage_failover_secs_enforces_floor() {
    assert_eq!(akort_proto::MIN_OUTAGE_FAILOVER_SECS, 45);
    assert_eq!(akort_proto::MAX_OUTAGE_FAILOVER_SECS, 86_400);
    assert_eq!(akort_proto::validate_outage_failover_secs(None), Ok(()));
    assert!(akort_proto::validate_outage_failover_secs(Some(0)).is_err());
    assert!(akort_proto::validate_outage_failover_secs(Some(44)).is_err());
    assert_eq!(akort_proto::validate_outage_failover_secs(Some(45)), Ok(()));
    assert_eq!(
        akort_proto::validate_outage_failover_secs(Some(300)),
        Ok(())
    );
    assert_eq!(
        akort_proto::validate_outage_failover_secs(Some(akort_proto::MAX_OUTAGE_FAILOVER_SECS)),
        Ok(())
    );
    assert_eq!(
        akort_proto::validate_outage_failover_secs(Some(akort_proto::MAX_OUTAGE_FAILOVER_SECS + 1)),
        Err(ConversionError::AboveMaximum {
            field: "on_provider_outage_after_secs",
            value: akort_proto::MAX_OUTAGE_FAILOVER_SECS + 1,
            max: akort_proto::MAX_OUTAGE_FAILOVER_SECS,
        })
    );
    assert_eq!(
        akort_proto::validate_outage_failover_secs(Some(u64::MAX)),
        Err(ConversionError::AboveMaximum {
            field: "on_provider_outage_after_secs",
            value: u64::MAX,
            max: akort_proto::MAX_OUTAGE_FAILOVER_SECS,
        })
    );
}

#[test]
fn wave3_contract_extensions() {
    assert_enum(
        "ConnectionRouteKind",
        &[
            "CONNECTION_ROUTE_KIND_LOCAL",
            "CONNECTION_ROUTE_KIND_LAN",
            "CONNECTION_ROUTE_KIND_TAILSCALE",
            "CONNECTION_ROUTE_KIND_SSH",
            "CONNECTION_ROUTE_KIND_SELF_HOSTED_RELAY",
            "CONNECTION_ROUTE_KIND_DIRECT_PUBLIC",
        ],
    );
    assert_enum(
        "StagePurpose",
        &[
            "STAGE_PURPOSE_MESSAGE_BODY",
            "STAGE_PURPOSE_PLAN_COMPACT_SELECTION",
            "STAGE_PURPOSE_REVIEW_VERDICT",
            "STAGE_PURPOSE_FILE_GRANT_PATHS",
            "STAGE_PURPOSE_FALLBACK_CHAIN",
            "STAGE_PURPOSE_RUN_SELECTION",
            "STAGE_PURPOSE_CONFIG",
        ],
    );
    assert_enum(
        "HandoffState",
        &[
            "HANDOFF_STATE_PREPARING",
            "HANDOFF_STATE_FENCED",
            "HANDOFF_STATE_FAILED",
        ],
    );
    assert_enum(
        "LandingStageKind",
        &[
            "LANDING_STAGE_KIND_VERIFY",
            "LANDING_STAGE_KIND_MERGE",
            "LANDING_STAGE_KIND_CLEANUP",
        ],
    );
    assert_enum("Direction", &["DIRECTION_FORWARD", "DIRECTION_BACKWARD"]);
    assert_enum(
        "SpawnAction",
        &[
            "SPAWN_ACTION_SPAWN_COORDINATOR",
            "SPAWN_ACTION_SPAWN_LEAD",
            "SPAWN_ACTION_IMPLEMENT",
            "SPAWN_ACTION_FANOUT",
            "SPAWN_ACTION_RESEARCH",
            "SPAWN_ACTION_SPEC",
            "SPAWN_ACTION_REQUEST_SPEC_REVIEW",
            "SPAWN_ACTION_REQUEST_REVIEW",
            "SPAWN_ACTION_RUN_TESTS",
            "SPAWN_ACTION_DELEGATE_CUSTOM",
        ],
    );
    assert_enum(
        "WaveFailurePolicy",
        &[
            "WAVE_FAILURE_POLICY_FAIL_FAST",
            "WAVE_FAILURE_POLICY_WAIT_ALL_TERMINAL",
            "WAVE_FAILURE_POLICY_REQUIRE_EXCUSE",
        ],
    );
    assert_enum(
        "VerificationEntryStatus",
        &[
            "VERIFICATION_ENTRY_STATUS_PASSED",
            "VERIFICATION_ENTRY_STATUS_FAILED",
            "VERIFICATION_ENTRY_STATUS_DIFF_UNAVAILABLE",
            "VERIFICATION_ENTRY_STATUS_DIFF_MEMORY_LIMIT_EXCEEDED",
            "VERIFICATION_ENTRY_STATUS_OUT_OF_SCOPE",
            "VERIFICATION_ENTRY_STATUS_METADATA_CHANGED",
        ],
    );
    assert_enum(
        "CredentialGrantKind",
        &[
            "CREDENTIAL_GRANT_KIND_STATIC",
            "CREDENTIAL_GRANT_KIND_OAUTH_LEASE",
        ],
    );
    assert_enum(
        "CredentialSharingState",
        &[
            "CREDENTIAL_SHARING_STATE_ACTIVE",
            "CREDENTIAL_SHARING_STATE_DRAINING",
            "CREDENTIAL_SHARING_STATE_PURGED",
        ],
    );

    let route = message("ConnectionRoute");
    assert_field(&route, "tls_spki_sha256", 7, Type::String, None);
    assert_field(&route, "next_spki_sha256", 8, Type::String, None);
    assert_field(&route, "public_risk_acknowledged", 9, Type::Bool, None);
    assert_field(&route, "coordination_url", 10, Type::String, None);

    let dev_id = message("DeviceIdentity");
    assert_field(&dev_id, "ed25519_pub", 4, Type::Bytes, None);
    assert_field(&dev_id, "x25519_pub", 5, Type::Bytes, None);

    let declare = message("DeclareResourceRequest");
    assert_field(
        &declare,
        "meta",
        1,
        Type::Message,
        Some(".akort.v1.CommandMeta"),
    );
    assert_field(&declare, "resource_key", 2, Type::String, None);
    assert_field(&declare, "capacity", 3, Type::Uint32, None);

    let sub = message("SubscribeRequest");
    assert_field(
        &sub,
        "read_proof",
        8,
        Type::Message,
        Some(".akort.v1.DeviceReadProof"),
    );
    assert!(field(&sub, "read_proof").proto3_optional());

    assert_field(
        &message("HandoffNotice"),
        "artifact_ref",
        10,
        Type::Message,
        Some(".akort.v1.Ref"),
    );
    let check = message("StageCheck");
    assert_field(&check, "expected_kind", 7, Type::String, None);
    assert_field(&check, "required", 8, Type::Bool, None);
    assert_field(&check, "verified_by", 9, Type::String, None);
    assert_field(
        &check,
        "waiver",
        10,
        Type::Message,
        Some(".akort.v1.StageWaiver"),
    );
    assert_field(
        &message("UpdateStageRequest"),
        "waive_reason",
        4,
        Type::String,
        None,
    );

    let wave = message("Wave");
    assert_field(&wave, "sealed", 9, Type::Bool, None);
    assert_field(
        &wave,
        "failure_policy",
        10,
        Type::Enum,
        Some(".akort.v1.WaveFailurePolicy"),
    );

    let plan_node = message("PlanNode");
    assert_field(&plan_node, "evidence_revision", 15, Type::Uint64, None);
    assert_field(&plan_node, "ownership_version", 16, Type::Uint64, None);
    assert_field(&plan_node, "requires_pr", 17, Type::Bool, None);
    assert!(field(&plan_node, "requires_pr").proto3_optional());
    assert_field(
        &message("Finding"),
        "source_lane_id",
        15,
        Type::String,
        None,
    );
    let contract = message("Contract");
    assert_field(&contract, "version", 5, Type::Uint64, None);
    assert_field(&contract, "mission_id", 6, Type::String, None);
    let pub_contract = message("PublishContractRequest");
    assert_field(&pub_contract, "name", 3, Type::String, None);
    assert_field(&pub_contract, "expected_version", 4, Type::Uint64, None);

    let release_files = message("ReleaseFilesRequest");
    assert_field(&release_files, "repo_id", 3, Type::String, None);
    assert_field(&release_files, "ownership_version", 4, Type::Uint64, None);

    let log_chunk = message("LogChunk");
    assert_field(&log_chunk, "owner_epoch", 6, Type::Uint64, None);
    assert_field(&log_chunk, "dispatch_fence", 7, Type::Uint64, None);

    let verify_entry = message("VerificationEntry");
    assert_field(
        &verify_entry,
        "status",
        5,
        Type::Enum,
        Some(".akort.v1.VerificationEntryStatus"),
    );

    let spawn = message("SpawnRequest");
    assert_field(&spawn, "expected_wave_generation", 7, Type::Uint64, None);
    assert_field(
        &spawn,
        "stages",
        8,
        Type::Message,
        Some(".akort.v1.StageManifestEntry"),
    );
    assert_field(&message("Watcher"), "generation", 6, Type::Uint64, None);
    let watcher_run = message("WatcherRun");
    assert_field(&watcher_run, "watcher_generation", 7, Type::Uint64, None);
    assert_field(&watcher_run, "trigger_key", 8, Type::String, None);

    let usage = message("UsageSample");
    assert_field(&usage, "cache_write_5m_tokens", 11, Type::Uint64, None);
    assert_field(&usage, "cache_write_1h_tokens", 12, Type::Uint64, None);
    assert_field(&usage, "reasoning_tokens", 13, Type::Uint64, None);
    assert_field(&usage, "context_window_tokens", 14, Type::Uint64, None);
    assert_field(&usage, "long_context_tier_hit", 15, Type::Bool, None);
    assert_field(&usage, "compaction_occurred", 16, Type::Bool, None);
    assert_field(&usage, "role_key", 17, Type::String, None);
    assert_field(&usage, "is_coordinator", 18, Type::Bool, None);
    assert_field(&usage, "root_model_cost_micros", 19, Type::Uint64, None);

    let roi = message("MissionRoiSummary");
    assert_field(&roi, "target", 1, Type::Message, Some(".akort.v1.Target"));
    assert_field(&roi, "observed_cost_micros", 2, Type::Uint64, None);
    assert_field(&roi, "routing_savings_micros", 4, Type::Int64, None);
    assert_field(&roi, "paired_cost_micros", 17, Type::Uint64, None);
    assert_field(
        &roi,
        "stratified_first_pass_approve",
        16,
        Type::Message,
        Some(".akort.v1.StratifiedApprovalBucket"),
    );

    let _proof = v1::DeviceReadProof::default();
    let _grant = v1::CacheReadGrant::default();
    let _offer = v1::PairingOffer::default();
    let _env = v1::ForwardedCommandEnvelope::default();
    let _manifest = v1::BundleManifest::default();
    let _att = v1::LaneReturnAttestation::default();
    let _secret = v1::SecretEnvelope::default();
    let _cred = v1::CredentialGrant::default();
    let _open_wave = v1::OpenWaveRequest::default();
    let _seal_wave = v1::SealWaveRequest::default();
    let _notify = v1::NotifyWatcherParentRequest::default();
    let _roi = v1::MissionRoiSummary::default();
}

pub(crate) fn assert_rpc(service: &str, method: &str, input: &str, output: &str) {
    let found = akort_files()
        .into_iter()
        .flat_map(|file| file.service)
        .find(|candidate| candidate.name() == service)
        .unwrap_or_else(|| panic!("service {service} exists"))
        .method
        .into_iter()
        .find(|candidate| candidate.name() == method)
        .unwrap_or_else(|| panic!("{service}.{method} exists"));
    assert_eq!(
        found.input_type(),
        format!(".akort.v1.{input}"),
        "{service}.{method} input"
    );
    assert_eq!(
        found.output_type(),
        format!(".akort.v1.{output}"),
        "{service}.{method} output"
    );
}

fn assert_code_kind_fields(name: &str, base: i32) {
    let message = message(name);
    assert_field(
        &message,
        "code_kind",
        base,
        Type::Enum,
        Some(".akort.v1.CodeKind"),
    );
    assert!(field(&message, "code_kind").proto3_optional());
    assert_field(&message, "silent_false_pass", base + 1, Type::Bool, None);
    assert_field(&message, "anchors", base + 2, Type::String, None);
    assert_eq!(field(&message, "anchors").label(), Label::Repeated);
}

#[test]
fn wave3c_contract_extensions() {
    assert_enum(
        "CodeKind",
        &[
            "CODE_KIND_UNSPECIFIED",
            "CODE_KIND_PRODUCTION",
            "CODE_KIND_TEST_HARNESS",
            "CODE_KIND_TOOLING",
            "CODE_KIND_LOCAL_CACHE_SIDECAR",
        ],
    );
    assert_code_kind_fields("Finding", 16);
    assert_code_kind_fields("FindingInput", 5);
    assert_code_kind_fields("FollowUp", 5);

    assert_rpc("PlanService", "LaneInspect", "Target", "LaneInspection");
    assert_rpc("PlanService", "GetScope", "Target", "LeadScope");
    assert_rpc(
        "PlanService",
        "UpdateScope",
        "UpdateScopeRequest",
        "Receipt",
    );
    assert_rpc(
        "PlanService",
        "CheckScopeCriteria",
        "Target",
        "ScopeCriteriaReport",
    );
    let inspection = message("LaneInspection");
    assert_field(
        &inspection,
        "gate",
        2,
        Type::Message,
        Some(".akort.v1.LaneGate"),
    );
    assert_field(
        &inspection,
        "diffstat",
        3,
        Type::Message,
        Some(".akort.v1.LaneDiffstat"),
    );
    assert_field(
        &inspection,
        "verification",
        4,
        Type::Message,
        Some(".akort.v1.LaneVerificationSummary"),
    );
    assert_field(&inspection, "review_rounds", 7, Type::Uint32, None);
    assert_field(&inspection, "reviewed_sha", 9, Type::String, None);
    let node = message("PlanNode");
    assert_field(
        &node,
        "origin",
        18,
        Type::Enum,
        Some(".akort.v1.PlanNodeOrigin"),
    );
    assert_field(&node, "asked_item_id", 19, Type::String, None);
    assert!(node.field.iter().all(|f| f.number() <= 19));
    let scope = message("LeadScope");
    assert_field(
        &scope,
        "criteria",
        10,
        Type::Message,
        Some(".akort.v1.ScopeCriterion"),
    );
    assert_field(
        &scope,
        "wave_journal",
        11,
        Type::Message,
        Some(".akort.v1.WaveJournalEntry"),
    );
    assert_enum(
        "ScopeCriterionState",
        &[
            "SCOPE_CRITERION_STATE_OPEN",
            "SCOPE_CRITERION_STATE_VERIFIED",
            "SCOPE_CRITERION_STATE_WAIVED",
        ],
    );
    let update = message("UpdateScopeRequest");
    assert_field(&update, "expected_revision", 2, Type::Uint64, None);
    assert_field(
        &update,
        "patch",
        3,
        Type::Message,
        Some(".akort.v1.LeadScopePatch"),
    );
    assert_field(
        &message("ScopeCriteriaReport"),
        "complete",
        4,
        Type::Bool,
        None,
    );

    assert_enum(
        "LeasePhase",
        &[
            "LEASE_PHASE_UNSPECIFIED",
            "LEASE_PHASE_BUILD",
            "LEASE_PHASE_VERIFY",
            "LEASE_PHASE_GATE",
        ],
    );
    assert_enum(
        "LeaseState",
        &["LEASE_STATE_ACTIVE", "LEASE_STATE_REVOKING"],
    );
    for (name, phase) in [("AcquireLeaseRequest", 5), ("Lease", 8), ("Waiter", 8)] {
        let message = message(name);
        assert_field(
            &message,
            "phase",
            phase,
            Type::Enum,
            Some(".akort.v1.LeasePhase"),
        );
        assert_field(&message, "plan_node_id", phase + 1, Type::String, None);
    }
    let lease = message("Lease");
    assert_field(
        &lease,
        "state",
        10,
        Type::Enum,
        Some(".akort.v1.LeaseState"),
    );
    assert_field(
        &message("ForceReleaseRequest"),
        "confirm_quiesced",
        5,
        Type::Bool,
        None,
    );

    for (method, input, output) in [
        ("Index", "DocsIndexRequest", "DocsIndexResponse"),
        ("ForFiles", "DocsForFilesRequest", "DocsForFilesResponse"),
        ("Search", "DocsSearchRequest", "DocsSearchResponse"),
        ("Read", "DocsReadRequest", "DocsReadResponse"),
        ("ListStale", "DocsListStaleRequest", "DocsListStaleResponse"),
        ("Upsert", "DocsUpsertRequest", "Receipt"),
        ("MarkVerified", "DocsMarkVerifiedRequest", "Receipt"),
        ("RebuildIndex", "DocsRebuildIndexRequest", "Receipt"),
        ("SetProjectRepo", "SetProjectRepoRequest", "Receipt"),
    ] {
        assert_rpc("DocsService", method, input, output);
    }
    assert_enum(
        "DocKind",
        &[
            "DOC_KIND_OVERVIEW",
            "DOC_KIND_DOMAIN",
            "DOC_KIND_INVARIANT",
            "DOC_KIND_DECISION",
            "DOC_KIND_RUNBOOK",
            "DOC_KIND_EXTERNAL",
        ],
    );
    let doc = message("DocMeta");
    assert_field(&doc, "kind", 2, Type::Enum, Some(".akort.v1.DocKind"));
    assert_field(&doc, "rel_path", 12, Type::String, None);
    let read = message("DocsReadResponse");
    assert_eq!(read.oneof_decl.len(), 1);
    assert_field(&read, "body", 2, Type::String, None);
    assert_field(&read, "toc", 3, Type::Message, Some(".akort.v1.DocToc"));
    assert_eq!(field(&read, "body").oneof_index, Some(0));
    assert_eq!(field(&read, "toc").oneof_index, Some(0));
    let hit = message("DocSectionHit");
    assert_field(&hit, "section_slug", 6, Type::String, None);
    assert_field(&hit, "token_estimate", 7, Type::Uint64, None);
    assert_field(
        &message("DocsForFilesResponse"),
        "truncated",
        2,
        Type::Bool,
        None,
    );
    assert_field(
        &message("LaneVerificationSummary"),
        "failed_entries_total",
        5,
        Type::Uint64,
        None,
    );
    assert_field(
        &message("LeadScopePatch"),
        "clear_plan_node_id",
        9,
        Type::Bool,
        None,
    );
    let upsert = message("DocsUpsertRequest");
    assert_field(&upsert, "body", 3, Type::Bytes, None);
    assert_field(&upsert, "expected_revision", 4, Type::Uint64, None);
    let set_repo = message("SetProjectRepoRequest");
    assert_field(&set_repo, "project_id", 2, Type::String, None);
    assert_field(&set_repo, "repo_root", 3, Type::String, None);
}
