//! Surface, action prompt and bridge contract smoke tests.

use super::*;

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
