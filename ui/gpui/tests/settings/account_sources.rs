use akort_client::shadow::atlas::{ACCOUNT_CLAUDE_MAX, ACCOUNT_CLAUDE_TEAM};
use akort_gpui::session::{DesktopSession, SettingsPage};
use akort_gpui::v1;
use akort_gpui::views::routing::{
    AddSourceSubmissionState, COOLDOWN_TICK_INTERVAL, LocalLoginUiState,
    add_source_submission_state, build_new_account_source, build_unified_account_row,
    clear_local_login_state, cooldown_remaining_secs, ensure_cooldown_ticker,
    format_cooldown_countdown, local_login_state, move_source_by_delta, open_add_source_form,
    reorder_source_ids, reset_add_source_submission_state, reset_cooldown_ticker_for_test,
    rows_have_active_countdown, should_advance_cooldown_tick, submit_add_account_source,
    trigger_local_account_login, unified_account_rows_for_harness,
};
use gpui::TestAppContext;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::approvals_support::{
    account_ref, accounts_sources_snapshot, open_harness, valid_cliproxy_draft, valid_custom_draft,
    valid_local_draft,
};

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
fn an_unnamed_sign_in_shows_a_typed_identity_and_never_a_made_up_one() {
    let label_of = |identity: &str| {
        let mut source = build_new_account_source(&valid_local_draft("src-local", identity), 0)
            .expect("valid local source");
        source.label = String::new();
        let snap = accounts_sources_snapshot([source.clone()], [], []);
        build_unified_account_row(&snap, &source, 0).label
    };
    assert_eq!(label_of("you@example.com"), "Local · you@example.com");
    assert_eq!(label_of("local-up"), "Local · local-up");
    for made_up in [
        "local:claude:work",
        "claude-acct:0f8fad5b-d9cb-469f-a165-70867728950e",
        "codex-email:0123456789abcdef0123456789abcdef",
        "custom:src-local",
        "proxy:src-local",
    ] {
        assert_eq!(label_of(made_up), "Local", "{made_up}");
    }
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
    assert_eq!(
        proxy.client_key_ref.as_deref(),
        Some("vault:akort/account/claude/src-proxy/client-key/a")
    );
    assert!(akort_client::Command::add_account_source(None, proxy.clone()).is_ok());
    let mut one_key = valid_cliproxy_draft("src-proxy", "proxy-up");
    one_key.client_key_ref = None;
    assert_eq!(
        build_new_account_source(&one_key, 1),
        Err("Paste the client API key first.".to_owned())
    );
    one_key.harness_key = "codex".to_owned();
    assert!(build_new_account_source(&one_key, 1).is_ok());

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
    let gateway = build_new_account_source(&valid_cliproxy_draft("src-gateway", "gateway-up"), 2)
        .expect("second cliproxy source");
    h.session.update(&mut h.vcx, |s, cx| {
        s.add_account_source(local.clone(), cx);
        s.add_account_source(proxy.clone(), cx);
        s.add_account_source(gateway.clone(), cx);
    });
    h.settle_session(cx, "session sees the added sources", |s| {
        s.account_sources_for_harness("claude").len() == 5
    });
    let ids = |s: &DesktopSession| -> Vec<String> {
        s.account_sources_for_harness("claude")
            .into_iter()
            .filter_map(|src| src.r#ref.as_ref().map(|r| r.id.clone()))
            .collect()
    };
    assert_eq!(
        h.session.read_with(&h.vcx, |s, _| ids(s)),
        [
            "src-local",
            "src-proxy",
            "src-gateway",
            ACCOUNT_CLAUDE_MAX,
            ACCOUNT_CLAUDE_TEAM
        ]
    );

    let reordered = vec![
        "src-gateway".to_owned(),
        "src-local".to_owned(),
        "src-proxy".to_owned(),
        ACCOUNT_CLAUDE_MAX.to_owned(),
        ACCOUNT_CLAUDE_TEAM.to_owned(),
    ];
    let expected = reordered.clone();
    h.session.update(&mut h.vcx, |s, cx| {
        s.reorder_account_sources("claude", reordered, cx);
    });
    h.settle_session(cx, "reordered account sources", move |s| ids(s) == expected);
    assert_eq!(
        h.session.read_with(&h.vcx, |s, _| ids(s)),
        [
            "src-gateway",
            "src-local",
            "src-proxy",
            ACCOUNT_CLAUDE_MAX,
            ACCOUNT_CLAUDE_TEAM
        ]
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
        s.remove_account_source("src-gateway", cx);
    });
    h.settle_session(cx, "source removed", |s| {
        s.snapshot
            .account_sources
            .get("src-gateway")
            .is_some_and(|src| !src.enabled)
    });
    h.session.read_with(&h.vcx, |s, _| {
        assert_eq!(s.last_error, None);
        assert_eq!(
            ids(s),
            [
                "src-gateway",
                "src-local",
                "src-proxy",
                ACCOUNT_CLAUDE_MAX,
                ACCOUNT_CLAUDE_TEAM
            ]
        );
    });
}

#[gpui::test]
fn unified_accounts_render_pools_and_account_popover(cx: &mut TestAppContext) {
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
        s.account_sources_for_harness("claude").len() == 4
    });

    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let rows = h.session.read_with(&h.vcx, |s, _| {
        unified_account_rows_for_harness(&s.snapshot, "claude", now_secs)
    });
    let ids: Vec<&str> = rows.iter().map(|row| row.source_id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "src-local",
            "src-proxy",
            ACCOUNT_CLAUDE_MAX,
            ACCOUNT_CLAUDE_TEAM
        ]
    );

    h.session.update(&mut h.vcx, |s, cx| {
        open_add_source_form(s, "claude", cx);
    });
    h.vcx.run_until_parked();
    h.session.update(&mut h.vcx, |s, cx| {
        assert_eq!(
            s.settings_page,
            SettingsPage::AddAccount(Some("claude".to_owned()))
        );
        s.open_settings(SettingsPage::Provider("claude".to_owned()), cx);
    });
    h.vcx.run_until_parked();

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
        ["src-cli-local", "src-cli-proxy"].iter().all(|id| {
            s.snapshot.account_sources.contains_key(*id) && s.snapshot.accounts.contains_key(*id)
        })
    });
    let accounts_before = h
        .session
        .read_with(&h.vcx, |s, _| s.snapshot.accounts.len());

    h.session.update(&mut h.vcx, |s, cx| {
        s.set_last_error_for_test(Some("unbind tab: unrelated error".to_owned()));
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
fn shadow_add_source_notice_resolves_and_does_not_borrow_unrelated_session_error(
    cx: &mut TestAppContext,
) {
    let mut h = open_harness(cx);
    let session_id = h.session.entity_id();
    reset_add_source_submission_state(session_id);
    h.session.update(&mut h.vcx, |s, cx| {
        s.set_last_error_for_test(Some("unbind tab: unrelated error".to_owned()));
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
