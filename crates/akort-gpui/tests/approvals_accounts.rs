use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use akort_client::shadow::atlas::{AGENT_MAP_VIEW, ENV_LOCAL, MISSION_LIVE};
use akort_client::{
    AkortStore, BackendMode, DeviceScope, ScenarioInput, ShadowControls, StoreSnapshot, connect,
};
use akort_gpui::session::{
    DesktopSession, ManagementView, PanelTab, RoutingTab, SettingsTab, bootstrap_store,
};
use akort_gpui::v1;
use akort_gpui::views::needs_you::{
    MAX_VISIBLE_REVERSE_ITEMS, active_browser_tab_bindings, confirm_focused_request,
    format_browser_origin_card, format_model_approval_labels, request_matches_approvals_filter,
    resolved_model_approvals, visible_slice_len,
};
use akort_gpui::views::routing::{
    AddSourceDraft, AddSourceSubmissionState, COOLDOWN_TICK_INTERVAL, LocalLoginUiState,
    add_source_submission_state, build_mcp_server_rows, build_new_account_source,
    build_route_history_rows, build_unified_account_row, cached_mcp_servers_for_session,
    clear_local_login_state, cooldown_remaining_secs, dismiss_mcp_toggle_error,
    ensure_cooldown_ticker, format_cooldown_countdown, hydrate_role_fallback_chain,
    local_login_state, mcp_fetch_count_for_session, mcp_pending_toggles_for_session,
    mcp_toggle_error_for_session, move_source_by_delta, open_add_source_form, reorder_source_ids,
    reset_add_source_submission_state, reset_cooldown_ticker_for_test, reset_mcp_cache_for_test,
    rows_have_active_countdown, set_selected_harness, should_advance_cooldown_tick,
    submit_add_account_source, toggle_mcp_server_state, trigger_local_account_login,
    unified_account_rows_for_harness,
};
use akort_gpui::views::settings::{
    BridgeOperation, BridgeTokenState, FORGE_VAULT_MANAGED_BADGE, ForgeCredentialSourceView,
    ForgeCredentialStatusView, ModelPolicyDraft, UpdatePolicyPatch, bridge_token_ui_state,
    build_model_approval_policy, build_updated_policy, forge_ref_cli_command,
    format_bridge_token_response, format_forge_cli_command, model_policy_editor_feedback,
    parse_forge_credential_ref, redact_forge_display, reset_bridge_token_ui_state,
    reset_model_policy_editor_to_strict, set_model_policy_editor_draft_for_test,
    strict_default_model_policy, trigger_mint_bridge_token, trigger_revoke_bridge_token,
    update_banner_summary,
};
use akort_gpui::{RootView, v1 as gpui_v1};
use gpui::{AppContext as _, Entity, TestAppContext, VisualTestContext, px, size};

fn analysis_scope() -> DeviceScope {
    DeviceScope {
        environment_id: ENV_LOCAL.to_owned(),
        principal_id: "owner-test".to_owned(),
        device_id: "desktop-local".to_owned(),
    }
}

fn model_binding() -> gpui_v1::ModelApprovalBinding {
    gpui_v1::ModelApprovalBinding {
        route_spec: "role:builder/primary".to_owned(),
        selected_model: "gpt-6.3-astra".to_owned(),
        reasoning_effort: "high".to_owned(),
        account_id: "acct-codex-north".to_owned(),
        account_generation: 8,
        policy_revision: 2,
        role_key: "builder".to_owned(),
    }
}

fn model_body() -> gpui_v1::ModelApprovalBody {
    gpui_v1::ModelApprovalBody {
        role_key: "builder".to_owned(),
        primary_model: "claude-opus".to_owned(),
        binding: Some(model_binding()),
    }
}

fn tab_binding(id: &str, origin: &str) -> gpui_v1::BrowserTabBinding {
    gpui_v1::BrowserTabBinding {
        r#ref: Some(gpui_v1::Ref {
            kind: "tab_binding".to_owned(),
            id: id.to_owned(),
            revision: 2,
            environment_id: String::new(),
        }),
        actor_id: AGENT_MAP_VIEW.to_owned(),
        mission_id: MISSION_LIVE.to_owned(),
        profile_id: "profile-1".to_owned(),
        tab_id: "tab-14".to_owned(),
        frame_id: "frame-0".to_owned(),
        document_id: "doc-9".to_owned(),
        origin: origin.to_owned(),
        attachment: Some(gpui_v1::BrowserTabAttachment::UserAttached as i32),
        external_origin_approval: Some(gpui_v1::ExternalOriginApproval::Pending as i32),
    }
}

fn owner_request(id: &str, body: gpui_v1::owner_request::Body) -> gpui_v1::OwnerRequest {
    gpui_v1::OwnerRequest {
        r#ref: Some(gpui_v1::Ref {
            kind: "owner_request".to_owned(),
            id: id.to_owned(),
            revision: 1,
            environment_id: String::new(),
        }),
        source_id: AGENT_MAP_VIEW.to_owned(),
        blocking: true,
        created_at: Some(Default::default()),
        body: Some(body),
        ..Default::default()
    }
}

fn snapshot_with_request(id: &str, req: gpui_v1::OwnerRequest) -> StoreSnapshot {
    let mut requests = BTreeMap::new();
    requests.insert(id.to_owned(), req);
    StoreSnapshot {
        requests: Arc::new(requests),
        ..Default::default()
    }
}

#[test]
fn owner_request_snapshot_is_constructible() {
    let snap = snapshot_with_request(
        "r-1",
        owner_request(
            "r-1",
            gpui_v1::owner_request::Body::ModelApproval(model_body()),
        ),
    );
    assert_eq!(snap.requests.len(), 1);
}

#[test]
fn approvals_filter_matches_all_approval_kinds() {
    let approval = owner_request(
        "r-approval",
        gpui_v1::owner_request::Body::Approval(gpui_v1::ApprovalBody::default()),
    );
    let grant = owner_request(
        "r-grant",
        gpui_v1::owner_request::Body::Grant(gpui_v1::GrantBody::default()),
    );
    let model = owner_request(
        "r-model",
        gpui_v1::owner_request::Body::ModelApproval(model_body()),
    );
    let browser = owner_request(
        "r-browser",
        gpui_v1::owner_request::Body::BrowserOrigin(gpui_v1::BrowserOriginApprovalBody::default()),
    );
    let decision = owner_request(
        "r-decision",
        gpui_v1::owner_request::Body::Decision(gpui_v1::DecisionBody::default()),
    );
    let ci = owner_request(
        "r-ci",
        gpui_v1::owner_request::Body::FailedCi(gpui_v1::FailedCiBody::default()),
    );

    for req in [&approval, &grant, &model, &browser] {
        assert!(
            request_matches_approvals_filter(req),
            "approval filter should match {}",
            req.r#ref.as_ref().unwrap().id
        );
    }
    assert!(!request_matches_approvals_filter(&decision));
    assert!(!request_matches_approvals_filter(&ci));
}

#[test]
fn model_approval_labels_format_allow_and_standard_fallback() {
    let labels = format_model_approval_labels(&model_body());
    assert_eq!(labels.allow_label, "Allow gpt-6.3-astra (high)");
    assert_eq!(labels.fallback_label, "Use standard builder (claude-opus)");
    assert_eq!(labels.route_spec, "role:builder/primary");
    assert_eq!(labels.account_id, "acct-codex-north");
    assert_eq!(labels.policy_revision, 2);
    assert_eq!(labels.account_generation, 8);

    let mut no_effort = model_body();
    no_effort.binding.as_mut().unwrap().reasoning_effort.clear();
    assert_eq!(
        format_model_approval_labels(&no_effort).allow_label,
        "Allow gpt-6.3-astra"
    );

    let mut absent_effort = model_body();
    absent_effort.binding.as_mut().unwrap().reasoning_effort = "<absent>".to_owned();
    assert_eq!(
        format_model_approval_labels(&absent_effort).allow_label,
        "Allow gpt-6.3-astra"
    );
}

#[test]
fn browser_origin_card_formats_bound_and_target_origins() {
    let body = gpui_v1::BrowserOriginApprovalBody {
        binding: Some(tab_binding("bind-1", "https://maps.example")),
        tool: Some(gpui_v1::BrowserTool::Navigate as i32),
        target_origin: "https://pay.example".to_owned(),
        summary: "Open the payment page".to_owned(),
    };
    let card = format_browser_origin_card(&body);
    assert_eq!(card.tool_label, "Navigate");
    assert_eq!(card.bound_origin, "https://maps.example");
    assert_eq!(card.target_origin, "https://pay.example");
    assert_eq!(card.binding_id, "bind-1");
    assert_eq!(card.profile_id, "profile-1");
    assert_eq!(card.tab_id, "tab-14");
    assert_eq!(card.frame_id, "frame-0");
    assert_eq!(card.attachment_label, "User-attached tab");
    assert_eq!(card.summary, "Open the payment page");
}

#[test]
fn reverse_states_surface_resolved_model_approvals_and_bindings_deterministically() {
    let resolved = |id: &str, decision: gpui_v1::ApprovalDecision| {
        owner_request(
            id,
            gpui_v1::owner_request::Body::ModelApproval(model_body()),
        )
        .tap_resolution(Some(gpui_v1::RequestResolution {
            actor_id: "owner".to_owned(),
            device_id: "desktop".to_owned(),
            resolved_at: Some(Default::default()),
            answer: Some(gpui_v1::RequestAnswer {
                answer: Some(gpui_v1::request_answer::Answer::Approval(decision as i32)),
            }),
        }))
    };
    let open = owner_request(
        "r-open",
        gpui_v1::owner_request::Body::ModelApproval(model_body()),
    );
    let mut requests = BTreeMap::new();
    requests.insert(
        "r-a".to_owned(),
        resolved("r-a", gpui_v1::ApprovalDecision::Deny),
    );
    requests.insert(
        "r-b".to_owned(),
        resolved("r-b", gpui_v1::ApprovalDecision::AllowOnce),
    );
    requests.insert("r-open".to_owned(), open);
    let mut bindings = BTreeMap::new();
    bindings.insert(
        "bind-b".to_owned(),
        tab_binding("bind-b", "https://z.example"),
    );
    bindings.insert(
        "bind-a".to_owned(),
        tab_binding("bind-a", "https://a.example"),
    );
    let snapshot = StoreSnapshot {
        requests: Arc::new(requests),
        tab_bindings: Arc::new(bindings),
        ..Default::default()
    };

    let resolved_rows = resolved_model_approvals(&snapshot);
    let ids: Vec<&str> = resolved_rows
        .iter()
        .map(|(req, _, _)| req.r#ref.as_ref().unwrap().id.as_str())
        .collect();
    assert_eq!(
        ids,
        ["r-b", "r-a"],
        "resolved list is newest-first and deterministic"
    );
    assert_eq!(
        resolved_rows[0]
            .2
            .answer
            .as_ref()
            .and_then(|a| a.answer.as_ref()),
        Some(&gpui_v1::request_answer::Answer::Approval(
            gpui_v1::ApprovalDecision::AllowOnce as i32
        ))
    );
    let active = active_browser_tab_bindings(&snapshot);
    let binding_ids: Vec<&str> = active
        .iter()
        .map(|b| b.r#ref.as_ref().unwrap().id.as_str())
        .collect();
    assert_eq!(binding_ids, ["bind-a", "bind-b"]);
}

trait TapResolution {
    fn tap_resolution(self, resolution: Option<gpui_v1::RequestResolution>) -> Self;
}

impl TapResolution for gpui_v1::OwnerRequest {
    fn tap_resolution(mut self, resolution: Option<gpui_v1::RequestResolution>) -> Self {
        self.resolution = resolution;
        self
    }
}

#[test]
fn update_policy_patch_updates_fields_without_losing_existing_ones() {
    let current = gpui_v1::UpdatePolicy {
        auto_check: true,
        auto_stage: true,
        channel: Some(gpui_v1::UpdateChannel::Beta as i32),
        drain_grace_secs: 60,
        manifest_url: Some("https://updates.example/manifest.json".to_owned()),
    };
    let next = build_updated_policy(
        Some(&current),
        UpdatePolicyPatch {
            auto_check: Some(false),
            auto_stage: None,
            channel: Some(gpui_v1::UpdateChannel::Stable),
            drain_grace_secs: Some(120),
        },
    );
    assert!(!next.auto_check);
    assert!(next.auto_stage);
    assert_eq!(next.channel, Some(gpui_v1::UpdateChannel::Stable as i32));
    assert_eq!(next.drain_grace_secs, 120);
    assert_eq!(
        next.manifest_url.as_deref(),
        Some("https://updates.example/manifest.json")
    );

    let defaults = build_updated_policy(
        None,
        UpdatePolicyPatch {
            auto_stage: Some(false),
            ..UpdatePolicyPatch {
                auto_check: None,
                auto_stage: None,
                channel: None,
                drain_grace_secs: None,
            }
        },
    );
    assert!(defaults.auto_check);
    assert!(!defaults.auto_stage);
    assert_eq!(
        defaults.channel,
        Some(gpui_v1::UpdateChannel::Stable as i32)
    );
    assert_eq!(defaults.drain_grace_secs, 60);
}

#[test]
fn update_banner_summary_reports_phases_and_rollback() {
    let candidate = |version: &str| gpui_v1::UpdateCandidate {
        version: version.to_owned(),
        ..Default::default()
    };
    let status = |phase: gpui_v1::UpdatePhase| gpui_v1::UpdateStatus {
        current_version: "1.0.0".to_owned(),
        phase: Some(phase as i32),
        available: Some(candidate("1.2.0")),
        ..Default::default()
    };

    let available = update_banner_summary(Some(&status(gpui_v1::UpdatePhase::Available)));
    assert_eq!(available.badge, "Update available");
    assert!(available.headline.contains("v1.2.0"));
    assert!(!available.is_ready);
    assert!(!available.is_error);

    let mut staging_status = status(gpui_v1::UpdatePhase::Staging);
    staging_status.progress = Some(gpui_v1::UpdateProgress {
        downloaded_bytes: 25,
        total_bytes: 100,
    });
    let staging = update_banner_summary(Some(&staging_status));
    assert_eq!(staging.badge, "Staging");
    assert!(
        staging
            .progress_pct
            .is_some_and(|pct| (pct - 25.0).abs() < 0.01),
        "staging progress percent: {:?}",
        staging.progress_pct
    );

    let mut staged_status = status(gpui_v1::UpdatePhase::Staged);
    staged_status.staged = Some(candidate("1.2.3"));
    let staged = update_banner_summary(Some(&staged_status));
    assert_eq!(staged.headline, "Update ready · v1.2.3");
    assert!(staged.is_ready);
    assert!(!staged.is_error);

    let draining = update_banner_summary(Some(&status(gpui_v1::UpdatePhase::Draining)));
    assert_eq!(draining.badge, "Draining");
    assert!(draining.headline.to_lowercase().contains("draining"));

    let rolled_back = update_banner_summary(Some(&status(gpui_v1::UpdatePhase::RolledBack)));
    assert_eq!(rolled_back.badge, "Rolled back");
    assert!(rolled_back.headline.to_lowercase().contains("rolled back"));
    assert!(rolled_back.is_error);

    let mut failed_status = status(gpui_v1::UpdatePhase::Failed);
    failed_status.last_error = Some("signature mismatch".to_owned());
    let failed = update_banner_summary(Some(&failed_status));
    assert_eq!(failed.badge, "Failed");
    assert!(failed.detail.contains("signature mismatch"));
    assert!(failed.is_error);

    let none = update_banner_summary(None);
    assert!(!none.is_ready);
    assert!(!none.is_error);
}

#[test]
fn forge_credential_ref_parsing_never_echoes_rejected_secrets() {
    assert_eq!(
        parse_forge_credential_ref("env:GH_TOKEN"),
        Ok(ForgeCredentialSourceView::Env("GH_TOKEN".to_owned()))
    );
    assert_eq!(
        parse_forge_credential_ref("file:/run/secrets/gh"),
        Ok(ForgeCredentialSourceView::File(
            "/run/secrets/gh".to_owned()
        ))
    );

    let secrets = [
        "ghp_F264SECRET0123456789abcdefghij",
        "github_pat_F264SECRET0123456789",
        "bare-string-not-a-ref",
        "env:1NOTVALID",
        "file:relative/path",
    ];
    for secret in secrets {
        let error = parse_forge_credential_ref(secret).expect_err(secret);
        assert!(!error.contains(secret), "error echoed input: {error}");
    }
    let ghp_error = parse_forge_credential_ref("ghp_F264SECRET0123456789abcdefghij").unwrap_err();
    assert!(!ghp_error.contains("ghp_"), "{ghp_error}");
    assert!(
        !ghp_error.to_ascii_lowercase().contains("secret"),
        "{ghp_error}"
    );
    let pat_error = parse_forge_credential_ref("github_pat_F264SECRET0123456789").unwrap_err();
    assert!(!pat_error.contains("github_pat_"), "{pat_error}");
}

#[test]
fn forge_display_and_source_test_never_echo_token_text() {
    let env_display = redact_forge_display(&ForgeCredentialStatusView::Provisioned {
        forge: "github".to_owned(),
        source: ForgeCredentialSourceView::Env("GH_TOKEN".to_owned()),
    });
    assert_eq!(env_display.badge, "Provisioned");
    assert_eq!(env_display.provenance, "env:GH_TOKEN");
    assert!(env_display.is_provisioned);
    assert!(!env_display.cli_hint.contains("ghp_"));

    let file_display = redact_forge_display(&ForgeCredentialStatusView::Provisioned {
        forge: "github".to_owned(),
        source: ForgeCredentialSourceView::File("/run/secrets/gh".to_owned()),
    });
    assert_eq!(file_display.provenance, "file:/run/secrets/gh");

    let vault_display = redact_forge_display(&ForgeCredentialStatusView::Provisioned {
        forge: "github".to_owned(),
        source: ForgeCredentialSourceView::Vault,
    });
    assert_eq!(vault_display.provenance, "Vault");

    let not_provisioned = redact_forge_display(&ForgeCredentialStatusView::NotProvisioned);
    assert_eq!(not_provisioned.badge, "Not provisioned");
    assert!(!not_provisioned.is_provisioned);

    let vault_unavailable = redact_forge_display(&ForgeCredentialStatusView::VaultUnavailable);
    assert_eq!(vault_unavailable.badge, "Vault unavailable");
    assert!(!vault_unavailable.is_provisioned);

    let vault_error = redact_forge_display(&ForgeCredentialStatusView::VaultError(
        "ghp_F264VAULTERRORsecret0123456789".to_owned(),
    ));
    assert_eq!(vault_error.badge, "Vault error");
    assert!(
        !vault_error.provenance.contains("ghp_F264VAULTERROR")
            && !vault_error.cli_hint.contains("ghp_F264VAULTERROR")
    );

    assert_eq!(FORGE_VAULT_MANAGED_BADGE, "Managed by akortd vault");
    assert_eq!(
        format_forge_cli_command(&ForgeCredentialSourceView::Env("GH_TOKEN".to_owned())).as_deref(),
        Some("akortd --forge-token github=env:GH_TOKEN")
    );
    assert_eq!(
        format_forge_cli_command(&ForgeCredentialSourceView::File(
            "/run/secrets/gh".to_owned()
        ))
        .as_deref(),
        Some("akortd --forge-token github=file:/run/secrets/gh")
    );
    assert_eq!(
        format_forge_cli_command(&ForgeCredentialSourceView::Vault),
        None
    );
    assert_eq!(
        forge_ref_cli_command("env:GH_TOKEN").as_deref(),
        Ok("akortd --forge-token github=env:GH_TOKEN")
    );
    let raw_secret = "ghp_F264RAWCLISECRET0123456789";
    let err = forge_ref_cli_command(raw_secret).expect_err("raw secret rejected");
    assert!(!err.contains(raw_secret), "cli helper echoed secret: {err}");
    assert!(!err.contains("ghp_"), "cli helper echoed secret: {err}");
}

#[test]
fn model_policy_builder_validates_and_builds_strict_defaults() {
    let draft = ModelPolicyDraft {
        role_key: " builder ".to_owned(),
        model_key: " gpt-6.3-astra ".to_owned(),
        require_owner_approval: true,
        min_remaining_quota_pct: Some(20),
        policy_revision: 1,
    };
    let policy = build_model_approval_policy(&draft).expect("valid draft");
    assert_eq!(policy.role_key, "builder");
    assert_eq!(policy.model_key, "gpt-6.3-astra");
    assert!(policy.require_owner_approval);
    assert_eq!(policy.min_remaining_quota_pct, Some(20));
    assert_eq!(policy.policy_revision, 1);

    for bad in [
        ModelPolicyDraft {
            role_key: "  ".to_owned(),
            ..draft.clone()
        },
        ModelPolicyDraft {
            model_key: String::new(),
            ..draft.clone()
        },
        ModelPolicyDraft {
            min_remaining_quota_pct: Some(101),
            ..draft.clone()
        },
    ] {
        assert!(build_model_approval_policy(&bad).is_err());
    }
    let hundred = build_model_approval_policy(&ModelPolicyDraft {
        min_remaining_quota_pct: Some(100),
        ..draft
    })
    .expect("100% floor is valid");
    assert_eq!(hundred.min_remaining_quota_pct, Some(100));

    let strict = strict_default_model_policy("builder", "gpt-6.3-astra", 3);
    assert!(strict.require_owner_approval);
    assert_eq!(strict.min_remaining_quota_pct, None);
    assert_eq!(strict.policy_revision, 3);
}

struct Harness {
    rt: Arc<tokio::runtime::Runtime>,
    store: AkortStore,
    controls: ShadowControls,
    session: Entity<DesktopSession>,
    _root: Entity<RootView>,
    vcx: VisualTestContext,
}

fn open_harness(cx: &mut TestAppContext) -> Harness {
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let (store, controls, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let store = AkortStore::new(connected.client, analysis_scope());
        let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
        (
            store,
            connected.shadow.expect("shadow controls"),
            mission_id,
        )
    });
    let session = cx.new(|cx| {
        DesktopSession::new(
            rt.clone(),
            store.clone(),
            Some(controls.clone()),
            "Shadow",
            mission_id,
            false,
            cx,
        )
    });
    let (_root, vcx) = cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
    let vcx = vcx.clone();
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    vcx.run_until_parked();
    Harness {
        rt,
        store,
        controls,
        session,
        _root,
        vcx,
    }
}

impl Harness {
    fn settle(
        &self,
        cx: &mut TestAppContext,
        what: &str,
        pred: impl Fn(&StoreSnapshot) -> bool + Send + 'static,
    ) {
        self.rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), self.store.wait_for(pred))
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
                .expect("store stream alive");
        });
        cx.run_until_parked();
    }

    fn drive_rt(&self, cx: &mut TestAppContext) {
        self.rt.block_on(async {
            for _ in 0..20 {
                tokio::task::yield_now().await;
            }
        });
        cx.run_until_parked();
    }

    fn settle_session(
        &self,
        cx: &mut TestAppContext,
        what: &str,
        pred: impl Fn(&DesktopSession) -> bool,
    ) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if self.session.read_with(cx, |s, _| pred(s)) {
                return;
            }
            if std::time::Instant::now() >= deadline {
                panic!("timed out waiting for {what}");
            }
            self.drive_rt(cx);
        }
    }
}

#[gpui::test]
fn shadow_model_approval_approves_renders_reverse_state_and_updates_policy(
    cx: &mut TestAppContext,
) {
    let mut h = open_harness(cx);
    h.rt.block_on(async {
        h.controls
            .inject(ScenarioInput::SeedModelApprovalPending {
                request_id: "appr-ui-allow".to_owned(),
                agent_id: AGENT_MAP_VIEW.to_owned(),
                mission_id: MISSION_LIVE.to_owned(),
                role_key: "builder".to_owned(),
                model_key: "gpt-6.3-astra".to_owned(),
                account_id: "acct-ui-allow".to_owned(),
                account_generation: 1,
                policy_revision: 1,
            })
            .await
            .expect("seed pending model approval");
    });
    h.settle(cx, "pending model approval", |s| {
        s.open_model_approvals().len() == 1
    });
    let binding = h.session.read_with(&h.vcx, |s, _| {
        let (req, body) = s.open_model_approvals().into_iter().next().expect("card");
        assert_eq!(
            req.r#ref.as_ref().map(|r| r.id.as_str()),
            Some("appr-ui-allow")
        );
        assert_eq!(body.role_key, "builder");
        body.binding.clone().expect("binding")
    });
    h.session.update(&mut h.vcx, |s, cx| {
        s.set_tab(PanelTab::NeedsYou, cx);
    });
    h.vcx.run_until_parked();

    h.session.update(&mut h.vcx, |s, cx| {
        s.approve_model("appr-ui-allow", binding, cx);
    });
    h.settle(cx, "approved model resolution", |s| {
        s.requests
            .get("appr-ui-allow")
            .is_some_and(|r| r.resolution.is_some())
    });
    h.session.read_with(&h.vcx, |s, _| {
        assert_eq!(s.last_error, None);
        let resolved = resolved_model_approvals(&s.snapshot);
        assert_eq!(resolved.len(), 1);
        assert_eq!(
            resolved[0].0.r#ref.as_ref().map(|r| r.id.as_str()),
            Some("appr-ui-allow")
        );
        assert_eq!(
            resolved[0]
                .2
                .answer
                .as_ref()
                .and_then(|a| a.answer.as_ref()),
            Some(&gpui_v1::request_answer::Answer::Approval(
                gpui_v1::ApprovalDecision::AllowOnce as i32
            ))
        );
    });

    h.session.update(&mut h.vcx, |s, cx| {
        s.set_model_approval_policy(
            gpui_v1::ModelApprovalPolicy {
                role_key: "builder".to_owned(),
                model_key: "gpt-6.3-astra".to_owned(),
                require_owner_approval: false,
                min_remaining_quota_pct: None,
                policy_revision: 1,
            },
            cx,
        );
    });
    h.settle_session(cx, "auto-allow policy refresh", |s| {
        s.model_approval_policy("builder", "gpt-6.3-astra")
            .is_some_and(|p| !p.require_owner_approval && p.policy_revision >= 2)
    });
    h.settle_session(cx, "auto-allow policy clear error", |s| {
        s.last_error.is_none()
    });
    h.session.read_with(&h.vcx, |s, _| {
        assert_eq!(s.last_error, None);
        let policy = s
            .model_approval_policy("builder", "gpt-6.3-astra")
            .expect("policy cached");
        assert!(!policy.require_owner_approval);
        assert!(policy.policy_revision >= 2);
    });

    let draft = ModelPolicyDraft {
        role_key: "reviewer".to_owned(),
        model_key: "haiku".to_owned(),
        require_owner_approval: true,
        min_remaining_quota_pct: Some(15),
        policy_revision: 1,
    };
    let policy = build_model_approval_policy(&draft).expect("valid policy draft");
    h.session.update(&mut h.vcx, |s, cx| {
        s.set_model_approval_policy(policy, cx);
    });
    h.settle_session(cx, "reviewer strict policy refresh", |s| {
        s.model_approval_policy("reviewer", "haiku")
            .is_some_and(|p| p.require_owner_approval && p.min_remaining_quota_pct == Some(15))
    });
}

#[gpui::test]
fn shadow_model_approval_deny_surfaces_standard_fallback_reverse_state(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    h.rt.block_on(async {
        h.controls
            .inject(ScenarioInput::SeedModelApprovalPending {
                request_id: "appr-ui-deny".to_owned(),
                agent_id: AGENT_MAP_VIEW.to_owned(),
                mission_id: MISSION_LIVE.to_owned(),
                role_key: "builder".to_owned(),
                model_key: "gpt-6.3-astra".to_owned(),
                account_id: "acct-ui-deny".to_owned(),
                account_generation: 1,
                policy_revision: 1,
            })
            .await
            .expect("seed pending model approval");
    });
    h.settle(cx, "pending denied approval", |s| {
        s.open_model_approvals().len() == 1
    });
    h.session.update(&mut h.vcx, |s, cx| {
        s.deny_model("appr-ui-deny", cx);
    });
    h.settle(cx, "denied model resolution", |s| {
        s.requests
            .get("appr-ui-deny")
            .is_some_and(|r| r.resolution.is_some())
    });
    h.session.read_with(&h.vcx, |s, _| {
        let resolved = resolved_model_approvals(&s.snapshot);
        assert_eq!(resolved.len(), 1);
        assert_eq!(
            resolved[0]
                .2
                .answer
                .as_ref()
                .and_then(|a| a.answer.as_ref()),
            Some(&gpui_v1::request_answer::Answer::Approval(
                gpui_v1::ApprovalDecision::Deny as i32
            ))
        );
    });
}

#[gpui::test]
fn browser_origin_card_binding_reverse_state_and_settings_tabs_render(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let binding = tab_binding("bind-1", "https://maps.example");
    let request = owner_request(
        "req-origin-ui",
        gpui_v1::owner_request::Body::BrowserOrigin(gpui_v1::BrowserOriginApprovalBody {
            binding: Some(binding.clone()),
            tool: Some(gpui_v1::BrowserTool::Navigate as i32),
            target_origin: "https://pay.example".to_owned(),
            summary: "Open the payment page".to_owned(),
        }),
    );
    let snapshot = StoreSnapshot {
        requests: Arc::new(BTreeMap::from([("req-origin-ui".to_owned(), request)])),
        tab_bindings: Arc::new(BTreeMap::from([("bind-1".to_owned(), binding)])),
        ..Default::default()
    };
    h.session.update(&mut h.vcx, |s, cx| {
        s.snapshot = Arc::new(snapshot);
        s.set_tab(PanelTab::NeedsYou, cx);
        cx.notify();
    });
    h.vcx.run_until_parked();
    h.session.read_with(&h.vcx, |s, _| {
        let open = s.open_browser_origin_approvals();
        assert_eq!(open.len(), 1);
        let card = format_browser_origin_card(open[0].1);
        assert_eq!(card.bound_origin, "https://maps.example");
        assert_eq!(card.target_origin, "https://pay.example");
        assert_eq!(card.binding_id, "bind-1");
        assert_eq!(card.attachment_label, "User-attached tab");
        assert!(request_matches_approvals_filter(open[0].0));
        let active = active_browser_tab_bindings(&s.snapshot);
        assert_eq!(active.len(), 1);
        assert_eq!(
            active[0].r#ref.as_ref().map(|r| r.id.as_str()),
            Some("bind-1")
        );
    });

    h.session.update(&mut h.vcx, |s, cx| {
        s.unbind_tab("bind-1", cx);
    });
    h.drive_rt(cx);
    h.session.read_with(&h.vcx, |s, _| {
        assert!(
            s.last_error
                .as_deref()
                .is_some_and(|error| error.contains("unbind tab")),
            "unbind dispatch must surface its result: {:?}",
            s.last_error
        );
    });

    h.session.update(&mut h.vcx, |s, cx| {
        s.set_settings_open(true, cx);
        s.set_settings_tab(SettingsTab::General, cx);
    });
    h.vcx.run_until_parked();
    for tab in [
        SettingsTab::General,
        SettingsTab::Remote,
        SettingsTab::Routing,
        SettingsTab::Keyboard,
    ] {
        h.session.update(&mut h.vcx, |s, cx| {
            s.set_settings_tab(tab, cx);
        });
        h.vcx.run_until_parked();
    }
}

#[allow(dead_code)]
fn assert_v1_alias_is_same() {
    let _: gpui_v1::UpdatePolicy = v1::UpdatePolicy::default();
}

#[allow(dead_code)]
fn source_ref(id: &str) -> Option<v1::Ref> {
    Some(v1::Ref {
        kind: "account_sources".to_owned(),
        id: id.to_owned(),
        revision: 1,
        environment_id: String::new(),
    })
}

fn account_ref(id: &str) -> Option<v1::Ref> {
    Some(v1::Ref {
        kind: "account".to_owned(),
        id: id.to_owned(),
        revision: 1,
        environment_id: String::new(),
    })
}

fn accounts_sources_snapshot(
    sources: impl IntoIterator<Item = v1::AccountSource>,
    accounts: impl IntoIterator<Item = (String, v1::Account)>,
    quotas: impl IntoIterator<Item = (String, v1::QuotaWindow)>,
) -> StoreSnapshot {
    let sources: BTreeMap<String, v1::AccountSource> = sources
        .into_iter()
        .map(|s| {
            let id = s.r#ref.as_ref().map(|r| r.id.clone()).unwrap_or_default();
            (id, s)
        })
        .collect();
    StoreSnapshot {
        account_sources: Arc::new(sources),
        accounts: Arc::new(accounts.into_iter().collect()),
        quotas: Arc::new(quotas.into_iter().collect()),
        ..Default::default()
    }
}

fn valid_local_draft(source_id: &str, upstream: &str) -> AddSourceDraft {
    AddSourceDraft {
        source_id: source_id.to_owned(),
        harness_key: "claude".to_owned(),
        kind: v1::AccountSourceKind::Local,
        label: "Local account".to_owned(),
        upstream_identity: upstream.to_owned(),
        base_url: String::new(),
        secret_scheme: None,
        secret_ref_override: String::new(),
        home_path: format!("/srv/akort-state/accounts/claude/{source_id}"),
    }
}

fn valid_cliproxy_draft(source_id: &str, upstream: &str) -> AddSourceDraft {
    AddSourceDraft {
        source_id: source_id.to_owned(),
        harness_key: "claude".to_owned(),
        kind: v1::AccountSourceKind::Cliproxy,
        label: "CLIProxy account".to_owned(),
        upstream_identity: upstream.to_owned(),
        base_url: "https://proxy.example".to_owned(),
        secret_scheme: Some("keychain".to_owned()),
        secret_ref_override: String::new(),
        home_path: String::new(),
    }
}

fn valid_custom_draft(source_id: &str, upstream: &str) -> AddSourceDraft {
    AddSourceDraft {
        source_id: source_id.to_owned(),
        harness_key: "claude".to_owned(),
        kind: v1::AccountSourceKind::Custom,
        label: "Custom gateway".to_owned(),
        upstream_identity: upstream.to_owned(),
        base_url: "https://gateway.example/v1".to_owned(),
        secret_scheme: None,
        secret_ref_override: String::new(),
        home_path: String::new(),
    }
}

#[test]
fn unified_account_rows_build_5h_and_7d_quota_bars_without_fabrication() {
    let local = build_new_account_source(&valid_local_draft("src-local", "local-up"), 0)
        .expect("valid local source");
    let proxy = build_new_account_source(&valid_cliproxy_draft("src-proxy", "proxy-up"), 1)
        .expect("valid cliproxy source");
    let custom = build_new_account_source(&valid_custom_draft("src-custom", "custom-up"), 2)
        .expect("valid custom source");
    let cooldown = build_new_account_source(&valid_custom_draft("src-cool", "cool-up"), 3)
        .expect("valid cooldown source");

    let now = 1_760_000_000i64;
    let mut quota_5h = v1::QuotaWindow {
        r#ref: Some(v1::Ref {
            kind: "quota".to_owned(),
            id: "q-5h".to_owned(),
            revision: 1,
            environment_id: String::new(),
        }),
        account_key: "src-local".to_owned(),
        window_key: "five_hour".to_owned(),
        used_fraction: 0.42,
        ..Default::default()
    };
    quota_5h.measured_at.get_or_insert_default().seconds = now;
    quota_5h.resets_at.get_or_insert_default().seconds = now + 7_200;
    let mut quota_7d = v1::QuotaWindow {
        r#ref: Some(v1::Ref {
            kind: "quota".to_owned(),
            id: "q-7d".to_owned(),
            revision: 1,
            environment_id: String::new(),
        }),
        account_key: "src-local".to_owned(),
        window_key: "Weekly".to_owned(),
        used_fraction: 0.73,
        ..Default::default()
    };
    quota_7d.measured_at.get_or_insert_default().seconds = now;
    quota_7d.resets_at.get_or_insert_default().seconds = now + 86_400;

    let local_account = v1::Account {
        r#ref: account_ref("src-local"),
        harness_key: "claude".to_owned(),
        label: "Local".to_owned(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
        ..Default::default()
    };
    let mut cool_account = v1::Account {
        r#ref: account_ref("src-cool"),
        harness_key: "claude".to_owned(),
        label: "Cool".to_owned(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusCooldown as i32),
        ..Default::default()
    };
    cool_account.resets_at.get_or_insert_default().seconds = now + 252;

    let snap = accounts_sources_snapshot(
        [local, proxy, custom, cooldown],
        [
            ("src-local".to_owned(), local_account),
            ("src-cool".to_owned(), cool_account),
        ],
        [("q-5h".to_owned(), quota_5h), ("q-7d".to_owned(), quota_7d)],
    );

    let rows = unified_account_rows_for_harness(&snap, "claude", now);
    assert_eq!(
        rows.iter()
            .map(|r| r.source_id.as_str())
            .collect::<Vec<_>>(),
        ["src-local", "src-proxy", "src-custom", "src-cool"]
    );

    let local_row = &rows[0];
    assert_eq!(local_row.kind_label, "Local");
    assert_eq!(local_row.refresh_owner_label, "Local harness");
    assert_eq!(local_row.priority, 0);
    assert!(local_row.enabled);
    assert!(!local_row.secret_ref_configured);
    assert_eq!(
        local_row.endpoint_or_home.as_deref(),
        Some("/srv/akort-state/accounts/claude/src-local")
    );
    let bar_5h = local_row.quota_5h.as_ref().expect("5h bar");
    assert_eq!(bar_5h.window_label, "5h");
    assert!((bar_5h.used_fraction - 0.42).abs() < 1e-5);
    assert_eq!(bar_5h.pct_label, "42%");
    assert_eq!(bar_5h.resets_label, "2h 00m");
    let bar_7d = local_row.quota_7d.as_ref().expect("7d bar");
    assert_eq!(bar_7d.window_label, "7d");
    assert!((bar_7d.used_fraction - 0.73).abs() < 1e-5);
    assert_eq!(bar_7d.pct_label, "73%");
    assert_eq!(bar_7d.resets_label, "1d 00h");
    assert!(!local_row.in_cooldown);
    assert_eq!(local_row.cooldown_remaining_secs, None);
    assert_eq!(local_row.cooldown_label, None);
    assert_eq!(
        local_row.account_status,
        Some(v1::AccountLifecycleStatus::AccountStatusActive)
    );

    let proxy_row = &rows[1];
    assert_eq!(proxy_row.kind_label, "CLIProxy");
    assert_eq!(proxy_row.refresh_owner_label, "CLIProxy");
    assert_eq!(
        proxy_row.endpoint_or_home.as_deref(),
        Some("https://proxy.example")
    );
    assert!(proxy_row.secret_ref_configured);
    assert!(proxy_row.quota_5h.is_none(), "no fabricated 5h window");
    assert!(proxy_row.quota_7d.is_none(), "no fabricated 7d window");
    assert!(!proxy_row.in_cooldown);

    let custom_row = &rows[2];
    assert_eq!(custom_row.kind_label, "Custom");
    assert_eq!(custom_row.refresh_owner_label, "None");
    assert!(!custom_row.secret_ref_configured);
    assert!(custom_row.quota_5h.is_none());
    assert!(custom_row.quota_7d.is_none());

    let cool_row = &rows[3];
    assert!(cool_row.in_cooldown);
    assert_eq!(cool_row.cooldown_remaining_secs, Some(252));
    assert_eq!(cool_row.cooldown_label.as_deref(), Some("Cooldown 4m 12s"));

    let direct = build_unified_account_row(&snap, &snap.account_sources["src-local"], now);
    assert_eq!(direct.source_id, "src-local");
    assert_eq!(direct.label, "Local account");
}

#[test]
fn cooldown_tick_clamps_to_one_hz_and_formats_countdowns() {
    assert_eq!(COOLDOWN_TICK_INTERVAL, Duration::from_secs(1));
    let base = Instant::now();
    assert!(should_advance_cooldown_tick(None, base));
    for ms in [16u64, 500, 999] {
        assert!(
            !should_advance_cooldown_tick(Some(base), base + Duration::from_millis(ms)),
            "{ms}ms must not advance the 1 Hz tick"
        );
    }
    assert!(should_advance_cooldown_tick(
        Some(base),
        base + Duration::from_millis(1000)
    ));
    assert!(should_advance_cooldown_tick(
        Some(base),
        base + Duration::from_millis(1500)
    ));

    assert_eq!(cooldown_remaining_secs(None, 1_000), None);
    assert_eq!(cooldown_remaining_secs(Some(1_252), 1_000), Some(252));
    assert_eq!(cooldown_remaining_secs(Some(900), 1_000), Some(0));

    assert_eq!(format_cooldown_countdown(3_725), "1h 02m 05s");
    assert_eq!(format_cooldown_countdown(252), "4m 12s");
    assert_eq!(format_cooldown_countdown(45), "45s");
    assert_eq!(format_cooldown_countdown(0), "Ready");
}

#[test]
fn reorder_helpers_preserve_sets_and_reject_noop_or_out_of_bounds() {
    let ids = vec!["a".to_owned(), "b".to_owned(), "c".to_owned()];
    let moved = reorder_source_ids(&ids, 0, 2).expect("drag down");
    assert_eq!(moved, ["b", "c", "a"]);
    let moved = reorder_source_ids(&ids, 2, 0).expect("drag up");
    assert_eq!(moved, ["c", "a", "b"]);
    assert_eq!(reorder_source_ids(&ids, 1, 1), None);
    assert_eq!(reorder_source_ids(&ids, 3, 0), None);
    assert_eq!(reorder_source_ids(&ids, 0, 3), None);
    assert_eq!(reorder_source_ids(&[], 0, 0), None);

    let up = move_source_by_delta(&ids, "b", -1).expect("move b up");
    assert_eq!(up, ["b", "a", "c"]);
    let down = move_source_by_delta(&ids, "b", 1).expect("move b down");
    assert_eq!(down, ["a", "c", "b"]);
    assert_eq!(move_source_by_delta(&ids, "a", -1), None);
    assert_eq!(move_source_by_delta(&ids, "c", 1), None);
    assert_eq!(move_source_by_delta(&ids, "b", 0), None);
    assert_eq!(move_source_by_delta(&ids, "missing", 1), None);
    assert_eq!(move_source_by_delta(&ids, "a", 5), None);
    for new in [&moved, &up, &down] {
        let mut old_sorted = ids.clone();
        let mut new_sorted = new.to_vec();
        old_sorted.sort();
        new_sorted.sort();
        assert_eq!(old_sorted, new_sorted);
    }
}

#[test]
fn build_new_account_source_validates_daemon_rules_without_echoing_secrets() {
    let local = build_new_account_source(&valid_local_draft("src-local", "local-up"), 4)
        .expect("valid local source");
    assert_eq!(local.kind, Some(v1::AccountSourceKind::Local as i32));
    assert_eq!(
        local.refresh_owner,
        Some(v1::AccountRefreshOwner::LocalHarness as i32)
    );
    assert_eq!(local.priority, 4);
    assert!(local.enabled);
    assert_eq!(local.generation, 1);
    assert_eq!(
        local.home_path.as_deref(),
        Some("/srv/akort-state/accounts/claude/src-local")
    );
    assert_eq!(local.base_url, None);
    assert_eq!(local.secret_ref, None);
    assert!(akort_client::Command::add_account_source(None, local.clone()).is_ok());

    let mut blank_local = valid_local_draft("src-local", "local-up");
    blank_local.home_path = "   ".to_owned();
    let blank_err = build_new_account_source(&blank_local, 0)
        .expect_err("blank Local home_path must be rejected instead of fabricating /var/lib/akort");
    assert!(
        !blank_err.contains("/var/lib/akort"),
        "error should not fabricate /var/lib/akort: {blank_err}"
    );

    let proxy = build_new_account_source(&valid_cliproxy_draft("src-proxy", "proxy-up"), 1)
        .expect("valid cliproxy source");
    assert_eq!(proxy.kind, Some(v1::AccountSourceKind::Cliproxy as i32));
    assert_eq!(
        proxy.refresh_owner,
        Some(v1::AccountRefreshOwner::Cliproxy as i32)
    );
    assert_eq!(proxy.base_url.as_deref(), Some("https://proxy.example"));
    assert_eq!(
        proxy.secret_ref.as_deref(),
        Some("keychain:akort/account/claude/src-proxy/api-key")
    );
    assert_eq!(proxy.home_path, None);
    assert!(akort_client::Command::add_account_source(None, proxy.clone()).is_ok());

    let custom = build_new_account_source(&valid_custom_draft("src-custom", "custom-up"), 2)
        .expect("valid custom source");
    assert_eq!(custom.kind, Some(v1::AccountSourceKind::Custom as i32));
    assert_eq!(
        custom.refresh_owner,
        Some(v1::AccountRefreshOwner::None as i32)
    );
    assert_eq!(
        custom.base_url.as_deref(),
        Some("https://gateway.example/v1")
    );
    assert_eq!(custom.secret_ref, None);
    assert_eq!(custom.home_path, None);
    assert!(akort_client::Command::add_account_source(None, custom.clone()).is_ok());

    let mut custom_vault = valid_custom_draft("src-custom", "custom-up");
    custom_vault.secret_scheme = Some("vault".to_owned());
    let custom_vault =
        build_new_account_source(&custom_vault, 2).expect("vault-backed custom source");
    assert_eq!(
        custom_vault.secret_ref.as_deref(),
        Some("vault:akort/account/claude/src-custom/api-key")
    );
    assert!(akort_client::Command::add_account_source(None, custom_vault).is_ok());

    let mut local_v1 = valid_custom_draft("src-v1", "v1-up");
    local_v1.harness_key = "local-v1".to_owned();
    local_v1.base_url = "http://127.0.0.1:8000/v1".to_owned();
    let local_v1 = build_new_account_source(&local_v1, 0).expect("local-v1 maps to local_v1");
    assert_eq!(local_v1.harness_key, "local_v1");
    assert!(akort_client::Command::add_account_source(None, local_v1).is_ok());

    for mut draft in [
        valid_local_draft("src-local", "local-up"),
        valid_cliproxy_draft("src-proxy", "proxy-up"),
        valid_custom_draft("src-custom", "custom-up"),
    ] {
        draft.label = "   ".to_owned();
        assert!(build_new_account_source(&draft, 0).is_err());
    }
    for mut draft in [
        valid_local_draft("src-local", "local-up"),
        valid_cliproxy_draft("src-proxy", "proxy-up"),
        valid_custom_draft("src-custom", "custom-up"),
    ] {
        draft.upstream_identity = String::new();
        assert!(build_new_account_source(&draft, 0).is_err());
    }

    let secret = "sk-ant-secret123";
    let mut raw_proxy = valid_cliproxy_draft("src-proxy", "proxy-up");
    raw_proxy.secret_scheme = Some(secret.to_owned());
    let error = build_new_account_source(&raw_proxy, 0).expect_err("raw scheme rejected");
    assert!(!error.contains(secret), "error echoed secret: {error}");
    assert!(!error.contains("sk-ant"), "error echoed secret: {error}");

    let mut override_proxy = valid_cliproxy_draft("src-proxy", "proxy-up");
    override_proxy.secret_ref_override = secret.to_owned();
    let error = build_new_account_source(&override_proxy, 0).expect_err("raw token rejected");
    assert!(!error.contains(secret), "error echoed secret: {error}");
    assert!(!error.contains("sk-ant"), "error echoed secret: {error}");

    let mut override_custom = valid_custom_draft("src-custom", "custom-up");
    override_custom.secret_ref_override = secret.to_owned();
    let error = build_new_account_source(&override_custom, 0).expect_err("raw token rejected");
    assert!(!error.contains(secret), "error echoed secret: {error}");
    assert!(!error.contains("sk-ant"), "error echoed secret: {error}");

    let mut traversal_home = valid_local_draft("src-local", "local-up");
    traversal_home.home_path = "/var/lib/akort/accounts/claude/../claude/src-local".to_owned();
    assert!(build_new_account_source(&traversal_home, 0).is_err());

    let mut foreign_home = valid_local_draft("src-local", "local-up");
    foreign_home.home_path = "/var/lib/akort/accounts/claude/other".to_owned();
    assert!(build_new_account_source(&foreign_home, 0).is_err());

    let mut traversal_id = valid_local_draft("../escape", "local-up");
    traversal_id.home_path = String::new();
    assert!(build_new_account_source(&traversal_id, 0).is_err());

    let mut bad_url = valid_cliproxy_draft("src-proxy", "proxy-up");
    bad_url.base_url = "http://user:pass@proxy.example?token=1".to_owned();
    assert!(build_new_account_source(&bad_url, 0).is_err());

    let mut missing_url = valid_custom_draft("src-custom", "custom-up");
    missing_url.base_url = String::new();
    assert!(build_new_account_source(&missing_url, 0).is_err());
}

#[gpui::test]
fn shadow_unified_accounts_add_reorder_toggle_remove_roundtrip(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let local = build_new_account_source(&valid_local_draft("src-local", "local-up"), 0)
        .expect("local source");
    let proxy = build_new_account_source(&valid_cliproxy_draft("src-proxy", "proxy-up"), 1)
        .expect("cliproxy source");
    let custom = build_new_account_source(&valid_custom_draft("src-custom", "custom-up"), 2)
        .expect("custom source");
    h.session.update(&mut h.vcx, |s, cx| {
        s.add_account_source(local.clone(), cx);
        s.add_account_source(proxy.clone(), cx);
        s.add_account_source(custom.clone(), cx);
    });
    h.settle_session(cx, "session sees three sources", |s| {
        s.account_sources_for_harness("claude").len() == 3
    });
    let ids = |s: &DesktopSession| -> Vec<String> {
        s.account_sources_for_harness("claude")
            .into_iter()
            .filter_map(|src| src.r#ref.as_ref().map(|r| r.id.clone()))
            .collect()
    };
    assert_eq!(
        h.session.read_with(&h.vcx, |s, _| ids(s)),
        ["src-local", "src-proxy", "src-custom"]
    );

    let reordered = vec![
        "src-custom".to_owned(),
        "src-local".to_owned(),
        "src-proxy".to_owned(),
    ];
    let expected = reordered.clone();
    h.session.update(&mut h.vcx, |s, cx| {
        s.reorder_account_sources("claude", reordered, cx);
    });
    h.settle_session(cx, "reordered account sources", move |s| ids(s) == expected);
    assert_eq!(
        h.session.read_with(&h.vcx, |s, _| ids(s)),
        ["src-custom", "src-local", "src-proxy"]
    );

    let current = h.session.read_with(&h.vcx, |s, _| {
        s.snapshot.account_sources["src-proxy"].clone()
    });
    let mut disabled = current.clone();
    disabled.enabled = false;
    h.session.update(&mut h.vcx, |s, cx| {
        s.update_account_source(disabled, cx);
    });
    h.settle_session(cx, "source disabled", |s| {
        s.snapshot
            .account_sources
            .get("src-proxy")
            .is_some_and(|src| !src.enabled)
    });
    assert_eq!(
        h.session.read_with(&h.vcx, |s, _| s.last_error.clone()),
        None
    );

    h.session.update(&mut h.vcx, |s, cx| {
        s.remove_account_source("src-custom", cx);
    });
    h.settle_session(cx, "source removed", |s| {
        s.snapshot
            .account_sources
            .get("src-custom")
            .is_some_and(|src| !src.enabled)
    });
    h.session.read_with(&h.vcx, |s, _| {
        assert_eq!(s.last_error, None);
        assert_eq!(ids(s), ["src-custom", "src-local", "src-proxy"]);
    });
}

#[gpui::test]
fn unified_accounts_render_pools_and_account_popover(cx: &mut TestAppContext) {
    let _serial = ROUTING_FORM_STATE.lock();
    let mut h = open_harness(cx);
    let local = build_new_account_source(&valid_local_draft("src-local", "local-up"), 0)
        .expect("local source");
    let proxy = build_new_account_source(&valid_cliproxy_draft("src-proxy", "proxy-up"), 1)
        .expect("cliproxy source");
    h.session.update(&mut h.vcx, |s, cx| {
        s.add_account_source(local, cx);
        s.add_account_source(proxy, cx);
    });
    h.settle_session(cx, "session sees rendered sources", |s| {
        s.account_sources_for_harness("claude").len() == 2
    });

    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let rows = h.session.read_with(&h.vcx, |s, _| {
        unified_account_rows_for_harness(&s.snapshot, "claude", now_secs)
    });
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].source_id, "src-local");
    assert_eq!(rows[1].source_id, "src-proxy");

    set_selected_harness("claude");
    h.session.update(&mut h.vcx, |s, cx| {
        open_add_source_form(s, "claude", cx);
        s.open_management(Some(ManagementView::Routing(RoutingTab::Pools)), cx);
    });
    h.vcx.run_until_parked();
    h.session.read_with(&h.vcx, |s, _| {
        assert_eq!(
            s.active_management,
            Some(ManagementView::Routing(RoutingTab::Pools))
        );
    });

    // Overlay a cooldown-bearing snapshot to exercise the <=1 Hz timer without an animation loop.
    let mut cool = build_new_account_source(&valid_custom_draft("src-cool", "cool-up"), 2)
        .expect("cooldown source");
    cool.enabled = true;
    let mut snap = (*h.session.read_with(&h.vcx, |s, _| s.snapshot.clone())).clone();
    let mut sources = (*snap.account_sources).clone();
    sources.insert("src-cool".to_owned(), cool);
    snap.account_sources = Arc::new(sources);
    let mut accounts_map = (*snap.accounts).clone();
    let mut cool_account = v1::Account {
        r#ref: account_ref("src-cool"),
        harness_key: "claude".to_owned(),
        label: "Cool".to_owned(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusCooldown as i32),
        ..Default::default()
    };
    cool_account.resets_at.get_or_insert_default().seconds = now_secs + 252;
    accounts_map.insert("src-cool".to_owned(), cool_account);
    snap.accounts = Arc::new(accounts_map);
    h.session.update(&mut h.vcx, |s, cx| {
        s.snapshot = Arc::new(snap);
        cx.notify();
    });
    h.vcx.run_until_parked();
    h.vcx.executor().advance_clock(Duration::from_secs(1));
    h.vcx.run_until_parked();

    h.session.update(&mut h.vcx, |s, cx| {
        s.toggle_account_popover(cx);
    });
    h.vcx.run_until_parked();
    h.session.read_with(&h.vcx, |s, _| {
        assert!(s.account_popover_open);
    });
}

#[gpui::test]
fn cooldown_ticker_does_not_leak_when_views_disagree_and_skips_zero_remaining(
    cx: &mut TestAppContext,
) {
    let mut h = open_harness(cx);
    let session_id = h.session.entity_id();
    reset_cooldown_ticker_for_test(session_id);

    let notifications = Arc::new(AtomicUsize::new(0));
    let observed = notifications.clone();
    let _sub = h.vcx.update(|_, cx| {
        cx.observe(&h.session, move |_, _| {
            observed.fetch_add(1, Ordering::SeqCst);
        })
    });

    // Simulate 30 frames where Pools and Account Popover disagree on active countdown.
    for _ in 0..30 {
        h.session.update(&mut h.vcx, |_, cx| {
            ensure_cooldown_ticker(true, cx);
            ensure_cooldown_ticker(false, cx);
        });
    }
    h.vcx.run_until_parked();
    assert_eq!(
        notifications.load(Ordering::SeqCst),
        0,
        "no immediate notification before 1s elapses"
    );

    h.vcx.executor().advance_clock(Duration::from_millis(1_100));
    h.vcx.run_until_parked();
    assert_eq!(
        notifications.load(Ordering::SeqCst),
        1,
        "disagreeing views over 30 frames must fire at most 1 notification in 1.1s"
    );

    // Zero or absent remaining seconds must not arm a countdown ticker.
    let local = build_new_account_source(&valid_local_draft("src-zero", "zero-up"), 0)
        .expect("valid local source");
    let now = 1_760_000_000i64;
    let mut zero_account = v1::Account {
        r#ref: account_ref("src-zero"),
        harness_key: "claude".to_owned(),
        label: "Zero".to_owned(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusCooldown as i32),
        ..Default::default()
    };
    zero_account.resets_at.get_or_insert_default().seconds = now;
    let zero_snap =
        accounts_sources_snapshot([local.clone()], [("src-zero".to_owned(), zero_account)], []);
    let zero_row = build_unified_account_row(&zero_snap, &local, now);
    assert!(zero_row.in_cooldown);
    assert_eq!(zero_row.cooldown_remaining_secs, Some(0));
    assert!(!rows_have_active_countdown(&[zero_row]));

    let none_account = v1::Account {
        r#ref: account_ref("src-zero"),
        harness_key: "claude".to_owned(),
        label: "None".to_owned(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusCooldown as i32),
        ..Default::default()
    };
    let none_snap =
        accounts_sources_snapshot([local.clone()], [("src-zero".to_owned(), none_account)], []);
    let none_row = build_unified_account_row(&none_snap, &local, now);
    assert!(none_row.in_cooldown);
    assert_eq!(none_row.cooldown_remaining_secs, None);
    assert!(!rows_have_active_countdown(&[none_row]));

    let mut positive_account = v1::Account {
        r#ref: account_ref("src-zero"),
        harness_key: "claude".to_owned(),
        label: "Active".to_owned(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusCooldown as i32),
        ..Default::default()
    };
    positive_account.resets_at.get_or_insert_default().seconds = now + 1;
    let pos_snap = accounts_sources_snapshot(
        [local.clone()],
        [("src-zero".to_owned(), positive_account)],
        [],
    );
    let pos_row = build_unified_account_row(&pos_snap, &local, now);
    assert_eq!(pos_row.cooldown_remaining_secs, Some(1));
    assert!(rows_have_active_countdown(&[pos_row]));
    reset_cooldown_ticker_for_test(session_id);
}

#[gpui::test]
fn needs_you_confirm_focused_request_approves_model_and_browser_origin(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    h.rt.block_on(async {
        h.controls
            .inject(ScenarioInput::SeedModelApprovalPending {
                request_id: "req-kbd-model".to_owned(),
                agent_id: AGENT_MAP_VIEW.to_owned(),
                mission_id: MISSION_LIVE.to_owned(),
                role_key: "builder".to_owned(),
                model_key: "gpt-6.3-astra".to_owned(),
                account_id: "acct-codex-north".to_owned(),
                account_generation: 1,
                policy_revision: 1,
            })
            .await
            .expect("seed model approval");
    });
    h.settle_session(cx, "seeded model approval visible", |s| {
        s.open_model_approvals()
            .iter()
            .any(|(r, _)| r.r#ref.as_ref().is_some_and(|rf| rf.id == "req-kbd-model"))
    });
    let model_req = h
        .session
        .read_with(&h.vcx, |s, _| s.snapshot.requests["req-kbd-model"].clone());
    h.session.update(&mut h.vcx, |s, cx| {
        confirm_focused_request(s, &model_req, cx);
    });
    h.settle_session(
        cx,
        "model approval resolved via confirm_focused_request",
        |s| {
            s.snapshot
                .requests
                .get("req-kbd-model")
                .is_some_and(|r| r.resolution.is_some())
        },
    );
    assert_eq!(
        h.session.read_with(&h.vcx, |s, _| s.last_error.clone()),
        None
    );

    // Confirming a BrowserOrigin request dispatches AnswerRequest(AllowOnce) into the store.
    let browser_req = owner_request(
        "req-kbd-browser",
        gpui_v1::owner_request::Body::BrowserOrigin(gpui_v1::BrowserOriginApprovalBody {
            binding: Some(tab_binding("bind-kbd", "https://app.internal")),
            tool: Some(gpui_v1::BrowserTool::Navigate as i32),
            target_origin: "https://external.example".to_owned(),
            summary: "Navigate to external docs".to_owned(),
        }),
    );
    let receipts_before = h.store.snapshot().receipts.len();
    h.session.update(&mut h.vcx, |s, cx| {
        confirm_focused_request(s, &browser_req, cx);
    });
    h.settle(
        cx,
        "browser origin confirm dispatches receipt",
        move |snap| snap.receipts.len() > receipts_before,
    );
}

#[test]
fn needs_you_reverse_state_list_capping_bounds_default_render() {
    assert_eq!(
        visible_slice_len(1024, false, MAX_VISIBLE_REVERSE_ITEMS),
        MAX_VISIBLE_REVERSE_ITEMS
    );
    assert_eq!(
        visible_slice_len(1024, true, MAX_VISIBLE_REVERSE_ITEMS),
        1024
    );
    assert_eq!(visible_slice_len(4, false, MAX_VISIBLE_REVERSE_ITEMS), 4);
    assert_eq!(visible_slice_len(0, false, MAX_VISIBLE_REVERSE_ITEMS), 0);
}

#[test]
fn routing_purges_fake_handoffs_mcp_servers_and_default_chains_on_empty_store() {
    let empty = StoreSnapshot::default();
    assert!(build_route_history_rows(&empty, None).is_empty());
    assert!(build_route_history_rows(&empty, Some("codex")).is_empty());
    assert!(build_mcp_server_rows(&[]).is_empty());
    assert!(hydrate_role_fallback_chain(&empty, "implementer").is_empty());
    assert!(hydrate_role_fallback_chain(&empty, "reviewer").is_empty());

    let mut accounts = BTreeMap::new();
    accounts.insert(
        "acct-alpha".to_owned(),
        v1::Account {
            r#ref: account_ref("acct-alpha"),
            harness_key: "codex".to_owned(),
            label: "Alpha".to_owned(),
            ..Default::default()
        },
    );
    accounts.insert(
        "acct-beta".to_owned(),
        v1::Account {
            r#ref: account_ref("acct-beta"),
            harness_key: "codex".to_owned(),
            label: "Beta".to_owned(),
            ..Default::default()
        },
    );
    let mut agents = BTreeMap::new();
    agents.insert(
        "agent-worker-1".to_owned(),
        v1::Agent {
            r#ref: Some(v1::Ref {
                kind: "agent".to_owned(),
                id: "agent-worker-1".to_owned(),
                revision: 1,
                environment_id: ENV_LOCAL.to_owned(),
            }),
            title: "Worker One".to_owned(),
            ..Default::default()
        },
    );
    let mut route_events = BTreeMap::new();
    let mut ev = v1::RouteEvent {
        r#ref: Some(v1::Ref {
            kind: "route_event".to_owned(),
            id: "ev-live-1".to_owned(),
            revision: 1,
            environment_id: ENV_LOCAL.to_owned(),
        }),
        agent_id: "agent-worker-1".to_owned(),
        kind: Some(v1::RouteEventKind::Rollover as i32),
        from_account_key: "acct-alpha".to_owned(),
        to_account_key: "acct-beta".to_owned(),
        reason_code: "quota_5h".to_owned(),
        ..Default::default()
    };
    ev.occurred_at.get_or_insert_default().seconds = 1_760_000_000;
    route_events.insert("ev-live-1".to_owned(), ev);

    let custom_primary = v1::RouteTarget {
        environment_id: ENV_LOCAL.to_owned(),
        harness_key: "opencode".to_owned(),
        model_key: "custom-model".to_owned(),
        pool_key: "pool-custom".to_owned(),
        effort_key: None,
        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
    };
    let mut policies = BTreeMap::new();
    policies.insert(
        "policy-pool-default".to_owned(),
        v1::FallbackPolicy {
            r#ref: Some(v1::Ref {
                kind: "policy".to_owned(),
                id: "policy-pool-default".to_owned(),
                revision: 2,
                environment_id: ENV_LOCAL.to_owned(),
            }),
            scope: Some(v1::fallback_policy::Scope::PoolKey(
                "pool-custom".to_owned(),
            )),
            primary: Some(custom_primary.clone()),
            ..Default::default()
        },
    );
    let live_snap = StoreSnapshot {
        accounts: Arc::new(accounts),
        agents: Arc::new(agents),
        route_events: Arc::new(route_events),
        policies: Arc::new(policies),
        ..Default::default()
    };

    let history = build_route_history_rows(&live_snap, Some("codex"));
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].event_id, "ev-live-1");
    assert_eq!(history[0].agent_id, "agent-worker-1");
    assert!(history[0].summary.contains("Worker One"));
    assert!(history[0].summary.contains("Alpha"));
    assert!(history[0].summary.contains("Beta"));
    assert!(!history[0].summary.contains("Studio hit"));
    assert!(!history[0].timestamp_label.contains("10:42"));
    assert!(build_route_history_rows(&live_snap, Some("claude")).is_empty());

    let hydrated = hydrate_role_fallback_chain(&live_snap, "implementer");
    assert_eq!(hydrated, vec![custom_primary]);

    let mcp_rows = build_mcp_server_rows(&[
        v1::McpServer {
            server_key: "github".to_owned(),
            label: "GitHub".to_owned(),
            transport_key: "stdio".to_owned(),
            state: Some(v1::McpServerState::Enabled as i32),
            tool_count: 12,
            ..Default::default()
        },
        v1::McpServer {
            server_key: "linear".to_owned(),
            label: "Linear".to_owned(),
            transport_key: "http".to_owned(),
            state: Some(v1::McpServerState::Disabled as i32),
            tool_count: 4,
            ..Default::default()
        },
    ]);
    assert_eq!(mcp_rows.len(), 2);
    assert_eq!(mcp_rows[0].server_key, "github");
    assert_eq!(mcp_rows[0].state_label, "Enabled");
    assert_eq!(mcp_rows[1].server_key, "linear");
    assert_eq!(mcp_rows[1].state_label, "Disabled");
}

#[test]
fn forge_cli_command_shell_quotes_paths_with_spaces_and_metacharacters() {
    assert_eq!(
        forge_ref_cli_command("file:/run/secrets/gh").as_deref(),
        Ok("akortd --forge-token github=file:/run/secrets/gh")
    );
    assert_eq!(
        forge_ref_cli_command("file:/Users/alice/My Secrets/gh token").as_deref(),
        Ok("akortd --forge-token 'github=file:/Users/alice/My Secrets/gh token'")
    );
    assert_eq!(
        forge_ref_cli_command("file:/tmp/a'b$(whoami);rm -rf /").as_deref(),
        Ok("akortd --forge-token 'github=file:/tmp/a'\\''b$(whoami);rm -rf /'")
    );
    assert_eq!(
        format_forge_cli_command(&ForgeCredentialSourceView::File(
            "/var/run/secret$1`id`".to_owned()
        ))
        .as_deref(),
        Some("akortd --forge-token 'github=file:/var/run/secret$1`id`'")
    );
}

#[test]
fn bridge_token_formatter_shows_non_secret_metadata_and_handles_rejected_receipts() {
    let mut response = v1::MintBridgeTokenResponse {
        token_id: "btok-42".to_owned(),
        token_path: "/state/bridge.token".to_owned(),
        expires_at: None,
        receipt: Some(v1::Receipt {
            phase: Some(v1::ReceiptPhase::Completed as i32),
            ..Default::default()
        }),
    };
    response.expires_at.get_or_insert_default().seconds = 1_760_000_000;
    let display = format_bridge_token_response("profile-1", &response).expect("valid display");
    assert_eq!(display.token_id, "btok-42");
    assert_eq!(display.token_path, "/state/bridge.token");
    assert_eq!(display.profile_id, "profile-1");
    assert!(display.expires_at_label.contains("UTC"));

    let rejected = v1::MintBridgeTokenResponse {
        token_id: String::new(),
        token_path: String::new(),
        expires_at: None,
        receipt: Some(v1::Receipt {
            phase: Some(v1::ReceiptPhase::Rejected as i32),
            issue: Some(v1::Issue {
                code: Some(v1::IssueCode::PermissionDenied as i32),
                ..Default::default()
            }),
            ..Default::default()
        }),
    };
    let err = format_bridge_token_response("profile-1", &rejected).expect_err("rejected receipt");
    assert!(err.contains("permission denied"), "unexpected error: {err}");
}

#[gpui::test]
fn shadow_routing_renders_live_mcp_servers_and_empty_states_without_fakes(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let session_id = h.session.entity_id();
    reset_mcp_cache_for_test(session_id);

    h.session.update(&mut h.vcx, |s, cx| {
        s.open_management(Some(ManagementView::Routing(RoutingTab::Mcp)), cx);
    });
    h.settle_session(cx, "live mcp servers fetched", |_| {
        cached_mcp_servers_for_session(session_id).is_some_and(|rows| !rows.is_empty())
    });
    let rows = cached_mcp_servers_for_session(session_id).expect("cached mcp servers");
    let keys: Vec<&str> = rows.iter().map(|r| r.server_key.as_str()).collect();
    assert!(keys.contains(&"github"), "keys: {keys:?}");
    assert!(keys.contains(&"linear"), "keys: {keys:?}");
    for fake in [
        "Route fixtures",
        "Design library",
        "Release notes",
        "Old search",
    ] {
        assert!(
            rows.iter().all(|r| r.label != fake),
            "fake MCP server leaked: {fake}"
        );
    }

    let initial_fetch_count = mcp_fetch_count_for_session(session_id);
    assert_eq!(initial_fetch_count, 1);
    h.session.update(&mut h.vcx, |s, cx| {
        let mut bumped = (*s.snapshot).clone();
        bumped.revision += 5;
        s.snapshot = Arc::new(bumped);
        cx.notify();
    });
    h.drive_rt(cx);
    assert_eq!(
        mcp_fetch_count_for_session(session_id),
        initial_fetch_count,
        "unrelated snapshot revision bumps must not re-fetch MCP servers"
    );

    h.session.update(&mut h.vcx, |s, cx| {
        toggle_mcp_server_state(s, "nonexistent-mcp", false, cx);
    });
    assert!(
        mcp_pending_toggles_for_session(session_id).contains("nonexistent-mcp"),
        "pending toggle state must be tracked while in flight"
    );
    h.settle_session(cx, "mcp toggle failure surfaced", |_| {
        mcp_toggle_error_for_session(session_id).is_some()
            && !mcp_pending_toggles_for_session(session_id).contains("nonexistent-mcp")
    });
    let toggle_err = mcp_toggle_error_for_session(session_id).expect("toggle error");
    assert!(
        toggle_err.contains("set mcp server"),
        "unexpected toggle error: {toggle_err}"
    );
    h.session.update(&mut h.vcx, |s, cx| {
        let mut bumped = (*s.snapshot).clone();
        bumped.revision += 1;
        s.snapshot = Arc::new(bumped);
        cx.notify();
    });
    h.drive_rt(cx);
    assert_eq!(
        mcp_toggle_error_for_session(session_id).as_deref(),
        Some(toggle_err.as_str()),
        "toggle error must survive re-renders until dismissed or retried"
    );
    dismiss_mcp_toggle_error(session_id);
    assert_eq!(mcp_toggle_error_for_session(session_id), None);

    h.session.update(&mut h.vcx, |s, cx| {
        toggle_mcp_server_state(s, "github", false, cx);
    });
    h.settle_session(cx, "mcp disable refreshed server list", |_| {
        mcp_fetch_count_for_session(session_id) > initial_fetch_count
            && cached_mcp_servers_for_session(session_id)
                .is_some_and(|rows| rows.iter().any(|r| r.server_key == "github" && !r.enabled))
    });

    h.session.update(&mut h.vcx, |s, cx| {
        s.snapshot = Arc::new(StoreSnapshot::default());
        s.open_management(Some(ManagementView::Routing(RoutingTab::Pools)), cx);
    });
    h.vcx.run_until_parked();
    h.session.update(&mut h.vcx, |s, cx| {
        s.open_management(Some(ManagementView::Routing(RoutingTab::Roles)), cx);
    });
    h.vcx.run_until_parked();
    reset_mcp_cache_for_test(session_id);
}

#[gpui::test]
fn shadow_local_account_login_dispatches_rpc_surfaces_status_and_errors_honestly(
    cx: &mut TestAppContext,
) {
    let mut h = open_harness(cx);
    let session_id = h.session.entity_id();
    clear_local_login_state(session_id);
    let local = build_new_account_source(&valid_local_draft("src-cli-local", "local-up"), 0)
        .expect("local source");
    let proxy = build_new_account_source(&valid_cliproxy_draft("src-cli-proxy", "proxy-up"), 1)
        .expect("proxy source");
    h.session.update(&mut h.vcx, |s, cx| {
        s.add_account_source(local, cx);
        s.add_account_source(proxy, cx);
    });
    h.settle_session(cx, "local and proxy sources visible", |s| {
        s.account_sources_for_harness("claude").len() == 2
    });
    let accounts_before = h
        .session
        .read_with(&h.vcx, |s, _| s.snapshot.accounts.len());

    h.session.update(&mut h.vcx, |s, cx| {
        s.last_error = Some("unbind tab: unrelated error".to_owned());
        trigger_local_account_login(s, "src-cli-local", "claude", None, None, cx);
        let mut snap = (*s.snapshot).clone();
        let mut receipts = (*snap.receipts).clone();
        receipts.insert(
            "unrelated-failed-cmd".to_owned(),
            v1::Receipt {
                client_request_id: "unrelated-failed-cmd".to_owned(),
                phase: Some(v1::ReceiptPhase::Rejected as i32),
                issue: Some(v1::Issue {
                    code: Some(v1::IssueCode::PermissionDenied as i32),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        snap.receipts = Arc::new(receipts);
        s.snapshot = Arc::new(snap);
        cx.notify();
    });
    assert!(matches!(
        local_login_state(session_id),
        LocalLoginUiState::Launching { .. }
    ));
    h.settle_session(cx, "local login launched for existing source", |_| {
        matches!(
            local_login_state(session_id),
            LocalLoginUiState::Launched { .. }
        )
    });
    match local_login_state(session_id) {
        LocalLoginUiState::Launched {
            session_id: login_session_id,
            ..
        } => {
            assert!(
                login_session_id.starts_with("local-login-"),
                "unexpected session_id: {login_session_id}"
            );
        }
        other => panic!("expected Launched despite unrelated failed receipt, got {other:?}"),
    }
    assert_eq!(
        h.session
            .read_with(&h.vcx, |s, _| s.snapshot.accounts.len()),
        accounts_before,
        "launching CLI login must never fabricate a logged-in account"
    );

    h.session.update(&mut h.vcx, |s, cx| {
        trigger_local_account_login(s, "", "codex", Some("work".to_owned()), None, cx);
        clear_local_login_state(session_id);
    });
    h.drive_rt(cx);
    assert_eq!(
        local_login_state(session_id),
        LocalLoginUiState::Idle,
        "dismissing an in-flight login must ignore its stale completion"
    );

    h.session.update(&mut h.vcx, |s, cx| {
        trigger_local_account_login(s, "", "codex", Some("work".to_owned()), None, cx);
    });
    h.settle_session(cx, "new local login launched by provider", |_| {
        matches!(
            local_login_state(session_id),
            LocalLoginUiState::Launched { .. }
        )
    });

    h.session.update(&mut h.vcx, |s, cx| {
        trigger_local_account_login(s, "src-cli-proxy", "claude", None, None, cx);
    });
    h.settle_session(cx, "non-local source login rejected", |_| {
        matches!(
            local_login_state(session_id),
            LocalLoginUiState::Failed { .. }
        )
    });

    h.session.update(&mut h.vcx, |s, cx| {
        trigger_local_account_login(s, "", "invalid-provider", None, None, cx);
    });
    h.settle_session(cx, "invalid provider login rejected", |_| {
        matches!(
            local_login_state(session_id),
            LocalLoginUiState::Failed { .. }
        )
    });
    clear_local_login_state(session_id);
}

#[gpui::test]
fn shadow_settings_bridge_token_mints_rotates_and_handles_errors_without_secrets(
    cx: &mut TestAppContext,
) {
    let mut h = open_harness(cx);
    let session_id = h.session.entity_id();
    h.vcx
        .update(|_, cx| reset_bridge_token_ui_state(session_id, cx));
    h.session.update(&mut h.vcx, |s, cx| {
        s.set_settings_open(true, cx);
        s.set_settings_tab(SettingsTab::Remote, cx);
    });
    h.vcx.run_until_parked();

    h.session.update(&mut h.vcx, |s, cx| {
        trigger_mint_bridge_token(s, "profile-browser", Some(3600), cx);
    });
    assert!(matches!(
        h.vcx
            .read(|cx| bridge_token_ui_state(session_id, cx))
            .pending,
        Some(BridgeOperation::Minting { .. })
    ));
    let deadline = Instant::now() + Duration::from_secs(5);
    let first = loop {
        if let BridgeTokenState::Minted(display) = h
            .vcx
            .read(|cx| bridge_token_ui_state(session_id, cx))
            .confirmed
        {
            break display;
        }
        assert!(Instant::now() < deadline, "timed out minting bridge token");
        h.drive_rt(cx);
    };
    assert!(first.token_id.starts_with("btok-"), "{}", first.token_id);
    assert_eq!(first.token_path, "/state/bridge.token");
    assert_eq!(first.profile_id, "profile-browser");
    assert!(first.expires_at_label.contains("UTC"));

    h.session.update(&mut h.vcx, |s, cx| {
        trigger_mint_bridge_token(s, "profile-browser", Some(7200), cx);
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    let rotated = loop {
        if let BridgeTokenState::Minted(display) = h
            .vcx
            .read(|cx| bridge_token_ui_state(session_id, cx))
            .confirmed
            && display.token_id != first.token_id
        {
            break display;
        }
        assert!(Instant::now() < deadline, "timed out rotating bridge token");
        h.drive_rt(cx);
    };
    assert_ne!(rotated.token_id, first.token_id);

    h.session.update(&mut h.vcx, |s, cx| {
        trigger_revoke_bridge_token(s, &rotated.token_id, cx);
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if h.vcx
            .read(|cx| bridge_token_ui_state(session_id, cx))
            .confirmed
            == BridgeTokenState::Revoked
        {
            break;
        }
        assert!(Instant::now() < deadline, "timed out revoking bridge token");
        h.drive_rt(cx);
    }

    h.session.update(&mut h.vcx, |s, cx| {
        trigger_mint_bridge_token(s, "bad:profile", Some(60), cx);
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    let bad_profile_err = loop {
        if let Some(err) = h.vcx.read(|cx| bridge_token_ui_state(session_id, cx)).error {
            break err;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for bad profile error"
        );
        h.drive_rt(cx);
    };
    assert!(bad_profile_err.contains("profile_id"), "{bad_profile_err}");

    h.session.update(&mut h.vcx, |s, cx| {
        trigger_mint_bridge_token(s, "profile-browser", Some(0), cx);
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    let bad_ttl_err = loop {
        if let Some(err) = h.vcx.read(|cx| bridge_token_ui_state(session_id, cx)).error {
            break err;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for bad ttl error"
        );
        h.drive_rt(cx);
    };
    assert!(bad_ttl_err.contains("ttl_secs"), "{bad_ttl_err}");
    h.vcx
        .update(|_, cx| reset_bridge_token_ui_state(session_id, cx));
}

#[gpui::test]
fn shadow_settings_reset_to_strict_dispatches_real_policy_and_rejects_empty_draft(
    cx: &mut TestAppContext,
) {
    let mut h = open_harness(cx);
    let session_id = h.session.entity_id();
    h.vcx.update(|_, cx| {
        set_model_policy_editor_draft_for_test(session_id, "", "", cx);
    });
    let empty_res = h.session.update(&mut h.vcx, |s, cx| {
        reset_model_policy_editor_to_strict(s, cx)
    });
    assert!(empty_res.is_err());
    let (notice, err) = h
        .vcx
        .read(|cx| model_policy_editor_feedback(session_id, cx));
    assert_eq!(
        notice, None,
        "must never claim submission when nothing was sent"
    );
    assert!(err.is_some());

    h.session.update(&mut h.vcx, |s, cx| {
        s.set_model_approval_policy(
            gpui_v1::ModelApprovalPolicy {
                role_key: "builder".to_owned(),
                model_key: "gpt-6.3-astra".to_owned(),
                require_owner_approval: false,
                min_remaining_quota_pct: Some(20),
                policy_revision: 1,
            },
            cx,
        );
    });
    h.settle_session(cx, "permissive policy stored", |s| {
        s.model_approval_policy("builder", "gpt-6.3-astra")
            .is_some_and(|p| !p.require_owner_approval && p.min_remaining_quota_pct == Some(20))
    });

    h.vcx.update(|_, cx| {
        set_model_policy_editor_draft_for_test(session_id, "builder", "gpt-6.3-astra", cx);
    });
    let dispatched = h
        .session
        .update(&mut h.vcx, |s, cx| {
            reset_model_policy_editor_to_strict(s, cx)
        })
        .expect("reset to strict dispatches policy");
    assert!(dispatched.require_owner_approval);
    assert_eq!(dispatched.min_remaining_quota_pct, None);

    h.settle_session(cx, "strict policy confirmed by daemon", |s| {
        s.model_approval_policy("builder", "gpt-6.3-astra")
            .is_some_and(|p| p.require_owner_approval && p.min_remaining_quota_pct.is_none())
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (notice, err) = h
            .vcx
            .read(|cx| model_policy_editor_feedback(session_id, cx));
        if err.is_none()
            && notice
                .as_deref()
                .is_some_and(|n| n.contains("always asks for approval now"))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out resolving strict reset notice"
        );
        h.drive_rt(cx);
    }
}

/// Routing form state is process-wide and keyed by entity id, which repeats across test apps.
static ROUTING_FORM_STATE: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

#[gpui::test]
fn shadow_add_source_notice_resolves_and_does_not_borrow_unrelated_session_error(
    cx: &mut TestAppContext,
) {
    let _serial = ROUTING_FORM_STATE.lock();
    let mut h = open_harness(cx);
    let session_id = h.session.entity_id();
    reset_add_source_submission_state(session_id);
    h.session.update(&mut h.vcx, |s, cx| {
        s.last_error = Some("unbind tab: unrelated error".to_owned());
        submit_add_account_source(s, valid_local_draft("src-f876-ok", "f876-up"), 0, cx);
    });
    assert!(matches!(
        add_source_submission_state(session_id),
        AddSourceSubmissionState::Pending { ref source_id, .. } if source_id == "src-f876-ok"
    ));

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match add_source_submission_state(session_id) {
            AddSourceSubmissionState::Succeeded { source_id, .. } => {
                assert_eq!(source_id, "src-f876-ok");
                break;
            }
            AddSourceSubmissionState::Failed { message } => {
                panic!("add-source must not borrow unrelated session error: {message}");
            }
            _ => {
                assert!(
                    Instant::now() < deadline,
                    "add-source pending notice never resolved"
                );
                h.drive_rt(cx);
            }
        }
    }
    h.settle_session(cx, "added source refreshed", |s| {
        s.account_sources_for_harness("claude")
            .iter()
            .any(|src| src.r#ref.as_ref().is_some_and(|r| r.id == "src-f876-ok"))
    });

    h.session.update(&mut h.vcx, |s, cx| {
        submit_add_account_source(s, valid_local_draft("src-f876-ok", "f876-up"), 1, cx);
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let AddSourceSubmissionState::Failed { message } =
            add_source_submission_state(session_id)
        {
            assert!(
                !message.contains("unbind tab"),
                "borrowed wrong error: {message}"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "duplicate add-source failure never resolved"
        );
        h.drive_rt(cx);
    }
    reset_add_source_submission_state(session_id);
}
