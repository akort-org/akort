//! App: agents without a sandbox, and a window older than its host.

use std::sync::Arc;

use akort_gpui::session::{BackgroundHost, BackgroundMode, DesktopSession, SettingsPage, TrayIcon};
use akort_gpui::v1;
use akort_gpui::views::settings::search_index;
use akort_gpui::views::shortcuts::register_keybindings;
use gpui::{Context, Modifiers, TestAppContext, px, size};

use crate::approvals_support::{Harness, open_harness};

const SWITCH: &str = "settings-worker-trust";
const CONFIRM: &str = "settings-worker-trust-confirm";
const ACCEPT: &str = "settings-worker-trust-accept";
const HOST_NOTE: &str = "settings-worker-trust-host";
const IN_SETTINGS: &str = "settings-version-notice";
const IN_STRIP: &str = "status-version-notice";
const MANAGED: BackgroundHost = BackgroundHost::Managed {
    tray: TrayIcon::Visible,
};

struct Page(Harness);

impl Page {
    fn open(cx: &mut TestAppContext) -> Self {
        cx.update(register_keybindings);
        let mut page = Self(open_harness(cx));
        page.0.vcx.simulate_resize(size(px(1512.0), px(1900.0)));
        page.act(|s, cx| {
            s.background = Some(BackgroundMode::new(true));
            s.set_background_host(MANAGED, cx);
        });
        page
    }

    fn act<T>(
        &mut self,
        f: impl FnOnce(&mut DesktopSession, &mut Context<DesktopSession>) -> T,
    ) -> T {
        let out = self.0.session.update(&mut self.0.vcx, f);
        self.0.vcx.run_until_parked();
        out
    }

    fn has(&mut self, id: &'static str) -> bool {
        self.0.vcx.debug_bounds(id).is_some()
    }

    fn click(&mut self, id: &'static str) {
        let bounds = self.0.vcx.debug_bounds(id);
        let bounds = bounds.unwrap_or_else(|| panic!("{id} is on screen"));
        self.0
            .vcx
            .simulate_click(bounds.center(), Modifiers::none());
        self.0.vcx.run_until_parked();
    }

    fn choice(&mut self) -> bool {
        self.act(|s, _| s.worker_containment.expect("on macOS").allow_uncontained)
    }

    fn host_version(&mut self, version: &str) {
        self.act(|s, cx| {
            Arc::make_mut(&mut s.snapshot).update_status = Some(Arc::new(v1::UpdateStatus {
                phase: Some(v1::UpdatePhase::Idle as i32),
                current_version: version.to_owned(),
                ..Default::default()
            }));
            cx.notify();
        });
    }
}

fn is_searchable(page: &mut Page) -> bool {
    page.act(|s, cx| {
        search_index(s, cx)
            .iter()
            .any(|e| e.id == "app-agent-safety")
    })
}

#[gpui::test]
fn the_switch_exists_only_with_a_macos_choice_and_asks_before_it_turns_on(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    page.act(|s, cx| s.open_settings(SettingsPage::App, cx));
    assert!(
        !page.has(SWITCH) && !is_searchable(&mut page),
        "not on macOS"
    );

    page.act(|s, cx| s.show_saved_containment(false, None, cx));
    assert!(page.has(SWITCH) && is_searchable(&mut page));
    page.click(SWITCH);
    assert!(page.has(CONFIRM) && !page.choice(), "it asks first");
    page.click("settings-worker-trust-cancel");
    assert!(!page.has(CONFIRM) && !page.choice());

    page.click(SWITCH);
    page.click(ACCEPT);
    assert!(page.choice() && !page.has(CONFIRM));
    page.act(|s, cx| s.containment_not_saved(false, "disk full", cx));
    assert!(!page.choice(), "a failed save turns it back");

    let problem = "settings-worker-trust-problem";
    assert!(!page.has(problem));
    page.act(|s, cx| s.show_saved_containment(false, Some("unreadable".into()), cx));
    assert!(page.has(problem));
}

#[gpui::test]
fn a_running_host_keeps_its_policy_until_a_new_one_reports_the_choice(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    page.act(|s, cx| {
        s.show_saved_containment(false, None, cx);
        s.set_applied_containment(Some(false), cx);
        s.open_settings(SettingsPage::App, cx);
    });
    assert!(!page.has(HOST_NOTE));
    page.click(SWITCH);
    page.click(ACCEPT);
    assert!(page.has(HOST_NOTE), "it says how to apply the choice");
    let applied = page.act(|s, _| s.worker_containment.unwrap().applied);
    assert_eq!(applied, Some(false));

    page.act(|s, cx| s.set_applied_containment(Some(true), cx));
    assert!(!page.has(HOST_NOTE));

    for host in [BackgroundHost::External, BackgroundHost::Unknown] {
        page.act(|s, cx| s.set_background_host(host, cx));
        page.click(SWITCH);
        assert!(page.choice() && !page.has(CONFIRM), "{host:?} locks it");
        assert_eq!(page.has(HOST_NOTE), host == BackgroundHost::External);
    }
}

#[gpui::test]
fn an_outdated_window_says_so_in_settings_and_in_the_strip(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    page.host_version("0.1.1");
    page.act(|s, cx| s.set_app_version("0.1.0", cx));
    assert!(page.has(IN_STRIP));

    page.act(|s, cx| {
        s.status_notice = Some("Saved".to_owned());
        cx.notify();
    });
    assert!(!page.has(IN_STRIP), "one notice at a time");
    page.act(|s, cx| s.clear_status_notice(cx));
    page.click(IN_STRIP);
    assert!(page.has(IN_SETTINGS), "it leads to Updates");
    assert!(page.has(IN_STRIP), "a click does not dismiss it");

    page.act(|s, cx| s.set_background_host(BackgroundHost::External, cx));
    assert!(page.has(IN_SETTINGS), "an external host has its own text");
    page.host_version("0.1.0");
    assert!(!page.has(IN_SETTINGS) && !page.has(IN_STRIP));
}
