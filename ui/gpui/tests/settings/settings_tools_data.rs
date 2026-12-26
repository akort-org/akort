use akort_client::StoreSnapshot;
use akort_gpui::session::SettingsPage;
use akort_gpui::v1;
use akort_gpui::v1 as gpui_v1;
use akort_gpui::views::routing::{
    cached_mcp_servers_for_session, dismiss_mcp_toggle_error, mcp_fetch_count_for_session,
    mcp_pending_toggles_for_session, mcp_toggle_error_for_session, reset_mcp_cache_for_test,
    toggle_mcp_server_state,
};
use akort_gpui::views::settings::{
    BridgeOperation, BridgeTokenState, ForgeCredentialSourceView, ForgeCredentialStatusView,
    UpdatePolicyPatch, bridge_token_ui_state, build_updated_policy, forge_ref_cli_command,
    format_bridge_token_response, format_forge_cli_command, parse_forge_credential_ref,
    redact_forge_display, reset_bridge_token_ui_state, trigger_mint_bridge_token,
    trigger_revoke_bridge_token, update_banner_summary,
};
use gpui::TestAppContext;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::approvals_support::open_harness;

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
    assert!(available.detail.contains("Version 1.2.0"));
    assert!(!available.is_ready);
    assert!(!available.is_error);

    let mut staging_status = status(gpui_v1::UpdatePhase::Staging);
    staging_status.progress = Some(gpui_v1::UpdateProgress {
        downloaded_bytes: 25,
        total_bytes: 100,
    });
    let staging = update_banner_summary(Some(&staging_status));
    assert_eq!(staging.badge, "Downloading");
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
    assert_eq!(staged.badge, "Update ready");
    assert!(staged.detail.contains("Version 1.2.3"));
    assert!(staged.is_ready);
    assert!(!staged.is_error);

    let draining = update_banner_summary(Some(&status(gpui_v1::UpdatePhase::Draining)));
    assert_eq!(draining.badge, "Waiting for agents");

    let rolled_back = update_banner_summary(Some(&status(gpui_v1::UpdatePhase::RolledBack)));
    assert_eq!(rolled_back.badge, "Update undone");
    assert!(rolled_back.detail.contains("previous one was restored"));
    assert!(rolled_back.is_error);

    let mut failed_status = status(gpui_v1::UpdatePhase::Failed);
    failed_status.last_error = Some("signature mismatch".to_owned());
    let failed = update_banner_summary(Some(&failed_status));
    assert_eq!(failed.badge, "Update failed");
    assert!(failed.detail.contains("signature mismatch"));
    assert!(failed.is_error);

    let idle = update_banner_summary(Some(&status(gpui_v1::UpdatePhase::Idle)));
    assert_eq!(idle.badge, "Not checked yet", "never claimed up to date");
    let mut checked_status = status(gpui_v1::UpdatePhase::Idle);
    checked_status
        .last_checked_at
        .get_or_insert_default()
        .seconds = 1_760_000_000;
    let checked = update_banner_summary(Some(&checked_status));
    assert_eq!(checked.badge, "Up to date");
    checked_status.last_error = Some("no route to the release server".to_owned());
    let failed_check = update_banner_summary(Some(&checked_status));
    assert_eq!(failed_check.badge, "Last try failed");
    assert!(failed_check.is_error && failed_check.detail.contains("no route"));

    let none = update_banner_summary(None);
    assert_eq!(none.badge, "Status unknown");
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

    for path in [r"C:\Users\dev\gh.txt", "c:/secrets/gh"] {
        assert_eq!(
            parse_forge_credential_ref(&format!("file:{path}")),
            Ok(ForgeCredentialSourceView::File(path.to_owned()))
        );
    }

    let secrets = [
        "ghp_F264SECRET0123456789abcdefghij",
        "github_pat_F264SECRET0123456789",
        "bare-string-not-a-ref",
        "env:1NOTVALID",
        "file:relative/path",
        "file:C:relative",
        r"file:\\server\share\gh",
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
        s.open_settings(SettingsPage::Tools, cx);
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
        toggle_err.contains("nonexistent-mcp was not turned off"),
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
        s.open_settings(SettingsPage::Accounts, cx);
    });
    h.vcx.run_until_parked();
    h.session.update(&mut h.vcx, |s, cx| {
        s.open_settings(SettingsPage::Models, cx);
    });
    h.vcx.run_until_parked();
    reset_mcp_cache_for_test(session_id);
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
        s.open_settings(SettingsPage::Tools, cx);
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
