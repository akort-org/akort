//! App, Keyboard and Tools: every control reaches its RPC, and nothing claims what the host did not say.

use std::sync::Arc;

use akort_client::StoreSnapshot;
use akort_gpui::session::{
    BackgroundHost, BackgroundMode, DesktopSession, SettingsAnchor, SettingsPage, TrayIcon,
};
use akort_gpui::v1;
use akort_gpui::views::routing::{cached_mcp_servers_for_session, reset_mcp_cache_for_test};
use akort_gpui::views::settings::{
    BridgeTokenState, bridge_token_ui_state, reset_bridge_token_ui_state,
};
use akort_gpui::views::shortcuts::register_keybindings;
use gpui::{Bounds, Context, Modifiers, Pixels, TestAppContext, px, size};

use crate::approvals_support::{Harness, open_harness};
use v1::UpdatePhase as Phase;

const REVISION: &str = "0123456789abcdef0123456789abcdef01234567";

struct Page<'a> {
    h: Harness,
    cx: &'a mut TestAppContext,
}

fn leak(id: impl Into<String>) -> &'static str {
    Box::leak(id.into().into_boxed_str())
}

impl<'a> Page<'a> {
    fn open(cx: &'a mut TestAppContext, page: SettingsPage) -> Self {
        cx.update(register_keybindings);
        let h = open_harness(cx);
        let mut page_ = Self { h, cx };
        page_.resize(1512.0, 1500.0);
        page_.act(|s, cx| s.open_settings(page, cx));
        page_.drive();
        page_
    }

    fn resize(&mut self, w: f32, h: f32) {
        self.h.vcx.simulate_resize(size(px(w), px(h)));
        self.h.vcx.run_until_parked();
    }

    fn act<T>(
        &mut self,
        f: impl FnOnce(&mut DesktopSession, &mut Context<DesktopSession>) -> T,
    ) -> T {
        let result = self.h.session.update(&mut self.h.vcx, f);
        self.h.vcx.run_until_parked();
        result
    }

    fn edit(&mut self, edit: impl FnOnce(&mut StoreSnapshot)) {
        self.act(|s, cx| {
            edit(Arc::make_mut(&mut s.snapshot));
            cx.notify();
        });
    }

    fn drive(&mut self) {
        for _ in 0..6 {
            self.h.drive_rt(self.cx);
        }
    }

    fn has(&mut self, id: impl Into<String>) -> bool {
        self.h.vcx.debug_bounds(leak(id)).is_some()
    }

    fn bounds(&mut self, id: impl Into<String>) -> Bounds<Pixels> {
        let id = leak(id);
        self.h
            .vcx
            .debug_bounds(id)
            .unwrap_or_else(|| panic!("{id} is on screen"))
    }

    fn click(&mut self, id: impl Into<String>) {
        let center = self.bounds(id).center();
        self.h.vcx.simulate_click(center, Modifiers::none());
        self.h.vcx.run_until_parked();
    }

    fn click_and_drive(&mut self, id: impl Into<String>) {
        self.click(id);
        self.drive();
    }

    fn sent(&self, method: &str) -> u64 {
        self.h.controls.dispatch_count(method)
    }

    fn policy(&mut self) -> v1::UpdatePolicy {
        self.act(|s, _| s.update_status().and_then(|status| status.policy.clone()))
            .expect("the policy is loaded")
    }

    fn show_update(&mut self, edit: impl FnOnce(&mut v1::UpdateStatus)) {
        self.edit(|snapshot| {
            let mut status = snapshot
                .update_status
                .as_deref()
                .cloned()
                .unwrap_or_default();
            edit(&mut status);
            snapshot.update_status = Some(Arc::new(status));
        });
    }

    fn assert_fits(&mut self, id: &str) {
        let view = self.bounds("settings-scroll");
        let bounds = self.bounds(id);
        assert!(
            bounds.left() >= view.left() && bounds.right() <= view.right(),
            "{id}: {bounds:?} in {view:?}"
        );
    }
}

fn candidate(version: &str) -> v1::UpdateCandidate {
    v1::UpdateCandidate {
        version: version.to_owned(),
        changelog: "Faster start.".to_owned(),
        ..Default::default()
    }
}

#[gpui::test]
fn every_update_setting_reaches_the_host(cx: &mut TestAppContext) {
    let mut page = Page::open(cx, SettingsPage::App);
    let before = page.policy();
    let writes = page.sent("set_update_policy");
    page.click_and_drive("settings-update-auto-check");
    page.click_and_drive("settings-update-auto-stage");
    page.click_and_drive("settings-update-channel-beta");
    page.click("settings-update-wait");
    page.click("settings-update-grace");
    page.click_and_drive("settings-update-grace-option-2");
    assert_eq!(page.sent("set_update_policy"), writes + 4);
    let after = page.policy();
    assert_eq!(after.auto_check, !before.auto_check);
    assert_eq!(after.auto_stage, !before.auto_stage);
    assert_eq!(after.channel, Some(v1::UpdateChannel::Beta as i32));
    assert_eq!(after.drain_grace_secs, 120);
    assert_eq!(after.manifest_url, before.manifest_url);
}

#[gpui::test]
fn the_layout_card_changes_the_layout(cx: &mut TestAppContext) {
    let mut page = Page::open(cx, SettingsPage::App);
    page.click("settings-toggle-sidebar");
    assert!(page.act(|s, _| s.sidebar_collapsed));
    page.act(|s, cx| s.set_portrait_fraction(0.7, cx));
    page.click("settings-reset-layout");
    let (collapsed, fraction) = page.act(|s, _| (s.sidebar_collapsed, s.portrait_fraction));
    assert!(!collapsed && (fraction - 0.45).abs() < f32::EPSILON);
}

#[gpui::test]
fn the_background_switch_needs_a_local_akortd_the_app_runs(cx: &mut TestAppContext) {
    const SWITCH: &str = "settings-keep-running";
    let mut page = Page::open(cx, SettingsPage::App);
    let kept = |page: &mut Page| page.act(|s, _| s.background.map(|mode| mode.keep_running));
    assert!(!page.has(SWITCH), "no local akortd, no row");
    page.act(|s, cx| s.set_keep_running(false, cx));
    assert_eq!(kept(&mut page), None);

    page.act(|s, cx| {
        s.background = Some(BackgroundMode::new(true));
        cx.notify();
    });
    let managed = |tray| BackgroundHost::Managed { tray };
    page.click(SWITCH);
    assert_eq!(
        kept(&mut page),
        Some(true),
        "nobody said yet whose akortd it is"
    );
    for host in [
        managed(TrayIcon::Pending),
        managed(TrayIcon::Visible),
        managed(TrayIcon::Unavailable),
    ] {
        page.act(|s, cx| s.set_background_host(host, cx));
        for expected in [false, true] {
            page.click(SWITCH);
            assert_eq!(kept(&mut page), Some(expected), "{host:?}");
        }
    }
    page.act(|s, cx| s.set_background_host(BackgroundHost::External, cx));
    page.click(SWITCH);
    assert_eq!(kept(&mut page), Some(true), "an external akortd ignores it");

    let section = SettingsAnchor::Section("background");
    page.act(|s, cx| s.open_settings_at(SettingsPage::App, section, cx));
    page.drive();
    let marked = page.bounds("settings-anchor");
    let switch = page.bounds(SWITCH);
    assert!(marked.contains(&switch.center()));
    assert!(page.bounds("settings-reset-layout").bottom() < marked.top());
    assert!(marked.bottom() < page.bounds("settings-update-auto-check").top());
    page.resize(620.0, 2400.0);
    page.assert_fits(SWITCH);
}

#[gpui::test]
fn every_phase_offers_its_own_next_step(cx: &mut TestAppContext) {
    let mut page = Page::open(cx, SettingsPage::App);
    let cases: [(Phase, &str, Option<&str>, &[&str]); 9] = [
        (Phase::Idle, "Not checked yet", Some("check"), &[]),
        (Phase::Checking, "Checking", None, &[]),
        (
            Phase::Available,
            "Update available",
            Some("stage"),
            &["check", "cancel"],
        ),
        (Phase::Staging, "Downloading", None, &["cancel"]),
        (
            Phase::Staged,
            "Update ready",
            Some("apply-desktop"),
            &["apply-daemon", "apply-hibernate", "check", "cancel"],
        ),
        (Phase::Draining, "Waiting for agents", None, &["cancel"]),
        (Phase::Applying, "Installing", None, &["cancel"]),
        (
            Phase::RolledBack,
            "Update undone",
            Some("stage"),
            &["check"],
        ),
        (Phase::Failed, "Update failed", Some("stage"), &["check"]),
    ];
    let all = [
        "refresh",
        "check",
        "stage",
        "apply-desktop",
        "apply-daemon",
        "apply-hibernate",
        "cancel",
    ];
    for (phase, badge, primary, others) in cases {
        page.show_update(|status| {
            status.phase = Some(phase as i32);
            status.available = (phase != Phase::Idle).then(|| candidate("9.9.9"));
            status.staged = matches!(phase, Phase::Staged | Phase::Draining | Phase::Applying)
                .then(|| candidate("9.9.9"));
            status.progress = (phase == Phase::Staging).then_some(v1::UpdateProgress {
                downloaded_bytes: 25_000_000,
                total_bytes: 100_000_000,
            });
        });
        assert!(
            page.has(format!("settings-update-status:{badge}")),
            "{phase:?}"
        );
        assert_eq!(page.has("settings-update-primary"), primary.is_some());
        if let Some(step) = primary {
            let button = page.bounds(format!("settings-update-{step}"));
            assert_eq!(page.bounds("settings-update-primary"), button, "{phase:?}");
        }
        for step in all {
            let expected = primary == Some(step) || others.contains(&step);
            let shown = page.has(format!("settings-update-{step}"));
            assert_eq!(shown, expected, "{step} while {phase:?}");
        }
        assert_eq!(
            page.has("settings-update-progress"),
            phase == Phase::Staging
        );
        assert_eq!(page.has("settings-update-notes"), phase != Phase::Idle);
    }
}

#[gpui::test]
fn each_update_step_calls_its_rpc(cx: &mut TestAppContext) {
    let mut page = Page::open(cx, SettingsPage::App);
    let steps = [
        (Phase::Idle, "check", "check for update"),
        (Phase::Available, "stage", "stage update"),
        (Phase::Staged, "apply-desktop", "apply update"),
        (Phase::Staged, "apply-daemon", "apply update"),
        (Phase::Staged, "apply-hibernate", "apply update"),
        (Phase::Staged, "cancel", "cancel update"),
    ];
    for (phase, step, call) in steps {
        page.show_update(|status| {
            status.phase = Some(phase as i32);
            status.available = Some(candidate("9.9.9"));
            status.staged = (phase == Phase::Staged).then(|| candidate("9.9.9"));
        });
        page.act(|s, _| s.clear_last_error());
        page.click_and_drive(format!("settings-update-{step}"));
        // The shadow host has no release to offer, so its refusal names the call that reached it.
        let answer = page.act(|s, _| s.last_error.clone()).unwrap_or_default();
        assert!(answer.starts_with(call), "{step}: {answer}");
    }
}

#[gpui::test]
fn an_unknown_status_only_offers_to_refresh(cx: &mut TestAppContext) {
    let mut page = Page::open(cx, SettingsPage::App);
    page.edit(|snapshot| snapshot.update_status = None);
    assert!(page.has("settings-update-status:Status unknown"));
    assert_eq!(
        page.bounds("settings-update-primary"),
        page.bounds("settings-update-refresh")
    );
    assert!(!page.has("settings-update-check"));
    let writes = page.sent("set_update_policy");
    page.click("settings-update-wait");
    for id in ["auto-check", "auto-stage", "channel-beta", "grace"] {
        page.click_and_drive(format!("settings-update-{id}"));
    }
    assert_eq!(page.sent("set_update_policy"), writes, "nothing is guessed");
    assert!(!page.has("settings-update-grace-menu"));
    page.click_and_drive("settings-update-refresh");
    assert!(page.act(|s, _| s.update_status().is_some()));
    assert!(!page.has("settings-update-refresh"));
}

#[gpui::test]
fn developer_details_need_developer_mode_and_the_revision_copies(cx: &mut TestAppContext) {
    let mut page = Page::open(cx, SettingsPage::App);
    assert!(!page.has("settings-developer"));
    page.act(|s, cx| s.set_dev_mode(true, cx));
    page.click("settings-developer");
    assert!(page.has("settings-developer-environment") && page.has("settings-developer-thread"));
    page.act(|s, cx| s.set_dev_mode(false, cx));
    assert!(!page.has("settings-developer") && !page.has("settings-developer-thread"));

    page.show_update(|status| status.current_source_sha = REVISION.to_owned());
    page.click("settings-update-revision");
    page.click("settings-update-revision-copy");
    let copied = page.cx.read_from_clipboard().and_then(|item| item.text());
    assert_eq!(copied.as_deref(), Some(REVISION));
}

#[gpui::test]
fn the_keyboard_page_lists_shortcuts_that_work(cx: &mut TestAppContext) {
    let mut page = Page::open(cx, SettingsPage::Keyboard);
    let quote = akort_gpui::views::shortcuts::shift_chord("Q");
    assert!(page.has(format!("shortcut:Quote the selected reply text:{quote}")));
    assert!(page.has("shortcut:Search settings:/") && page.has("shortcut:Close or go back:Esc"));
    page.h.vcx.simulate_keystrokes("/ q u o");
    assert_eq!(page.act(|s, _| s.settings_query.clone()), "quo");
    page.h.vcx.simulate_keystrokes("escape");
    assert!(page.act(|s, _| s.settings_open && s.settings_query.is_empty()));
    page.h.vcx.simulate_keystrokes("escape");
    assert!(!page.act(|s, _| s.settings_open));
}

#[gpui::test]
fn mcp_servers_switch_refresh_and_show_errors(cx: &mut TestAppContext) {
    let mut page = Page::open(cx, SettingsPage::Tools);
    let id = page.h.session.entity_id();
    let enabled = |key: &str| {
        cached_mcp_servers_for_session(id)
            .and_then(|rows| rows.into_iter().find(|row| row.server_key == key))
            .map(|row| row.enabled)
    };
    assert_eq!(enabled("linear"), Some(true));
    let writes = page.sent("set_mcp_server");
    page.click("mcp-toggle-linear");
    page.click("mcp-toggle-linear");
    page.drive();
    assert_eq!(
        page.sent("set_mcp_server"),
        writes + 1,
        "one change at a time"
    );
    assert_eq!(enabled("linear"), Some(false));

    assert!(!page.has("mcp-toggle-error-dismiss"));
    page.act(|s, cx| {
        akort_gpui::views::routing::toggle_mcp_server_state(s, "gone", true, cx);
    });
    page.drive();
    page.click("mcp-toggle-error-dismiss");
    assert!(!page.has("mcp-toggle-error-dismiss"));

    let fetches = akort_gpui::views::routing::mcp_fetch_count_for_session(id);
    page.click_and_drive("mcp-refresh");
    let refreshed = akort_gpui::views::routing::mcp_fetch_count_for_session(id);
    assert_eq!(refreshed, fetches + 1);
    reset_mcp_cache_for_test(id);
}

#[gpui::test]
fn bridge_access_is_created_with_the_chosen_expiry_and_shows_no_secret(cx: &mut TestAppContext) {
    let mut page = Page::open(cx, SettingsPage::Tools);
    let id = page.h.session.entity_id();
    page.click("settings-bridge-ttl");
    page.click("settings-bridge-ttl-option-1");
    assert!(!page.has("settings-bridge-revoke"));
    page.click_and_drive("settings-bridge-mint");
    let state = page.h.vcx.read(|cx| bridge_token_ui_state(id, cx));
    let BridgeTokenState::Minted(token) = state.confirmed else {
        panic!("{state:?}");
    };
    assert!(page.has("settings-bridge-status:Ready to pair"));

    page.click("settings-bridge-advanced");
    for (button, value) in [
        ("settings-bridge-copy-file", &token.token_path),
        ("settings-bridge-copy-profile", &token.profile_id),
        ("settings-bridge-copy-id", &token.token_id),
    ] {
        page.click(button);
        let copied = page.cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(
            copied.as_ref(),
            Some(value),
            "{button} copies only metadata"
        );
    }
    page.click_and_drive("settings-bridge-revoke");
    assert_eq!(page.sent("revoke_bridge_token"), 1);
    assert!(page.has("settings-bridge-status:Access removed"));
    page.h
        .vcx
        .update(|_, cx| reset_bridge_token_ui_state(id, cx));
}

#[gpui::test]
fn anchors_and_the_update_pill_land_on_their_section(cx: &mut TestAppContext) {
    let mut page = Page::open(cx, SettingsPage::App);
    let sections = [
        (SettingsPage::App, "layout", "settings-reset-layout"),
        (SettingsPage::App, "updates", "settings-update-auto-check"),
        (SettingsPage::App, "advanced", "settings-update-wait"),
        (SettingsPage::Tools, "mcp", "mcp-refresh"),
        (SettingsPage::Tools, "browser", "settings-bridge-mint"),
        (SettingsPage::Tools, "github", "settings-forge-advanced"),
    ];
    for (target, section, inside) in sections {
        page.act(|s, cx| s.open_settings_at(target, SettingsAnchor::Section(section), cx));
        page.drive();
        let marked = page.bounds("settings-anchor");
        assert!(marked.contains(&page.bounds(inside).center()), "{section}");
    }
    page.act(|s, cx| s.close_settings(cx));
    page.show_update(|status| {
        status.phase = Some(Phase::Available as i32);
        status.available = Some(candidate("9.9.9"));
    });
    page.click("status-update-pill");
    let marked = page.bounds("settings-anchor");
    assert!(marked.contains(&page.bounds("settings-update-auto-check").center()));
}

#[gpui::test]
fn nothing_is_cut_off_at_620(cx: &mut TestAppContext) {
    let mut page = Page::open(cx, SettingsPage::App);
    page.resize(620.0, 2400.0);
    page.show_update(|status| {
        status.phase = Some(Phase::Staged as i32);
        status.staged = Some(candidate("9.9.9"));
        status.available = Some(candidate("9.10.0"));
    });
    for id in [
        "apply-desktop",
        "apply-daemon",
        "apply-hibernate",
        "stage",
        "check",
        "cancel",
        "auto-check",
        "channel-beta",
        "wait",
    ] {
        page.assert_fits(&format!("settings-update-{id}"));
    }
    page.act(|s, cx| s.open_settings(SettingsPage::Tools, cx));
    page.drive();
    page.click_and_drive("settings-bridge-mint");
    for id in [
        "mcp-refresh",
        "mcp-toggle-github",
        "settings-bridge-ttl",
        "settings-bridge-mint",
        "settings-bridge-revoke",
        "settings-forge-advanced",
    ] {
        page.assert_fits(id);
    }
    let id = page.h.session.entity_id();
    page.h
        .vcx
        .update(|_, cx| reset_bridge_token_ui_state(id, cx));
}
