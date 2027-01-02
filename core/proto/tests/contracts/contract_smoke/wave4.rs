//! Wave 4 contract smoke tests.

use super::*;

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
        (
            "ListDesignGates",
            "ListDesignGatesRequest",
            "ListDesignGatesResponse",
        ),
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
    assert_enum(
        "PlanNodeOrigin",
        &["PLAN_NODE_ORIGIN_UNSPECIFIED", "PLAN_NODE_ORIGIN_ASKED"],
    );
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
        (
            "StoreAccountSecret",
            "StoreAccountSecretRequest",
            "StoreAccountSecretResponse",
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
        ("client_key_ref", 13, Type::String),
    ] {
        assert_field(&source, name, number, kind, None);
    }
    assert_eq!(
        source.field.len(),
        13,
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
                ("keyless_label", 11, Type::String, NONE),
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

fn assert_field_presence(
    message: &DescriptorProto,
    name: &str,
    number: i32,
    kind: Type,
    type_name: Option<&str>,
    label: Label,
    proto3_optional: bool,
) {
    assert_field(message, name, number, kind, type_name);
    let f = field(message, name);
    assert_eq!(f.label(), label, "{}.{name} label", message.name());
    assert_eq!(
        f.proto3_optional(),
        proto3_optional,
        "{}.{name} proto3_optional",
        message.name()
    );
}

#[test]
fn wave4_s0_cardinality_and_presence() {
    assert_field_presence(
        &message("AccountSource"),
        "client_key_ref",
        13,
        Type::String,
        None,
        Label::Optional,
        true,
    );
    assert_field_presence(
        &message("ProviderDescriptor"),
        "keyless_label",
        11,
        Type::String,
        None,
        Label::Optional,
        false,
    );
    assert_field_presence(
        &message("Model"),
        "effort_keys",
        7,
        Type::String,
        None,
        Label::Repeated,
        false,
    );
    assert_field_presence(
        &message("ApprovalBody"),
        "provider_request_ref",
        6,
        Type::String,
        None,
        Label::Optional,
        true,
    );
    assert_field_presence(
        &message("Account"),
        "sign_in_required",
        13,
        Type::String,
        None,
        Label::Optional,
        true,
    );
    assert_field_presence(
        &message("AddAccountSourceRequest"),
        "keyless",
        4,
        Type::Bool,
        None,
        Label::Optional,
        false,
    );

    assert_enum(
        "AccountSecretKind",
        &[
            "ACCOUNT_SECRET_KIND_MANAGEMENT",
            "ACCOUNT_SECRET_KIND_CLIENT",
        ],
    );
    let store_req = message("StoreAccountSecretRequest");
    assert_eq!(store_req.field.len(), 4);
    assert_field_presence(
        &store_req,
        "provider_key",
        1,
        Type::String,
        None,
        Label::Optional,
        false,
    );
    assert_field_presence(
        &store_req,
        "source_id",
        2,
        Type::String,
        None,
        Label::Optional,
        false,
    );
    assert_field_presence(
        &store_req,
        "kind",
        3,
        Type::Enum,
        Some(".akort.v1.AccountSecretKind"),
        Label::Optional,
        true,
    );
    assert_field_presence(
        &store_req,
        "secret",
        4,
        Type::Bytes,
        None,
        Label::Optional,
        false,
    );

    let store_resp = message("StoreAccountSecretResponse");
    assert_eq!(store_resp.field.len(), 1);
    assert_field_presence(
        &store_resp,
        "secret_ref",
        1,
        Type::String,
        None,
        Label::Optional,
        false,
    );
}
