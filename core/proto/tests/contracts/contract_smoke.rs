use std::collections::BTreeSet;

use akort_proto::{ConversionError, FILE_DESCRIPTOR_SET, PACKAGE, v1};
use prost::Message;
use prost_types::field_descriptor_proto::{Label, Type};
use prost_types::{
    DescriptorProto, EnumDescriptorProto, FieldDescriptorProto, FileDescriptorProto,
    FileDescriptorSet,
};

const FILES: [&str; 17] = [
    "akort/v1/common.proto",
    "akort/v1/project.proto",
    "akort/v1/mission.proto",
    "akort/v1/tree.proto",
    "akort/v1/plan.proto",
    "akort/v1/pr.proto",
    "akort/v1/routing.proto",
    "akort/v1/environment.proto",
    "akort/v1/search.proto",
    "akort/v1/events.proto",
    "akort/v1/mesh.proto",
    "akort/v1/docs.proto",
    "akort/v1/artifact.proto",
    "akort/v1/browser.proto",
    "akort/v1/update.proto",
    "akort/v1/schedule.proto",
    "akort/v1/desktop.proto",
];

const SERVICES: [&str; 16] = [
    "ProjectService",
    "MissionService",
    "TreeService",
    "PlanService",
    "PrService",
    "RoutingService",
    "EnvironmentService",
    "SearchService",
    "EventStreamService",
    "PeerMeshService",
    "DocsService",
    "ArtifactService",
    "BrowserService",
    "UpdateService",
    "ScheduleService",
    "DesktopService",
];

fn akort_files() -> Vec<FileDescriptorProto> {
    let set = FileDescriptorSet::decode(FILE_DESCRIPTOR_SET).expect("descriptor set decodes");
    set.file
        .into_iter()
        .filter(|file| file.package() == PACKAGE)
        .collect()
}

fn messages() -> Vec<DescriptorProto> {
    akort_files()
        .into_iter()
        .flat_map(|file| file.message_type)
        .collect()
}

pub(crate) fn message(name: &str) -> DescriptorProto {
    messages()
        .into_iter()
        .find(|message| message.name() == name)
        .unwrap_or_else(|| panic!("message {name} exists"))
}

fn enumeration(name: &str) -> EnumDescriptorProto {
    akort_files()
        .into_iter()
        .flat_map(|file| file.enum_type)
        .find(|enumeration| enumeration.name() == name)
        .unwrap_or_else(|| panic!("enum {name} exists"))
}

fn enum_values(name: &str) -> Vec<(String, i32)> {
    enumeration(name)
        .value
        .iter()
        .map(|value| (value.name().to_owned(), value.number()))
        .collect()
}

pub(crate) fn assert_enum(name: &str, expected: &[&str]) {
    let expected: Vec<(String, i32)> = expected
        .iter()
        .zip(0..)
        .map(|(value, number)| ((*value).to_owned(), number))
        .collect();
    assert_eq!(enum_values(name), expected, "{name} values");
}

fn assert_enum_numbers(name: &str, expected: &[(&str, i32)]) {
    let expected: Vec<(String, i32)> = expected
        .iter()
        .map(|&(value, number)| (value.to_owned(), number))
        .collect();
    assert_eq!(enum_values(name), expected, "{name} values");
}

fn field<'a>(message: &'a DescriptorProto, name: &str) -> &'a FieldDescriptorProto {
    message
        .field
        .iter()
        .find(|field| field.name() == name)
        .unwrap_or_else(|| panic!("{}.{name} exists", message.name()))
}

pub(crate) fn assert_field(
    message: &DescriptorProto,
    name: &str,
    number: i32,
    kind: Type,
    type_name: Option<&str>,
) {
    let field = field(message, name);
    assert_eq!(field.number(), number, "{}.{name} tag", message.name());
    assert_eq!(field.r#type(), kind, "{}.{name} type", message.name());
    if let Some(type_name) = type_name {
        assert_eq!(
            field.type_name(),
            type_name,
            "{}.{name} type name",
            message.name()
        );
    }
}

#[test]
fn descriptor_set_contains_exactly_the_seventeen_akort_files() {
    let files = akort_files();
    let names: BTreeSet<&str> = files.iter().map(|file| file.name()).collect();
    assert_eq!(names, FILES.into_iter().collect());
    for file in &files {
        assert_eq!(file.syntax(), "proto3", "{} syntax", file.name());
        if file.name() != "akort/v1/events.proto" {
            assert!(
                !file
                    .dependency
                    .iter()
                    .any(|dep| dep == "akort/v1/events.proto"),
                "{} must not import events",
                file.name()
            );
        }
    }
    let common = files
        .iter()
        .find(|file| file.name() == "akort/v1/common.proto")
        .unwrap();
    assert!(
        common
            .dependency
            .iter()
            .all(|dep| dep.starts_with("google/protobuf/"))
    );
}

#[test]
fn exactly_sixteen_services_and_only_allowlisted_rpcs_stream() {
    let services: Vec<_> = akort_files()
        .into_iter()
        .flat_map(|file| file.service)
        .collect();
    let names: BTreeSet<&str> = services.iter().map(|service| service.name()).collect();
    assert_eq!(names, SERVICES.into_iter().collect());
    let mut streaming_seen = BTreeSet::new();
    for service in &services {
        for method in &service.method {
            let streaming = method.client_streaming() || method.server_streaming();
            match (service.name(), method.name()) {
                ("EventStreamService", "SyncEvents") => {
                    assert!(method.client_streaming() && method.server_streaming());
                    assert_eq!(method.input_type(), ".akort.v1.ClientFrame");
                    assert_eq!(method.output_type(), ".akort.v1.ServerFrame");
                    streaming_seen.insert("SyncEvents");
                }
                ("PeerMeshService", "StreamGitBundle") => {
                    assert!(method.client_streaming() && !method.server_streaming());
                    assert_eq!(method.input_type(), ".akort.v1.BundleChunk");
                    assert_eq!(method.output_type(), ".akort.v1.BundleReceipt");
                    streaming_seen.insert("StreamGitBundle");
                }
                ("PeerMeshService", "ReturnLaneBundle") => {
                    assert!(method.client_streaming() && !method.server_streaming());
                    assert_eq!(method.input_type(), ".akort.v1.BundleChunk");
                    assert_eq!(method.output_type(), ".akort.v1.BundleReceipt");
                    streaming_seen.insert("ReturnLaneBundle");
                }
                ("PeerMeshService", "StreamRemoteCommandLogs") => {
                    assert!(!method.client_streaming() && method.server_streaming());
                    assert_eq!(method.input_type(), ".akort.v1.RemoteCommandLogRequest");
                    assert_eq!(method.output_type(), ".akort.v1.LogChunk");
                    streaming_seen.insert("StreamRemoteCommandLogs");
                }
                ("ArtifactService", "FetchArtifact") => {
                    assert!(!method.client_streaming() && method.server_streaming());
                    assert_eq!(method.input_type(), ".akort.v1.FetchArtifactRequest");
                    assert_eq!(method.output_type(), ".akort.v1.ArtifactChunk");
                    streaming_seen.insert("FetchArtifact");
                }
                ("DesktopService", "AttachDesktop") => {
                    assert!(!method.client_streaming() && method.server_streaming());
                    assert_eq!(method.input_type(), ".akort.v1.AttachDesktopRequest");
                    assert_eq!(method.output_type(), ".akort.v1.DesktopEvent");
                    streaming_seen.insert("AttachDesktop");
                }
                _ => {
                    assert!(
                        !streaming,
                        "{}.{} must be unary",
                        service.name(),
                        method.name()
                    );
                }
            }
        }
    }
    assert_eq!(
        streaming_seen,
        BTreeSet::from([
            "SyncEvents",
            "StreamGitBundle",
            "ReturnLaneBundle",
            "StreamRemoteCommandLogs",
            "FetchArtifact",
            "AttachDesktop",
        ])
    );
}

#[test]
fn list_rpcs_follow_the_collection_rule() {
    let services: Vec<_> = akort_files()
        .into_iter()
        .flat_map(|file| file.service)
        .collect();
    let mut checked = 0;
    for method in services.iter().flat_map(|service| &service.method) {
        let windowed = method.name().starts_with("List") || method.name() == "Search";
        let explicit_envelope =
            matches!(method.name(), "ListRecoveryLeads" | "ListRecoveryOutcomes");
        if !windowed || explicit_envelope {
            continue;
        }
        let request = message(method.input_type().trim_start_matches(".akort.v1."));
        assert_field(
            &request,
            "window",
            1,
            Type::Message,
            Some(".akort.v1.Window"),
        );
        let response = message(method.output_type().trim_start_matches(".akort.v1."));
        let rows = field(&response, "rows");
        assert_eq!(
            (rows.number(), rows.label()),
            (1, Label::Repeated),
            "{} rows",
            response.name()
        );
        assert_field(
            &response,
            "page",
            2,
            Type::Message,
            Some(".akort.v1.PageInfo"),
        );
        assert_field(&response, "at", 3, Type::Message, Some(".akort.v1.Cursor"));
        checked += 1;
    }
    assert_eq!(checked, 66, "windowed collection RPC inventory");

    let page_request = message("PageRequest");
    assert_field(&page_request, "page_size", 1, Type::Uint32, None);
    assert_field(&page_request, "page_token", 2, Type::String, None);
    let page_info = message("PageInfo");
    assert_field(&page_info, "next_page_token", 1, Type::String, None);
    assert_field(&page_info, "has_more", 2, Type::Bool, None);
    assert_field(&page_info, "total_count_hint", 3, Type::Uint64, None);
    assert!(field(&page_info, "total_count_hint").proto3_optional());
}

#[test]
fn receipt_commands_lead_with_command_meta() {
    let services: Vec<_> = akort_files()
        .into_iter()
        .flat_map(|file| file.service)
        .collect();
    for method in services.iter().flat_map(|service| &service.method) {
        if method.output_type() != ".akort.v1.Receipt" || method.name() == "SetAccountStatus" {
            continue;
        }
        let request = message(method.input_type().trim_start_matches(".akort.v1."));
        assert_field(
            &request,
            "meta",
            1,
            Type::Message,
            Some(".akort.v1.CommandMeta"),
        );
    }
}

#[test]
fn every_singular_enum_field_tracks_presence() {
    for message in messages() {
        for field in &message.field {
            let in_real_oneof = field.oneof_index.is_some() && !field.proto3_optional();
            if field.r#type() == Type::Enum && field.label() != Label::Repeated && !in_real_oneof {
                assert!(
                    field.proto3_optional(),
                    "{}.{} must use optional presence",
                    message.name(),
                    field.name()
                );
            }
        }
    }
}

#[test]
fn agent_state_has_exactly_seven_values_and_overlay_is_separate() {
    assert_enum(
        "AgentState",
        &[
            "AGENT_STATE_RUNNING",
            "AGENT_STATE_WAITING",
            "AGENT_STATE_NEEDS_YOU",
            "AGENT_STATE_QUEUED",
            "AGENT_STATE_DONE",
            "AGENT_STATE_FAILED",
            "AGENT_STATE_STOPPED",
        ],
    );
    let agent = message("Agent");
    assert_field(&agent, "state", 6, Type::Enum, Some(".akort.v1.AgentState"));
    assert_field(
        &agent,
        "overlay",
        7,
        Type::Message,
        Some(".akort.v1.ReconnectingOverlay"),
    );
    let overlay = message("ReconnectingOverlay");
    assert_field(
        &overlay,
        "error",
        1,
        Type::Message,
        Some(".akort.v1.ProviderError"),
    );
    assert_field(&overlay, "recovery_id", 6, Type::String, None);
}

#[test]
fn error_class_has_exactly_six_values() {
    assert_enum(
        "ErrorClass",
        &[
            "ERROR_CLASS_TRANSIENT_NETWORK",
            "ERROR_CLASS_PROVIDER_OUTAGE",
            "ERROR_CLASS_MICRO_RATE_LIMIT",
            "ERROR_CLASS_MACRO_QUOTA_EXHAUSTED",
            "ERROR_CLASS_SESSION_LOST",
            "ERROR_CLASS_FATAL_CONFIG",
        ],
    );
}

#[test]
fn recovery_contract_layout() {
    let batch = message("RecoveryBatch");
    assert_field(&batch, "recovery_id", 1, Type::String, None);
    assert_field(&batch, "revision", 2, Type::Uint64, None);
    assert_field(
        &batch,
        "created_at",
        3,
        Type::Message,
        Some(".google.protobuf.Timestamp"),
    );
    assert_field(&batch, "total_leads", 4, Type::Uint64, None);
    assert_field(&batch, "unresolved_count", 5, Type::Uint64, None);

    let leads = message("ListRecoveryLeadsResponse");
    assert_field(
        &leads,
        "leads",
        1,
        Type::Message,
        Some(".akort.v1.RecoveryLeadEntry"),
    );
    assert_field(
        &leads,
        "page_info",
        2,
        Type::Message,
        Some(".akort.v1.PageInfo"),
    );
    let resume = message("ResumeAllResponse");
    assert_field(
        &resume,
        "outcomes",
        2,
        Type::Message,
        Some(".akort.v1.RecoveryLeadOutcome"),
    );
    assert_field(&resume, "remaining_unresolved", 4, Type::Uint64, None);
    assert_field(
        &message("ListRecoveryOutcomesRequest"),
        "idempotency_key",
        2,
        Type::String,
        None,
    );
    assert_enum(
        "RecoveryOutcomeStatus",
        &[
            "RECOVERY_OUTCOME_RESUMED",
            "RECOVERY_OUTCOME_STILL_PAUSED",
            "RECOVERY_OUTCOME_FAILED_RETRYABLE",
            "RECOVERY_OUTCOME_SKIPPED",
        ],
    );
}

#[test]
fn plan_contract_layout() {
    let compact = message("CompactPlanRequest");
    assert_field(
        &compact,
        "meta",
        1,
        Type::Message,
        Some(".akort.v1.CommandMeta"),
    );
    assert_field(&compact, "milestone_id", 2, Type::String, None);
    assert_field(
        &compact,
        "selection",
        3,
        Type::Message,
        Some(".akort.v1.NodeRevisionPrecondition"),
    );
    assert_eq!(field(&compact, "selection").label(), Label::Repeated);
    assert_field(
        &compact,
        "selection_ref",
        4,
        Type::Message,
        Some(".akort.v1.Ref"),
    );
    let precondition = message("NodeRevisionPrecondition");
    assert_field(&precondition, "node_id", 1, Type::String, None);
    assert_field(&precondition, "expected_revision", 2, Type::Uint64, None);

    assert_field(&message("PlanNode"), "revision", 2, Type::Uint64, None);
    assert_enum(
        "PlanNodeKind",
        &[
            "PLAN_NODE_KIND_SEAM",
            "PLAN_NODE_KIND_LANE",
            "PLAN_NODE_KIND_BUILD",
            "PLAN_NODE_KIND_REVIEW",
            "PLAN_NODE_KIND_DECISION",
            "PLAN_NODE_KIND_HOTFIX",
        ],
    );
    assert_enum(
        "FollowUpKind",
        &[
            "FOLLOW_UP_KIND_CORRECTNESS_EDGE",
            "FOLLOW_UP_KIND_TEST_GAP",
            "FOLLOW_UP_KIND_INVARIANT",
            "FOLLOW_UP_KIND_CLEANUP",
        ],
    );
    assert_enum(
        "TriageDisposition",
        &[
            "TRIAGE_DISPOSITION_FIX_NOW",
            "TRIAGE_DISPOSITION_BOUND_LANE",
            "TRIAGE_DISPOSITION_DEFERRED",
            "TRIAGE_DISPOSITION_HOTFIX_SPAWNED",
        ],
    );
    let verdict = message("ReviewVerdict");
    assert_field(
        &verdict,
        "follow_ups",
        3,
        Type::Message,
        Some(".akort.v1.FollowUp"),
    );
    assert!(
        verdict
            .field
            .iter()
            .all(|field| field.r#type() != Type::String),
        "ReviewVerdict has no prose-only field"
    );
}

#[test]
fn routing_uses_open_keys_and_typed_policies() {
    assert_enum(
        "RouteExecutionMode",
        &[
            "ROUTE_EXECUTION_MODE_LOCAL_EXECUTION",
            "ROUTE_EXECUTION_MODE_REMOTE_INFERENCE_LOCAL_EXECUTION",
        ],
    );
    assert_enum(
        "FailbackPolicy",
        &[
            "FAILBACK_NEW_AGENTS_IMMEDIATELY",
            "FAILBACK_NEXT_TURN",
            "FAILBACK_MANUAL",
        ],
    );
    assert_enum(
        "AccountLifecycleStatus",
        &[
            "ACCOUNT_STATUS_ACTIVE",
            "ACCOUNT_STATUS_DRAINING",
            "ACCOUNT_STATUS_COOLDOWN",
            "ACCOUNT_STATUS_DISABLED",
            "ACCOUNT_STATUS_DISCONNECTED",
        ],
    );
    assert_enum(
        "AccountDrainPolicy",
        &[
            "ACCOUNT_DRAIN_KEEP_PINS",
            "ACCOUNT_DRAIN_FORCE_MIGRATE_PINS",
        ],
    );

    let route = message("RouteTarget");
    for (name, number) in [
        ("environment_id", 1),
        ("harness_key", 2),
        ("model_key", 3),
        ("pool_key", 4),
    ] {
        assert_field(&route, name, number, Type::String, None);
    }
    assert_field(
        &route,
        "execution_mode",
        6,
        Type::Enum,
        Some(".akort.v1.RouteExecutionMode"),
    );
    assert_field(&message("Pin"), "account_key", 4, Type::String, None);
    assert_field(
        &message("FallbackEntry"),
        "route",
        3,
        Type::Message,
        Some(".akort.v1.RouteTarget"),
    );
    let trigger = message("FallbackTrigger");
    assert!(field(&trigger, "on_provider_outage_after_secs").proto3_optional());

    let set_status = message("SetAccountStatusRequest");
    assert_field(&set_status, "harness_id", 1, Type::String, None);
    assert_field(&set_status, "account_id", 2, Type::String, None);
    assert_field(
        &set_status,
        "status",
        3,
        Type::Enum,
        Some(".akort.v1.AccountLifecycleStatus"),
    );
    assert_field(
        &set_status,
        "drain_policy",
        4,
        Type::Enum,
        Some(".akort.v1.AccountDrainPolicy"),
    );
    assert_field(&set_status, "idempotency_key", 5, Type::String, None);
}

#[test]
fn set_mcp_server_carries_a_typed_config_whose_values_are_plain_or_secret_refs() {
    let set = message("SetMcpServerRequest");
    assert_field(
        &set,
        "config",
        4,
        Type::Message,
        Some(".akort.v1.McpServerConfig"),
    );
    let value = message("ConfigValue");
    assert_eq!(value.oneof_decl.len(), 1);
    assert_field(&value, "plain", 1, Type::String, None);
    assert_field(&value, "secret_ref", 2, Type::String, None);
    let config = message("McpServerConfig");
    assert_eq!(config.oneof_decl.len(), 1);
    assert_field(
        &config,
        "stdio",
        1,
        Type::Message,
        Some(".akort.v1.McpStdioTransport"),
    );
    assert_field(
        &config,
        "http",
        2,
        Type::Message,
        Some(".akort.v1.McpHttpTransport"),
    );
    assert_field(&config, "allowed_roles", 3, Type::String, None);
    assert_field(&config, "require_tool_approval", 4, Type::Bool, None);
    let stdio = message("McpStdioTransport");
    assert_field(&stdio, "command", 1, Type::String, None);
    assert_field(
        &stdio,
        "args",
        2,
        Type::Message,
        Some(".akort.v1.ConfigValue"),
    );
    assert_field(&stdio, "env", 3, Type::Message, None);
    let http = message("McpHttpTransport");
    assert_field(&http, "url", 1, Type::String, None);
    assert_field(&http, "headers", 2, Type::Message, None);
}

#[test]
fn no_closed_provider_enum_exists() {
    const BRANDS: [&str; 12] = [
        "CLAUDE",
        "ANTHROPIC",
        "CODEX",
        "OPENAI",
        "ANTIGRAVITY",
        "OPENCODE",
        "GEMINI",
        "CURSOR",
        "GROK",
        "VLLM",
        "OLLAMA",
        "QWEN",
    ];
    for file in akort_files() {
        let nested = file
            .message_type
            .iter()
            .flat_map(|message| message.enum_type.iter());
        for enumeration in file.enum_type.iter().chain(nested) {
            let name = enumeration.name().to_ascii_uppercase();
            assert!(
                !(name.contains("PROVIDER") || name.contains("VENDOR")),
                "provider enum {}",
                enumeration.name()
            );
            for value in &enumeration.value {
                assert!(
                    !BRANDS.iter().any(|brand| value.name().contains(brand)),
                    "{} names a provider",
                    value.name()
                );
            }
        }
    }
}

#[test]
fn sync_events_frames_scope_by_interest_and_generation() {
    for name in [
        "SubscribeRequest",
        "SubscribeReady",
        "DeltaFrame",
        "GapFrame",
        "CaughtUpFrame",
        "AckFrame",
        "Close",
    ] {
        let frame = message(name);
        field(&frame, "interest_id");
        assert_eq!(
            field(&frame, "generation").r#type(),
            Type::Uint64,
            "{name}.generation"
        );
    }
    let client = message("ClientFrame");
    assert_eq!(client.oneof_decl.len(), 1);
    assert_eq!(client.field.len(), 3);
    let server = message("ServerFrame");
    assert_eq!(server.oneof_decl.len(), 1);
    assert_eq!(server.field.len(), 4);
}

#[test]
fn unknown_enum_values_round_trip_without_becoming_valid() {
    let agent = v1::Agent {
        state: Some(42),
        ..Default::default()
    };
    let decoded = v1::Agent::decode(agent.encode_to_vec().as_slice()).expect("decodes");
    assert_eq!(decoded.state, Some(42));
    assert_eq!(
        akort_proto::require_enum::<v1::AgentState>("Agent.state", decoded.state),
        Err(ConversionError::UnknownEnum {
            field: "Agent.state",
            value: 42
        })
    );
    assert_eq!(
        akort_proto::require_enum::<v1::AgentState>("Agent.state", None),
        Err(ConversionError::Missing {
            field: "Agent.state"
        })
    );
    assert_eq!(
        akort_proto::require_enum::<v1::AgentState>("Agent.state", Some(0)),
        Ok(v1::AgentState::Running)
    );
    assert_eq!(
        akort_proto::optional_enum::<v1::TriageDisposition>("Finding.disposition", None),
        Ok(None)
    );
}

#[test]
fn checked_id_and_time_conversions() {
    let request_id = akort_proto::new_request_id();
    assert_eq!(
        akort_proto::parse_request_id("id", &request_id)
            .unwrap()
            .get_version_num(),
        7
    );
    assert!(akort_proto::parse_request_id("id", "6f1c1f5e-2f0e-4b6a-9a3e-2b8e1c0d4f11").is_err());
    assert!(akort_proto::parse_request_id("id", "").is_err());

    let now = chrono::DateTime::from_timestamp(1_765_620_000, 123_456_789).unwrap();
    let timestamp = akort_proto::utc_to_timestamp(now);
    assert_eq!(akort_proto::timestamp_to_utc("at", &timestamp), Ok(now));
    let invalid = prost_types::Timestamp {
        seconds: 0,
        nanos: 1_000_000_000,
    };
    assert!(akort_proto::timestamp_to_utc("at", &invalid).is_err());
}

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
    assert_field(&plan_node, "title", 15, Type::String, None);
    assert!(field(&plan_node, "title").proto3_optional());

    let pr = message("PullRequest");
    assert_field(&pr, "watched", 13, Type::Bool, None);
    assert_field(&pr, "approved_head_sha", 14, Type::String, None);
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
    assert_enum_numbers(
        "StagePurpose",
        &[
            ("STAGE_PURPOSE_MESSAGE_BODY", 0),
            ("STAGE_PURPOSE_PLAN_COMPACT_SELECTION", 1),
            ("STAGE_PURPOSE_REVIEW_VERDICT", 2),
            ("STAGE_PURPOSE_FILE_GRANT_PATHS", 3),
            ("STAGE_PURPOSE_FALLBACK_CHAIN", 4),
            ("STAGE_PURPOSE_RUN_SELECTION", 5),
            ("STAGE_PURPOSE_CONFIG", 7),
        ],
    );
    assert_enum_numbers(
        "HandoffState",
        &[
            ("HANDOFF_STATE_PREPARING", 0),
            ("HANDOFF_STATE_FENCED", 1),
            ("HANDOFF_STATE_FAILED", 3),
        ],
    );
    assert_enum_numbers(
        "LandingStageKind",
        &[
            ("LANDING_STAGE_KIND_VERIFY", 0),
            ("LANDING_STAGE_KIND_MERGE", 1),
            ("LANDING_STAGE_KIND_CLEANUP", 3),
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
    assert_field(&dev_id, "ed25519_pub", 5, Type::Bytes, None);
    assert_field(&dev_id, "x25519_pub", 6, Type::Bytes, None);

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
        10,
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
    assert_field(&plan_node, "evidence_revision", 16, Type::Uint64, None);
    assert_field(&plan_node, "ownership_version", 17, Type::Uint64, None);
    assert_field(&plan_node, "requires_pr", 18, Type::Bool, None);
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
    assert!(message("PlanNode").field.iter().all(|f| f.number() <= 18));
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
    for (name, phase) in [("AcquireLeaseRequest", 5), ("Lease", 9), ("Waiter", 8)] {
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
        11,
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

fn assert_repeated(
    message: &DescriptorProto,
    name: &str,
    number: i32,
    kind: Type,
    type_name: Option<&str>,
) {
    assert_field(message, name, number, kind, type_name);
    assert_eq!(
        field(message, name).label(),
        Label::Repeated,
        "{}.{name} repeated",
        message.name()
    );
}

#[test]
fn wave4_rich_transcript_and_artifact_fetch() {
    let attachment = message("Attachment");
    assert_field(&attachment, "id", 1, Type::String, None);
    assert_field(&attachment, "media_type", 2, Type::String, None);
    assert_field(&attachment, "byte_size", 3, Type::Uint64, None);
    assert_field(&attachment, "sha256", 4, Type::String, None);
    assert_field(&attachment, "name", 5, Type::String, None);
    assert_field(&attachment, "width", 6, Type::Uint32, None);
    assert_field(&attachment, "height", 7, Type::Uint32, None);
    assert!(field(&attachment, "width").proto3_optional());
    assert!(field(&attachment, "height").proto3_optional());
    assert_field(
        &attachment,
        "artifact",
        8,
        Type::Message,
        Some(".akort.v1.Ref"),
    );
    assert!(
        attachment.field.iter().all(|f| f.r#type() != Type::Bytes),
        "attachment bytes are never inline"
    );
    assert_repeated(
        &message("TranscriptItem"),
        "attachments",
        14,
        Type::Message,
        Some(".akort.v1.Attachment"),
    );
    assert_field(
        &message("TranscriptItem"),
        "evidence",
        12,
        Type::Message,
        Some(".akort.v1.Ref"),
    );

    let fetch = message("FetchArtifactRequest");
    assert_field(&fetch, "target", 1, Type::Message, Some(".akort.v1.Target"));
    assert_field(&fetch, "artifact_id", 2, Type::String, None);
    assert_field(&fetch, "expected_sha256", 3, Type::String, None);
    assert_field(&fetch, "offset", 4, Type::Uint64, None);
    let chunk = message("ArtifactChunk");
    assert_field(&chunk, "offset", 1, Type::Uint64, None);
    assert_field(&chunk, "data", 2, Type::Bytes, None);
    assert_field(&chunk, "final_chunk", 3, Type::Bool, None);
    assert_field(&chunk, "total_bytes", 4, Type::Uint64, None);
    assert_field(&chunk, "sha256", 5, Type::String, None);

    let bounds = message("TranscriptReadBounds");
    assert_field(&bounds, "after_ordinal", 1, Type::Uint64, None);
    assert_field(&bounds, "tail", 2, Type::Uint32, None);
    assert_eq!(field(&bounds, "after_ordinal").oneof_index, Some(0));
    assert_eq!(field(&bounds, "tail").oneof_index, Some(0));
    assert_field(&bounds, "max_tokens", 3, Type::Uint32, None);
    assert_field(&bounds, "max_items", 4, Type::Uint32, None);
    assert_field(
        &message("ListTranscriptRequest"),
        "bounds",
        2,
        Type::Message,
        Some(".akort.v1.TranscriptReadBounds"),
    );
    let transcript = message("ListTranscriptResponse");
    assert_field(&transcript, "next_after_ordinal", 4, Type::Uint64, None);
    assert!(field(&transcript, "next_after_ordinal").proto3_optional());

    assert_rpc(
        "MissionService",
        "ListThreadReadGrants",
        "ListThreadReadGrantsRequest",
        "ListThreadReadGrantsResponse",
    );
    assert_rpc(
        "MissionService",
        "CreateThreadReadGrant",
        "CreateThreadReadGrantRequest",
        "Receipt",
    );
    assert_rpc(
        "MissionService",
        "RevokeThreadReadGrant",
        "RevokeThreadReadGrantRequest",
        "Receipt",
    );
    let grant = message("ThreadReadGrant");
    assert_field(&grant, "ref", 1, Type::Message, Some(".akort.v1.Ref"));
    assert_field(&grant, "thread_id", 2, Type::String, None);
    assert_field(&grant, "grantee_id", 3, Type::String, None);
    assert_field(&grant, "granted_by", 4, Type::String, None);
    assert_field(
        &grant,
        "created_at",
        5,
        Type::Message,
        Some(".google.protobuf.Timestamp"),
    );
    assert_field(
        &grant,
        "revoked_at",
        6,
        Type::Message,
        Some(".google.protobuf.Timestamp"),
    );
    assert_field(
        &grant,
        "grantee_kind",
        7,
        Type::Enum,
        Some(".akort.v1.ThreadReadGranteeKind"),
    );
    assert_field(&grant, "mission_id", 8, Type::String, None);
    assert_field(&grant, "revoked_by", 9, Type::String, None);
    assert!(field(&grant, "revoked_by").proto3_optional());
    assert_enum(
        "ThreadReadGranteeKind",
        &[
            "THREAD_READ_GRANTEE_KIND_PRINCIPAL",
            "THREAD_READ_GRANTEE_KIND_AGENT",
        ],
    );
    let create = message("CreateThreadReadGrantRequest");
    assert_field(&create, "thread_id", 2, Type::String, None);
    assert_field(&create, "grantee_id", 3, Type::String, None);
    assert_field(
        &create,
        "grantee_kind",
        4,
        Type::Enum,
        Some(".akort.v1.ThreadReadGranteeKind"),
    );
    assert_field(
        &message("RevokeThreadReadGrantRequest"),
        "grant_id",
        2,
        Type::String,
        None,
    );
}

#[test]
fn wave4_design_gate_and_adoption() {
    for (method, input, output) in [
        ("AdoptAgent", "AdoptAgentRequest", "Receipt"),
        ("AttachDesign", "AttachDesignRequest", "Receipt"),
        ("GetDesignGate", "Target", "DesignGate"),
        ("ApproveDesign", "ApproveDesignRequest", "Receipt"),
        ("ReviseDesign", "ReviseDesignRequest", "Receipt"),
        ("WaiveDesignGate", "WaiveDesignGateRequest", "Receipt"),
    ] {
        assert_rpc("PlanService", method, input, output);
    }
    assert_enum(
        "DesignGateState",
        &[
            "DESIGN_GATE_STATE_PENDING",
            "DESIGN_GATE_STATE_APPROVED",
            "DESIGN_GATE_STATE_REVISE",
            "DESIGN_GATE_STATE_WAIVED",
        ],
    );
    let artifact = message("DesignArtifact");
    assert_field(&artifact, "ref", 1, Type::Message, Some(".akort.v1.Ref"));
    assert_field(&artifact, "plan_id", 2, Type::String, None);
    assert_field(&artifact, "node_id", 3, Type::String, None);
    assert_field(&artifact, "path", 4, Type::String, None);
    assert_field(&artifact, "external_ref", 5, Type::String, None);
    assert_eq!(field(&artifact, "path").oneof_index, Some(0));
    assert_eq!(field(&artifact, "external_ref").oneof_index, Some(0));
    assert_field(&artifact, "content_digest", 6, Type::String, None);
    assert_field(&artifact, "revision", 7, Type::Uint64, None);
    let gate = message("DesignGate");
    assert_field(&gate, "target", 1, Type::Message, Some(".akort.v1.Target"));
    assert_field(
        &gate,
        "state",
        2,
        Type::Enum,
        Some(".akort.v1.DesignGateState"),
    );
    assert_field(
        &gate,
        "artifact",
        3,
        Type::Message,
        Some(".akort.v1.DesignArtifact"),
    );
    assert_field(&gate, "decided_by", 4, Type::String, None);
    assert_field(&gate, "reason", 5, Type::String, None);
    assert_field(
        &gate,
        "decided_at",
        6,
        Type::Message,
        Some(".google.protobuf.Timestamp"),
    );
    let attach = message("AttachDesignRequest");
    assert_field(&attach, "path", 2, Type::String, None);
    assert_field(&attach, "external_ref", 3, Type::String, None);
    assert_field(&attach, "content_digest", 4, Type::String, None);
    let approve = message("ApproveDesignRequest");
    assert_field(&approve, "artifact_revision", 2, Type::Uint64, None);
    assert_field(&approve, "content_digest", 3, Type::String, None);
    let revise = message("ReviseDesignRequest");
    assert_field(&revise, "artifact_revision", 2, Type::Uint64, None);
    assert_field(&revise, "feedback", 3, Type::String, None);
    assert_field(
        &message("WaiveDesignGateRequest"),
        "reason",
        2,
        Type::String,
        None,
    );

    assert_field(
        &message("AdoptAgentRequest"),
        "agent_id",
        2,
        Type::String,
        None,
    );
    let adoption = message("PlanAdoption");
    assert_field(&adoption, "agent_id", 1, Type::String, None);
    assert_field(&adoption, "node_id", 2, Type::String, None);
    assert_field(&adoption, "adopted_at_sha", 3, Type::String, None);
    assert_field(
        &adoption,
        "dirty_snapshot_ref",
        4,
        Type::Message,
        Some(".akort.v1.Ref"),
    );
    assert_field(
        &adoption,
        "adopted_at",
        5,
        Type::Message,
        Some(".google.protobuf.Timestamp"),
    );
    let inspection = message("LaneInspection");
    assert_field(
        &inspection,
        "adoption",
        10,
        Type::Message,
        Some(".akort.v1.PlanAdoption"),
    );
    assert_field(
        &inspection,
        "attestation",
        11,
        Type::Message,
        Some(".akort.v1.LaneAttestation"),
    );
    assert!(message("PlanNode").field.iter().all(|f| f.number() <= 18));
}

#[test]
fn wave4_red_before_green_mirrors_the_witness_columns() {
    let red = message("RedBeforeGreen");
    let expected = [
        ("test_command", 1, Type::String),
        ("test_ids", 2, Type::String),
        ("red_at_sha", 3, Type::String),
        ("red_exit_code", 4, Type::Int32),
        ("red_output_digest", 5, Type::String),
        ("red_excerpt", 6, Type::String),
        ("green_at_sha", 7, Type::String),
        ("green_exit_code", 8, Type::Int32),
        ("green_output_digest", 9, Type::String),
        ("green_excerpt", 10, Type::String),
    ];
    assert_eq!(red.field.len(), expected.len());
    for (name, number, kind) in expected {
        assert_field(&red, name, number, kind, None);
    }
    assert_eq!(field(&red, "test_ids").label(), Label::Repeated);
    let attestation = message("LaneAttestation");
    let expected = [
        ("head_sha", 1, Type::String),
        ("diffstat", 2, Type::String),
        ("tests_passed", 3, Type::Uint64),
        ("tests_failed", 4, Type::Uint64),
        ("recorded_at", 5, Type::Message),
        ("red_before_green", 6, Type::Message),
    ];
    assert_eq!(attestation.field.len(), expected.len());
    for (name, number, kind) in expected {
        assert_field(&attestation, name, number, kind, None);
    }
    assert_eq!(
        field(&attestation, "red_before_green").type_name(),
        ".akort.v1.RedBeforeGreen"
    );
    assert_field(
        &message("MarkDoneRequest"),
        "attestation",
        2,
        Type::Message,
        Some(".akort.v1.LaneAttestation"),
    );
    assert_field(
        &message("GuideEntry"),
        "red_before_green",
        7,
        Type::Message,
        Some(".akort.v1.RedBeforeGreen"),
    );
}

#[test]
fn wave4_model_governance_and_account_sources() {
    assert_rpc(
        "RoutingService",
        "GetModelApprovalPolicy",
        "GetModelApprovalPolicyRequest",
        "ModelApprovalPolicy",
    );
    assert_rpc(
        "RoutingService",
        "SetModelApprovalPolicy",
        "SetModelApprovalPolicyRequest",
        "Receipt",
    );
    assert_rpc(
        "RoutingService",
        "ApproveModel",
        "ApproveModelRequest",
        "Receipt",
    );
    assert_rpc("RoutingService", "DenyModel", "DenyModelRequest", "Receipt");
    let policy = message("ModelApprovalPolicy");
    assert_field(&policy, "role_key", 1, Type::String, None);
    assert_field(&policy, "model_key", 2, Type::String, None);
    for key in ["role_key", "model_key"] {
        assert_eq!(
            field(&policy, key).oneof_index,
            None,
            "policies are keyed by (role, model)"
        );
    }
    let get = message("GetModelApprovalPolicyRequest");
    assert_field(&get, "target", 1, Type::Message, Some(".akort.v1.Target"));
    assert_field(&get, "role_key", 2, Type::String, None);
    assert_field(&get, "model_key", 3, Type::String, None);
    assert_field(&policy, "require_owner_approval", 3, Type::Bool, None);
    assert_field(&policy, "min_remaining_quota_pct", 4, Type::Uint32, None);
    assert!(field(&policy, "min_remaining_quota_pct").proto3_optional());
    assert_field(&policy, "policy_revision", 5, Type::Uint64, None);
    let binding = message("ModelApprovalBinding");
    for (name, number, kind) in [
        ("route_spec", 1, Type::String),
        ("selected_model", 2, Type::String),
        ("reasoning_effort", 3, Type::String),
        ("account_id", 4, Type::String),
        ("account_generation", 5, Type::Uint64),
        ("policy_revision", 6, Type::Uint64),
        ("role_key", 7, Type::String),
    ] {
        assert_field(&binding, name, number, kind, None);
    }
    let body = message("ModelApprovalBody");
    assert_field(&body, "role_key", 1, Type::String, None);
    assert_field(&body, "primary_model", 2, Type::String, None);
    assert_field(
        &body,
        "binding",
        3,
        Type::Message,
        Some(".akort.v1.ModelApprovalBinding"),
    );
    let request = message("OwnerRequest");
    assert_field(
        &request,
        "model_approval",
        17,
        Type::Message,
        Some(".akort.v1.ModelApprovalBody"),
    );
    assert_field(
        &request,
        "browser_origin",
        18,
        Type::Message,
        Some(".akort.v1.BrowserOriginApprovalBody"),
    );
    assert_eq!(
        field(&request, "model_approval").oneof_index,
        field(&request, "decision").oneof_index
    );
    assert_eq!(
        field(&request, "browser_origin").oneof_index,
        field(&request, "decision").oneof_index
    );
    let approve = message("ApproveModelRequest");
    assert_field(&approve, "request_id", 2, Type::String, None);
    assert_field(
        &approve,
        "binding",
        3,
        Type::Message,
        Some(".akort.v1.ModelApprovalBinding"),
    );
    assert_field(
        &message("DenyModelRequest"),
        "request_id",
        2,
        Type::String,
        None,
    );
    assert_field(
        &message("SetModelApprovalPolicyRequest"),
        "policy",
        2,
        Type::Message,
        Some(".akort.v1.ModelApprovalPolicy"),
    );

    for (method, input, output) in [
        (
            "ListAccountSources",
            "ListAccountSourcesRequest",
            "ListAccountSourcesResponse",
        ),
        ("AddAccountSource", "AddAccountSourceRequest", "Receipt"),
        (
            "UpdateAccountSource",
            "UpdateAccountSourceRequest",
            "Receipt",
        ),
        (
            "RemoveAccountSource",
            "RemoveAccountSourceRequest",
            "Receipt",
        ),
        (
            "ReorderAccountSources",
            "ReorderAccountSourcesRequest",
            "Receipt",
        ),
    ] {
        assert_rpc("RoutingService", method, input, output);
    }
    assert_enum(
        "AccountSourceKind",
        &[
            "ACCOUNT_SOURCE_KIND_LOCAL",
            "ACCOUNT_SOURCE_KIND_CLIPROXY",
            "ACCOUNT_SOURCE_KIND_CUSTOM",
        ],
    );
    let source = message("AccountSource");
    for (name, number, kind) in [
        ("ref", 1, Type::Message),
        ("kind", 2, Type::Enum),
        ("harness_key", 3, Type::String),
        ("label", 4, Type::String),
        ("priority", 5, Type::Uint32),
        ("enabled", 6, Type::Bool),
        ("base_url", 7, Type::String),
        ("secret_ref", 8, Type::String),
        ("upstream_identity", 9, Type::String),
        ("refresh_owner", 10, Type::Enum),
        ("home_path", 11, Type::String),
        ("generation", 12, Type::Uint64),
    ] {
        assert_field(&source, name, number, kind, None);
    }
    assert_eq!(
        source.field.len(),
        12,
        "AccountSource carries secret refs only, never raw keys"
    );
    assert_enum(
        "AccountRefreshOwner",
        &[
            "ACCOUNT_REFRESH_OWNER_LOCAL_HARNESS",
            "ACCOUNT_REFRESH_OWNER_CLIPROXY",
            "ACCOUNT_REFRESH_OWNER_NONE",
        ],
    );
    assert_field(
        &message("AddAccountSourceRequest"),
        "source",
        2,
        Type::Message,
        Some(".akort.v1.AccountSource"),
    );
    assert_field(
        &message("UpdateAccountSourceRequest"),
        "source",
        2,
        Type::Message,
        Some(".akort.v1.AccountSource"),
    );
    assert_field(
        &message("RemoveAccountSourceRequest"),
        "source_id",
        2,
        Type::String,
        None,
    );
    let reorder = message("ReorderAccountSourcesRequest");
    assert_field(&reorder, "harness_key", 2, Type::String, None);
    assert_repeated(&reorder, "source_ids", 3, Type::String, None);
}

type FieldLayout = (&'static str, i32, Type, Option<&'static str>);

#[test]
fn account_sources_carry_provider_descriptors_and_local_logins() {
    const NONE: Option<&str> = None;
    let layouts: [(&str, &[FieldLayout]); 9] = [
        (
            "ListAccountSourcesRequest",
            &[
                ("window", 1, Type::Message, Some(".akort.v1.Window")),
                ("scan_local_logins", 2, Type::Bool, NONE),
            ],
        ),
        (
            "ListAccountSourcesResponse",
            &[
                ("rows", 1, Type::Message, Some(".akort.v1.AccountSource")),
                ("page", 2, Type::Message, Some(".akort.v1.PageInfo")),
                ("at", 3, Type::Message, Some(".akort.v1.Cursor")),
                ("accounts_root", 4, Type::String, NONE),
                (
                    "providers",
                    5,
                    Type::Message,
                    Some(".akort.v1.ProviderDescriptor"),
                ),
                (
                    "local_logins",
                    6,
                    Type::Message,
                    Some(".akort.v1.LocalLoginScan"),
                ),
            ],
        ),
        (
            "ProviderBadge",
            &[
                ("letters", 1, Type::String, NONE),
                ("fill_rgb", 2, Type::Uint32, NONE),
                ("edge_rgb", 3, Type::Uint32, NONE),
                ("text_rgb", 4, Type::Uint32, NONE),
            ],
        ),
        (
            "ProviderHooks",
            &[
                ("auth_import", 1, Type::Bool, NONE),
                ("identity", 2, Type::Bool, NONE),
                ("browser_login", 3, Type::Bool, NONE),
                ("endpoint", 4, Type::Bool, NONE),
                ("isolated_home", 5, Type::Bool, NONE),
                ("endpoint_accepts_stored_key", 6, Type::Bool, NONE),
                ("login_paste_code", 7, Type::Bool, NONE),
            ],
        ),
        (
            "ProviderDescriptor",
            &[
                ("provider_key", 1, Type::String, NONE),
                ("harness_key", 2, Type::String, NONE),
                ("label", 3, Type::String, NONE),
                ("account_label", 4, Type::String, NONE),
                ("subscription", 5, Type::String, NONE),
                ("terminal_command", 6, Type::String, NONE),
                ("badge", 7, Type::Message, Some(".akort.v1.ProviderBadge")),
                ("hooks", 8, Type::Message, Some(".akort.v1.ProviderHooks")),
                (
                    "turn_support",
                    9,
                    Type::Message,
                    Some(".akort.v1.Capability"),
                ),
                ("login_blocker", 10, Type::String, NONE),
            ],
        ),
        (
            "DetectedLoginKey",
            &[
                ("key", 1, Type::String, NONE),
                (
                    "strength",
                    2,
                    Type::Enum,
                    Some(".akort.v1.LoginKeyStrength"),
                ),
            ],
        ),
        (
            "DetectedLogin",
            &[
                ("provider_key", 1, Type::String, NONE),
                ("source_path", 2, Type::String, NONE),
                ("keys", 3, Type::Message, Some(".akort.v1.DetectedLoginKey")),
            ],
        ),
        (
            "LocalLoginIssue",
            &[
                ("provider_key", 1, Type::String, NONE),
                ("source_path", 2, Type::String, NONE),
                ("reason", 3, Type::String, NONE),
                ("uncopyable", 4, Type::Bool, NONE),
            ],
        ),
        (
            "LocalLoginScan",
            &[
                ("logins", 1, Type::Message, Some(".akort.v1.DetectedLogin")),
                (
                    "issues",
                    2,
                    Type::Message,
                    Some(".akort.v1.LocalLoginIssue"),
                ),
            ],
        ),
    ];
    for (name, fields) in layouts {
        let message = message(name);
        assert_eq!(message.field.len(), fields.len(), "{name} field count");
        for (field, number, kind, type_name) in fields {
            assert_field(&message, field, *number, *kind, *type_name);
        }
    }
    for (name, repeated) in [
        ("ListAccountSourcesResponse", "providers"),
        ("ProviderDescriptor", "turn_support"),
        ("DetectedLogin", "keys"),
        ("LocalLoginScan", "logins"),
        ("LocalLoginScan", "issues"),
    ] {
        let message = message(name);
        assert_eq!(
            field(&message, repeated).label(),
            Label::Repeated,
            "{name}.{repeated} repeated"
        );
    }
    assert_enum(
        "LoginKeyStrength",
        &[
            "LOGIN_KEY_STRENGTH_ACCOUNT",
            "LOGIN_KEY_STRENGTH_API_KEY",
            "LOGIN_KEY_STRENGTH_TOKEN",
        ],
    );
}

#[test]
fn wave4_browser_extension_contract() {
    for (method, input, output) in [
        (
            "ListTabBindings",
            "ListTabBindingsRequest",
            "ListTabBindingsResponse",
        ),
        ("BindTab", "BindTabRequest", "Receipt"),
        ("UnbindTab", "UnbindTabRequest", "Receipt"),
        (
            "InvokeBrowserTool",
            "BrowserToolRequest",
            "BrowserToolResponse",
        ),
    ] {
        assert_rpc("BrowserService", method, input, output);
    }
    assert_enum(
        "BrowserTool",
        &[
            "BROWSER_TOOL_TABS_CONTEXT",
            "BROWSER_TOOL_TABS_CREATE",
            "BROWSER_TOOL_NAVIGATE",
            "BROWSER_TOOL_RESIZE_WINDOW",
            "BROWSER_TOOL_READ_PAGE",
            "BROWSER_TOOL_FIND",
            "BROWSER_TOOL_GET_PAGE_TEXT",
            "BROWSER_TOOL_SCREENSHOT",
            "BROWSER_TOOL_COMPUTER",
            "BROWSER_TOOL_FORM_INPUT",
            "BROWSER_TOOL_JAVASCRIPT_TOOL",
            "BROWSER_TOOL_UPLOAD_IMAGE",
            "BROWSER_TOOL_READ_CONSOLE_MESSAGES",
            "BROWSER_TOOL_READ_NETWORK_REQUESTS",
            "BROWSER_TOOL_CLIP_CAPTURE",
            "BROWSER_TOOL_GIF_CAPTURE",
        ],
    );
    let binding = message("BrowserTabBinding");
    for (name, number, kind) in [
        ("ref", 1, Type::Message),
        ("actor_id", 2, Type::String),
        ("mission_id", 3, Type::String),
        ("profile_id", 4, Type::String),
        ("tab_id", 5, Type::String),
        ("frame_id", 6, Type::String),
        ("document_id", 7, Type::String),
        ("origin", 8, Type::String),
        ("attachment", 9, Type::Enum),
        ("external_origin_approval", 10, Type::Enum),
    ] {
        assert_field(&binding, name, number, kind, None);
    }
    assert_enum(
        "BrowserTabAttachment",
        &[
            "BROWSER_TAB_ATTACHMENT_AKORT_TAB_GROUP",
            "BROWSER_TAB_ATTACHMENT_USER_ATTACHED",
        ],
    );
    assert_enum(
        "ExternalOriginApproval",
        &[
            "EXTERNAL_ORIGIN_APPROVAL_NOT_REQUIRED",
            "EXTERNAL_ORIGIN_APPROVAL_PENDING",
            "EXTERNAL_ORIGIN_APPROVAL_APPROVED",
            "EXTERNAL_ORIGIN_APPROVAL_DENIED",
        ],
    );
    assert_field(
        &message("BindTabRequest"),
        "binding",
        2,
        Type::Message,
        Some(".akort.v1.BrowserTabBinding"),
    );
    assert_field(
        &message("UnbindTabRequest"),
        "binding_id",
        2,
        Type::String,
        None,
    );
    let request = message("BrowserToolRequest");
    assert_field(
        &request,
        "target",
        1,
        Type::Message,
        Some(".akort.v1.Target"),
    );
    assert_field(&request, "call_id", 2, Type::String, None);
    assert_field(
        &request,
        "tool",
        3,
        Type::Enum,
        Some(".akort.v1.BrowserTool"),
    );
    assert_field(
        &request,
        "binding",
        4,
        Type::Message,
        Some(".akort.v1.BrowserTabBinding"),
    );
    assert_field(&request, "arguments_json", 5, Type::String, None);
    let response = message("BrowserToolResponse");
    assert_field(&response, "call_id", 1, Type::String, None);
    assert_field(&response, "result_json", 2, Type::String, None);
    assert_field(
        &response,
        "error",
        3,
        Type::Message,
        Some(".akort.v1.BrowserToolError"),
    );
    assert_field(
        &response,
        "approval_request",
        4,
        Type::Message,
        Some(".akort.v1.Ref"),
    );
    for name in ["result_json", "error", "approval_request"] {
        assert_eq!(
            field(&response, name).oneof_index,
            Some(0),
            "{name} in outcome"
        );
    }
    assert_repeated(
        &response,
        "attachments",
        5,
        Type::Message,
        Some(".akort.v1.Attachment"),
    );
    let approval = message("BrowserOriginApprovalBody");
    assert_field(
        &approval,
        "binding",
        1,
        Type::Message,
        Some(".akort.v1.BrowserTabBinding"),
    );
    assert_field(
        &approval,
        "tool",
        2,
        Type::Enum,
        Some(".akort.v1.BrowserTool"),
    );
    assert_field(&approval, "target_origin", 3, Type::String, None);
    assert_field(&approval, "summary", 4, Type::String, None);
}

#[test]
fn action_prompt_owner_request_contract() {
    let request = message("OwnerRequest");
    assert_field(
        &request,
        "action_prompt",
        19,
        Type::Message,
        Some(".akort.v1.ActionPromptBody"),
    );
    assert_eq!(
        field(&request, "action_prompt").oneof_index,
        field(&request, "decision").oneof_index
    );

    let body = message("ActionPromptBody");
    assert_field(&body, "dedup_key", 1, Type::String, None);
    assert_field(&body, "category", 2, Type::String, None);
    assert_field(
        &body,
        "severity",
        3,
        Type::Enum,
        Some(".akort.v1.PromptSeverity"),
    );
    assert!(field(&body, "severity").proto3_optional());
    assert_field(
        &body,
        "surface",
        4,
        Type::Enum,
        Some(".akort.v1.PromptSurface"),
    );
    assert!(field(&body, "surface").proto3_optional());
    assert_field(&body, "title", 5, Type::String, None);
    assert_field(&body, "body", 6, Type::String, None);
    assert_repeated(
        &body,
        "details",
        7,
        Type::Message,
        Some(".akort.v1.PromptDetail"),
    );
    assert_repeated(
        &body,
        "actions",
        8,
        Type::Message,
        Some(".akort.v1.PromptAction"),
    );

    let detail = message("PromptDetail");
    assert_field(&detail, "label", 1, Type::String, None);
    assert_field(&detail, "value", 2, Type::String, None);
    assert_field(&detail, "monospace", 3, Type::Bool, None);

    let action = message("PromptAction");
    assert_field(&action, "action_id", 1, Type::String, None);
    assert_field(&action, "label", 2, Type::String, None);
    assert_field(
        &action,
        "style",
        3,
        Type::Enum,
        Some(".akort.v1.PromptActionStyle"),
    );
    assert!(field(&action, "style").proto3_optional());
    assert_field(&action, "resolve", 4, Type::Bool, None);
    assert_field(&action, "navigate_route", 5, Type::String, None);
    assert_field(&action, "open_doc_url", 6, Type::String, None);
    assert_field(&action, "keeps_open", 7, Type::Bool, None);
    let behavior_idx = field(&action, "resolve").oneof_index;
    assert_eq!(field(&action, "navigate_route").oneof_index, behavior_idx);
    assert_eq!(field(&action, "open_doc_url").oneof_index, behavior_idx);
}

#[test]
fn wave4_not_served_commands_already_exist() {
    for (method, input) in [
        ("PreviewImport", "PreviewImportRequest"),
        ("StageImport", "StageImportRequest"),
        ("CommitImport", "CommitImportRequest"),
        ("CancelImport", "CancelImportRequest"),
        ("RemoveImport", "RemoveImportRequest"),
    ] {
        assert_rpc("MissionService", method, input, "Receipt");
    }
    assert_rpc("PrService", "UnlinkPr", "UnlinkPrRequest", "Receipt");
    assert_rpc(
        "PrService",
        "WithdrawMerge",
        "WithdrawMergeRequest",
        "Receipt",
    );
    assert_rpc(
        "PrService",
        "GenerateGuide",
        "GenerateGuideRequest",
        "Receipt",
    );
}

#[test]
fn wave4_update_contract() {
    for (method, input, output) in [
        ("GetUpdateStatus", "GetUpdateStatusRequest", "UpdateStatus"),
        ("CheckForUpdate", "CheckForUpdateRequest", "Receipt"),
        ("StageUpdate", "StageUpdateRequest", "Receipt"),
        ("ApplyUpdate", "ApplyUpdateRequest", "Receipt"),
        ("CancelUpdate", "CancelUpdateRequest", "Receipt"),
        ("SetUpdatePolicy", "SetUpdatePolicyRequest", "Receipt"),
    ] {
        assert_rpc("UpdateService", method, input, output);
    }
    assert_enum(
        "UpdatePhase",
        &[
            "UPDATE_PHASE_IDLE",
            "UPDATE_PHASE_CHECKING",
            "UPDATE_PHASE_AVAILABLE",
            "UPDATE_PHASE_STAGING",
            "UPDATE_PHASE_STAGED",
            "UPDATE_PHASE_DRAINING",
            "UPDATE_PHASE_APPLYING",
            "UPDATE_PHASE_ROLLED_BACK",
            "UPDATE_PHASE_FAILED",
        ],
    );
    assert_enum(
        "UpdateApplyTarget",
        &[
            "UPDATE_APPLY_TARGET_DESKTOP_ONLY",
            "UPDATE_APPLY_TARGET_DAEMON",
        ],
    );
    assert_enum(
        "UpdateDrainMode",
        &[
            "UPDATE_DRAIN_MODE_WAIT_ACTIVE_TURNS",
            "UPDATE_DRAIN_MODE_HIBERNATE_NOW",
        ],
    );
    assert_enum(
        "UpdateChannel",
        &["UPDATE_CHANNEL_STABLE", "UPDATE_CHANNEL_BETA"],
    );

    let policy = message("UpdatePolicy");
    assert_field(&policy, "auto_check", 1, Type::Bool, None);
    assert_field(&policy, "auto_stage", 2, Type::Bool, None);
    assert_field(
        &policy,
        "channel",
        3,
        Type::Enum,
        Some(".akort.v1.UpdateChannel"),
    );
    assert!(field(&policy, "channel").proto3_optional());
    assert_field(&policy, "drain_grace_secs", 4, Type::Uint32, None);
    assert_field(&policy, "manifest_url", 5, Type::String, None);
    assert!(field(&policy, "manifest_url").proto3_optional());

    let candidate = message("UpdateCandidate");
    for (name, number, kind) in [
        ("version", 1, Type::String),
        ("source_sha", 2, Type::String),
        ("min_schema_version", 3, Type::Uint32),
        ("target", 4, Type::String),
        ("sha256", 5, Type::String),
        ("size_bytes", 6, Type::Uint64),
        ("changelog", 7, Type::String),
        ("url", 8, Type::String),
    ] {
        assert_field(&candidate, name, number, kind, None);
    }
    let progress = message("UpdateProgress");
    assert_field(&progress, "downloaded_bytes", 1, Type::Uint64, None);
    assert_field(&progress, "total_bytes", 2, Type::Uint64, None);

    assert_field(
        &message("GetUpdateStatusRequest"),
        "target",
        1,
        Type::Message,
        Some(".akort.v1.Target"),
    );
    let status = message("UpdateStatus");
    assert_field(&status, "current_version", 1, Type::String, None);
    assert_field(&status, "current_source_sha", 2, Type::String, None);
    assert_field(
        &status,
        "phase",
        3,
        Type::Enum,
        Some(".akort.v1.UpdatePhase"),
    );
    assert!(field(&status, "phase").proto3_optional());
    assert_field(
        &status,
        "policy",
        4,
        Type::Message,
        Some(".akort.v1.UpdatePolicy"),
    );
    assert_field(
        &status,
        "available",
        5,
        Type::Message,
        Some(".akort.v1.UpdateCandidate"),
    );
    assert_field(
        &status,
        "staged",
        6,
        Type::Message,
        Some(".akort.v1.UpdateCandidate"),
    );
    assert_field(
        &status,
        "progress",
        7,
        Type::Message,
        Some(".akort.v1.UpdateProgress"),
    );
    assert_field(&status, "last_error", 8, Type::String, None);
    assert!(field(&status, "last_error").proto3_optional());
    assert_field(
        &status,
        "last_checked_at",
        9,
        Type::Message,
        Some(".google.protobuf.Timestamp"),
    );
    assert_field(&status, "active_update_id", 10, Type::String, None);
    assert!(field(&status, "active_update_id").proto3_optional());
    assert_field(
        &status,
        "pending_target",
        11,
        Type::Enum,
        Some(".akort.v1.UpdateApplyTarget"),
    );
    assert!(field(&status, "pending_target").proto3_optional());

    let check = message("CheckForUpdateRequest");
    assert_field(
        &check,
        "meta",
        1,
        Type::Message,
        Some(".akort.v1.CommandMeta"),
    );
    assert_field(&check, "manifest_url", 2, Type::String, None);
    assert!(field(&check, "manifest_url").proto3_optional());

    let stage = message("StageUpdateRequest");
    assert_field(
        &stage,
        "meta",
        1,
        Type::Message,
        Some(".akort.v1.CommandMeta"),
    );
    assert_field(&stage, "version", 2, Type::String, None);

    let apply = message("ApplyUpdateRequest");
    assert_field(
        &apply,
        "meta",
        1,
        Type::Message,
        Some(".akort.v1.CommandMeta"),
    );
    assert_field(&apply, "version", 2, Type::String, None);
    assert_field(
        &apply,
        "apply_target",
        3,
        Type::Enum,
        Some(".akort.v1.UpdateApplyTarget"),
    );
    assert!(field(&apply, "apply_target").proto3_optional());
    assert_field(
        &apply,
        "drain_mode",
        4,
        Type::Enum,
        Some(".akort.v1.UpdateDrainMode"),
    );
    assert!(field(&apply, "drain_mode").proto3_optional());
    assert_field(&apply, "grace_secs", 5, Type::Uint32, None);
    assert!(field(&apply, "grace_secs").proto3_optional());

    let cancel = message("CancelUpdateRequest");
    assert_field(
        &cancel,
        "meta",
        1,
        Type::Message,
        Some(".akort.v1.CommandMeta"),
    );
    assert_field(&cancel, "version", 2, Type::String, None);
    assert!(field(&cancel, "version").proto3_optional());

    let set_policy = message("SetUpdatePolicyRequest");
    assert_field(
        &set_policy,
        "meta",
        1,
        Type::Message,
        Some(".akort.v1.CommandMeta"),
    );
    assert_field(
        &set_policy,
        "policy",
        2,
        Type::Message,
        Some(".akort.v1.UpdatePolicy"),
    );
}

#[test]
fn wave4_browser_bridge_token_contract() {
    assert_rpc(
        "BrowserService",
        "MintBridgeToken",
        "MintBridgeTokenRequest",
        "MintBridgeTokenResponse",
    );
    assert_rpc(
        "BrowserService",
        "RevokeBridgeToken",
        "RevokeBridgeTokenRequest",
        "Receipt",
    );
    let mint = message("MintBridgeTokenRequest");
    assert_field(
        &mint,
        "meta",
        1,
        Type::Message,
        Some(".akort.v1.CommandMeta"),
    );
    assert_field(&mint, "profile_id", 2, Type::String, None);
    assert_field(&mint, "ttl_secs", 3, Type::Uint32, None);
    assert!(field(&mint, "ttl_secs").proto3_optional());
    let response = message("MintBridgeTokenResponse");
    assert_field(&response, "token_id", 1, Type::String, None);
    assert_field(&response, "token_path", 2, Type::String, None);
    assert_field(
        &response,
        "expires_at",
        3,
        Type::Message,
        Some(".google.protobuf.Timestamp"),
    );
    assert_field(
        &response,
        "receipt",
        4,
        Type::Message,
        Some(".akort.v1.Receipt"),
    );
    let revoke = message("RevokeBridgeTokenRequest");
    assert_field(
        &revoke,
        "meta",
        1,
        Type::Message,
        Some(".akort.v1.CommandMeta"),
    );
    assert_field(&revoke, "token_id", 2, Type::String, None);
}

#[test]
fn scheduled_tasks_contract() {
    for (method, input, output) in [
        (
            "UpsertScheduledTask",
            "UpsertScheduledTaskRequest",
            "Receipt",
        ),
        (
            "ListScheduledTasks",
            "ListScheduledTasksRequest",
            "ListScheduledTasksResponse",
        ),
        (
            "DeleteScheduledTask",
            "DeleteScheduledTaskRequest",
            "Receipt",
        ),
        (
            "RunScheduledTaskNow",
            "RunScheduledTaskNowRequest",
            "Receipt",
        ),
    ] {
        assert_rpc("ScheduleService", method, input, output);
    }

    assert_enum(
        "ScheduledTaskRunStatus",
        &[
            "SCHEDULED_TASK_RUN_STATUS_NEVER",
            "SCHEDULED_TASK_RUN_STATUS_SUCCEEDED",
            "SCHEDULED_TASK_RUN_STATUS_FAILED",
            "SCHEDULED_TASK_RUN_STATUS_RUNNING",
        ],
    );

    assert_field(
        &message("IntervalTrigger"),
        "every_ms",
        1,
        Type::Uint64,
        None,
    );

    let fixed_time = message("FixedTimeTrigger");
    assert_field(&fixed_time, "time_of_day", 1, Type::String, None);
    assert_field(&fixed_time, "weekdays", 2, Type::Uint32, None);
    assert_eq!(field(&fixed_time, "weekdays").label(), Label::Repeated);
    assert_field(&fixed_time, "timezone", 3, Type::String, None);

    let cron = message("CronTrigger");
    assert_field(&cron, "expression", 1, Type::String, None);
    assert_field(&cron, "timezone", 2, Type::String, None);

    assert_field(&message("OnceTrigger"), "run_at_ms", 1, Type::Int64, None);

    let trigger = message("ScheduledTaskTrigger");
    assert_eq!(trigger.oneof_decl.len(), 1);
    assert_eq!(trigger.oneof_decl[0].name(), "kind");
    assert_field(
        &trigger,
        "interval",
        1,
        Type::Message,
        Some(".akort.v1.IntervalTrigger"),
    );
    assert_field(
        &trigger,
        "fixed_time",
        2,
        Type::Message,
        Some(".akort.v1.FixedTimeTrigger"),
    );
    assert_field(
        &trigger,
        "cron",
        3,
        Type::Message,
        Some(".akort.v1.CronTrigger"),
    );
    assert_field(
        &trigger,
        "once",
        4,
        Type::Message,
        Some(".akort.v1.OnceTrigger"),
    );

    let task = message("ScheduledTask");
    assert_field(&task, "id", 1, Type::String, None);
    assert_field(&task, "project_id", 2, Type::String, None);
    assert_field(&task, "bound_mission_id", 3, Type::String, None);
    assert!(field(&task, "bound_mission_id").proto3_optional());
    assert_field(&task, "title", 4, Type::String, None);
    assert_field(&task, "prompt", 5, Type::String, None);
    assert_field(
        &task,
        "trigger",
        6,
        Type::Message,
        Some(".akort.v1.ScheduledTaskTrigger"),
    );
    assert_field(&task, "enabled", 7, Type::Bool, None);
    assert_field(&task, "fresh_session", 8, Type::Bool, None);
    assert_field(&task, "max_iterations", 9, Type::Uint32, None);
    assert!(field(&task, "max_iterations").proto3_optional());
    assert_field(&task, "run_count", 10, Type::Uint32, None);
    assert_field(&task, "next_run_at_ms", 11, Type::Int64, None);
    assert!(field(&task, "next_run_at_ms").proto3_optional());
    assert_field(&task, "last_run_at_ms", 12, Type::Int64, None);
    assert!(field(&task, "last_run_at_ms").proto3_optional());
    assert_field(
        &task,
        "last_run_status",
        13,
        Type::Enum,
        Some(".akort.v1.ScheduledTaskRunStatus"),
    );
    assert!(field(&task, "last_run_status").proto3_optional());
    assert_field(&task, "last_run_mission_id", 14, Type::String, None);
    assert!(field(&task, "last_run_mission_id").proto3_optional());
    assert_field(&task, "last_error", 15, Type::String, None);
    assert!(field(&task, "last_error").proto3_optional());
    assert_field(&task, "created_at_ms", 16, Type::Int64, None);
    assert_field(&task, "updated_at_ms", 17, Type::Int64, None);
    assert_field(&task, "client_request_id", 18, Type::String, None);
    assert_field(&task, "revision", 19, Type::Uint64, None);

    let upsert = message("UpsertScheduledTaskRequest");
    assert_field(
        &upsert,
        "meta",
        1,
        Type::Message,
        Some(".akort.v1.CommandMeta"),
    );
    assert_field(&upsert, "scheduled_task_id", 2, Type::String, None);
    assert!(field(&upsert, "scheduled_task_id").proto3_optional());
    assert_field(&upsert, "project_id", 3, Type::String, None);
    assert!(field(&upsert, "project_id").proto3_optional());
    assert_field(&upsert, "bound_mission_id", 4, Type::String, None);
    assert!(field(&upsert, "bound_mission_id").proto3_optional());
    assert_field(&upsert, "title", 5, Type::String, None);
    assert!(field(&upsert, "title").proto3_optional());
    assert_field(&upsert, "prompt", 6, Type::String, None);
    assert!(field(&upsert, "prompt").proto3_optional());
    assert_field(
        &upsert,
        "trigger",
        7,
        Type::Message,
        Some(".akort.v1.ScheduledTaskTrigger"),
    );
    assert!(field(&upsert, "trigger").proto3_optional());
    assert_field(&upsert, "enabled", 8, Type::Bool, None);
    assert!(field(&upsert, "enabled").proto3_optional());
    assert_field(&upsert, "fresh_session", 9, Type::Bool, None);
    assert!(field(&upsert, "fresh_session").proto3_optional());
    assert_field(&upsert, "max_iterations", 10, Type::Uint32, None);
    assert!(field(&upsert, "max_iterations").proto3_optional());
    assert_field(&upsert, "clear_max_iterations", 11, Type::Bool, None);
    assert_field(&upsert, "clear_bound_mission", 12, Type::Bool, None);

    let list_req = message("ListScheduledTasksRequest");
    assert_field(
        &list_req,
        "window",
        1,
        Type::Message,
        Some(".akort.v1.Window"),
    );
    assert_field(&list_req, "project_id", 2, Type::String, None);
    assert!(field(&list_req, "project_id").proto3_optional());
    assert_field(&list_req, "scheduled_task_id", 3, Type::String, None);
    assert!(field(&list_req, "scheduled_task_id").proto3_optional());
    assert_field(&list_req, "enabled_only", 4, Type::Bool, None);
    assert!(field(&list_req, "enabled_only").proto3_optional());

    let list_res = message("ListScheduledTasksResponse");
    assert_field(
        &list_res,
        "rows",
        1,
        Type::Message,
        Some(".akort.v1.ScheduledTask"),
    );
    assert_eq!(field(&list_res, "rows").label(), Label::Repeated);
    assert_field(
        &list_res,
        "page",
        2,
        Type::Message,
        Some(".akort.v1.PageInfo"),
    );
    assert_field(&list_res, "at", 3, Type::Message, Some(".akort.v1.Cursor"));

    for req_name in ["DeleteScheduledTaskRequest", "RunScheduledTaskNowRequest"] {
        let req = message(req_name);
        assert_field(
            &req,
            "meta",
            1,
            Type::Message,
            Some(".akort.v1.CommandMeta"),
        );
        assert_field(&req, "scheduled_task_id", 2, Type::String, None);
    }

    let event = message("Event");
    assert_field(
        &event,
        "scheduled_task",
        24,
        Type::Message,
        Some(".akort.v1.ScheduledTask"),
    );

    assert_eq!(akort_proto::MIN_SCHEDULE_INTERVAL_MS, 60_000);
    assert_eq!(akort_proto::MAX_SCHEDULE_TITLE_BYTES, 200);
    assert_eq!(akort_proto::MAX_SCHEDULE_PROMPT_BYTES, 32 * 1024);
    assert_eq!(akort_proto::MAX_SCHEDULE_CRON_BYTES, 128);
    assert_eq!(akort_proto::MAX_SCHEDULE_TIMEZONE_BYTES, 64);
    assert_eq!(akort_proto::MAX_SCHEDULE_ERROR_BYTES, 2048);

    let encoded = v1::ScheduledTask {
        id: "sched-1".into(),
        project_id: "proj-1".into(),
        title: "Daily check".into(),
        prompt: "Run status check".into(),
        trigger: Some(v1::ScheduledTaskTrigger {
            kind: Some(v1::scheduled_task_trigger::Kind::Interval(
                v1::IntervalTrigger {
                    every_ms: akort_proto::MIN_SCHEDULE_INTERVAL_MS,
                },
            )),
        }),
        last_run_status: Some(v1::ScheduledTaskRunStatus::Never as i32),
        ..Default::default()
    };
    let decoded = v1::ScheduledTask::decode(encoded.encode_to_vec().as_slice()).expect("decodes");
    assert_eq!(decoded, encoded);
    assert_eq!(
        akort_proto::require_enum::<v1::ScheduledTaskRunStatus>(
            "ScheduledTask.last_run_status",
            decoded.last_run_status,
        ),
        Ok(v1::ScheduledTaskRunStatus::Never)
    );
}

#[test]
fn project_service_and_multirepo_contract() {
    for (method, input, output) in [
        ("GetProject", "GetProjectRequest", "GetProjectResponse"),
        (
            "ListProjects",
            "ListProjectRecordsRequest",
            "ListProjectRecordsResponse",
        ),
        ("UpsertProject", "UpsertProjectRequest", "Receipt"),
        ("UpdateProject", "UpdateProjectRequest", "Receipt"),
        (
            "GetProjectFavicon",
            "GetProjectFaviconRequest",
            "GetProjectFaviconResponse",
        ),
    ] {
        assert_rpc("ProjectService", method, input, output);
    }

    assert_enum(
        "ProjectArchiveFilter",
        &[
            "PROJECT_ARCHIVE_FILTER_ALL",
            "PROJECT_ARCHIVE_FILTER_ACTIVE_ONLY",
            "PROJECT_ARCHIVE_FILTER_ARCHIVED_ONLY",
        ],
    );

    let project = message("Project");
    assert_field(&project, "ref", 1, Type::Message, Some(".akort.v1.Ref"));
    assert_field(&project, "name", 2, Type::String, None);
    assert_field(
        &project,
        "workspace_ref",
        3,
        Type::Message,
        Some(".akort.v1.Ref"),
    );
    assert_field(
        &project,
        "created_at",
        4,
        Type::Message,
        Some(".google.protobuf.Timestamp"),
    );
    assert_field(
        &project,
        "settings",
        5,
        Type::Message,
        Some(".akort.v1.ProjectSettings"),
    );

    let settings = message("ProjectSettings");
    assert_field(
        &settings,
        "icon",
        1,
        Type::Message,
        Some(".akort.v1.ProjectIcon"),
    );
    assert_field(&settings, "favicon_path", 2, Type::String, None);
    assert_field(&settings, "archived", 3, Type::Bool, None);
    assert_field(
        &settings,
        "tracked_folders",
        4,
        Type::Message,
        Some(".akort.v1.TrackedFolder"),
    );
    assert_eq!(field(&settings, "tracked_folders").label(), Label::Repeated);

    let icon = message("ProjectIcon");
    assert_eq!(icon.oneof_decl.len(), 1);
    assert_field(
        &icon,
        "lucide",
        1,
        Type::Message,
        Some(".akort.v1.ProjectIconLucide"),
    );
    assert_field(
        &icon,
        "emoji",
        2,
        Type::Message,
        Some(".akort.v1.ProjectIconEmoji"),
    );
    assert_field(
        &icon,
        "monogram",
        3,
        Type::Message,
        Some(".akort.v1.ProjectIconMonogram"),
    );

    let lucide = message("ProjectIconLucide");
    assert_field(&lucide, "name", 1, Type::String, None);
    assert_field(&lucide, "color", 2, Type::String, None);

    let emoji = message("ProjectIconEmoji");
    assert_field(&emoji, "emoji", 1, Type::String, None);
    assert_field(&emoji, "color", 2, Type::String, None);

    let monogram = message("ProjectIconMonogram");
    assert_field(&monogram, "text", 1, Type::String, None);
    assert_field(&monogram, "color", 2, Type::String, None);

    let folder = message("TrackedFolder");
    assert_field(&folder, "path", 1, Type::String, None);
    assert_field(&folder, "name", 2, Type::String, None);

    let get_req = message("GetProjectRequest");
    assert_field(
        &get_req,
        "target",
        1,
        Type::Message,
        Some(".akort.v1.Target"),
    );
    let get_resp = message("GetProjectResponse");
    assert_field(
        &get_resp,
        "project",
        1,
        Type::Message,
        Some(".akort.v1.Project"),
    );
    assert_field(&get_resp, "at", 2, Type::Message, Some(".akort.v1.Cursor"));

    let list_req = message("ListProjectRecordsRequest");
    assert_field(
        &list_req,
        "window",
        1,
        Type::Message,
        Some(".akort.v1.Window"),
    );
    assert_field(
        &list_req,
        "archive_filter",
        2,
        Type::Enum,
        Some(".akort.v1.ProjectArchiveFilter"),
    );
    assert!(field(&list_req, "archive_filter").proto3_optional());

    let upsert = message("UpsertProjectRequest");
    assert_field(
        &upsert,
        "meta",
        1,
        Type::Message,
        Some(".akort.v1.CommandMeta"),
    );
    assert_field(&upsert, "name", 2, Type::String, None);
    assert_field(
        &upsert,
        "workspace_ref",
        3,
        Type::Message,
        Some(".akort.v1.Ref"),
    );
    assert_field(
        &upsert,
        "settings",
        4,
        Type::Message,
        Some(".akort.v1.ProjectSettings"),
    );

    let update = message("UpdateProjectRequest");
    assert_field(
        &update,
        "meta",
        1,
        Type::Message,
        Some(".akort.v1.CommandMeta"),
    );
    assert_field(&update, "name", 2, Type::String, None);
    assert!(field(&update, "name").proto3_optional());
    assert_field(&update, "archived", 3, Type::Bool, None);
    assert!(field(&update, "archived").proto3_optional());
    assert_field(&update, "set_icon", 4, Type::Bool, None);
    assert_field(
        &update,
        "icon",
        5,
        Type::Message,
        Some(".akort.v1.ProjectIcon"),
    );
    assert_field(&update, "favicon_path", 6, Type::String, None);
    assert!(field(&update, "favicon_path").proto3_optional());
    assert_field(&update, "set_tracked_folders", 7, Type::Bool, None);
    assert_field(
        &update,
        "tracked_folders",
        8,
        Type::Message,
        Some(".akort.v1.TrackedFolder"),
    );
    assert_eq!(field(&update, "tracked_folders").label(), Label::Repeated);

    let fav_req = message("GetProjectFaviconRequest");
    assert_field(
        &fav_req,
        "target",
        1,
        Type::Message,
        Some(".akort.v1.Target"),
    );
    let fav_resp = message("GetProjectFaviconResponse");
    assert_field(&fav_resp, "found", 1, Type::Bool, None);
    assert_field(&fav_resp, "data", 2, Type::Bytes, None);
    assert_field(&fav_resp, "media_type", 3, Type::String, None);
    assert_field(&fav_resp, "resolved_path", 4, Type::String, None);
    assert_field(&fav_resp, "sha256", 5, Type::String, None);

    let event = message("Event");
    assert_field(
        &event,
        "project",
        25,
        Type::Message,
        Some(".akort.v1.Project"),
    );

    let mission = message("Mission");
    assert_field(&mission, "title_locked_by_user", 11, Type::Bool, None);
    assert_field(
        &mission,
        "last_title_regeneration_at_ms",
        12,
        Type::Uint64,
        None,
    );
    assert_field(&mission, "target_folders", 13, Type::String, None);
    assert_eq!(field(&mission, "target_folders").label(), Label::Repeated);

    let create_mission = message("CreateMissionRequest");
    assert_field(&create_mission, "target_folders", 9, Type::String, None);
    assert_eq!(
        field(&create_mission, "target_folders").label(),
        Label::Repeated
    );
}

#[test]
fn speculative_pipelining_contract() {
    assert_rpc(
        "PlanService",
        "ListNodePipelining",
        "ListNodePipeliningRequest",
        "ListNodePipeliningResponse",
    );
    assert_rpc(
        "PlanService",
        "ReconcileUpstream",
        "ReconcileUpstreamRequest",
        "Receipt",
    );
    assert_enum(
        "ReconcileStateKind",
        &[
            "RECONCILE_STATE_KIND_UNSPECIFIED",
            "RECONCILE_STATE_KIND_NONE",
            "RECONCILE_STATE_KIND_CLEAN",
            "RECONCILE_STATE_KIND_NEEDS_RECONCILE",
            "RECONCILE_STATE_KIND_RECONCILED",
        ],
    );
    let state = Some(".akort.v1.ReconcileStateKind");

    let node = message("NodePipelining");
    assert_field(&node, "node_id", 1, Type::String, None);
    assert_field(&node, "code_ready", 2, Type::Bool, None);
    assert_field(&node, "code_ready_sha", 3, Type::String, None);
    assert_field(&node, "code_ready_branch", 4, Type::String, None);
    assert_field(&node, "final_sha", 5, Type::String, None);
    assert_field(&node, "state", 6, Type::Enum, state);
    assert_field(&node, "reconcile_running", 7, Type::Bool, None);
    let upstreams = Some(".akort.v1.NodeUpstream");
    assert_field(&node, "upstreams", 8, Type::Message, upstreams);
    assert_eq!(field(&node, "upstreams").label(), Label::Repeated);

    let upstream = message("NodeUpstream");
    assert_field(&upstream, "prerequisite_id", 1, Type::String, None);
    assert_field(&upstream, "speculative", 2, Type::Bool, None);
    assert_field(&upstream, "base_sha", 3, Type::String, None);
    assert_field(&upstream, "final_sha", 4, Type::String, None);
    assert_field(&upstream, "state", 5, Type::Enum, state);
    assert_field(&upstream, "reconciled_sha", 6, Type::String, None);
    assert_field(&upstream, "reason", 7, Type::String, None);
    assert_field(&upstream, "detail", 8, Type::String, None);
    assert_field(&upstream, "paths", 9, Type::String, None);
    assert_field(&upstream, "paths_total", 10, Type::Uint64, None);
    let bumps = Some(".akort.v1.ContractBump");
    assert_field(&upstream, "bumped_contracts", 11, Type::Message, bumps);

    for (message, name) in [
        (&node, "code_ready_branch"),
        (&node, "final_sha"),
        (&upstream, "final_sha"),
        (&upstream, "reconciled_sha"),
    ] {
        assert!(field(message, name).proto3_optional(), "{name}");
    }

    let bump = message("ContractBump");
    assert_field(&bump, "name", 1, Type::String, None);
    assert_field(&bump, "consumed", 2, Type::Uint64, None);
    assert_field(&bump, "published", 3, Type::Uint64, None);
}

#[test]
fn desktop_presence_contract() {
    assert_enum(
        "DesktopTrayState",
        &[
            "DESKTOP_TRAY_STATE_OFF",
            "DESKTOP_TRAY_STATE_VISIBLE",
            "DESKTOP_TRAY_STATE_UNAVAILABLE",
        ],
    );
    assert_field(
        &message("AttachDesktopRequest"),
        "instance_id",
        1,
        Type::String,
        None,
    );
    let event = message("DesktopEvent");
    for (name, number, type_name) in [
        ("supervision", 1, ".akort.v1.DesktopSupervision"),
        ("raise", 2, ".akort.v1.RaiseDesktop"),
        ("quit", 3, ".akort.v1.QuitDesktop"),
    ] {
        assert_field(&event, name, number, Type::Message, Some(type_name));
        assert_eq!(field(&event, name).oneof_index, Some(0), "{name}");
    }
    let supervision = message("DesktopSupervision");
    assert_field(&supervision, "managed", 1, Type::Bool, None);
    assert_field(&supervision, "state_dir", 3, Type::String, None);
    assert_field(
        &supervision,
        "tray",
        2,
        Type::Enum,
        Some(".akort.v1.DesktopTrayState"),
    );
}
