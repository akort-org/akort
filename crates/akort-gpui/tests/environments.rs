//! Machines, paired devices, Connect and Sync only offer what the host can really do.

mod environments_support;

use akort_client::shadow::atlas::ENV_STUDIO;
use akort_client::v1;
use akort_gpui::session::SettingsPage;
use environments_support::Desk;
use gpui::TestAppContext;

fn leak(id: String) -> &'static str {
    Box::leak(id.into_boxed_str())
}

/// In a window tall enough to show the whole page.
fn open_machines(desk: &mut Desk) {
    desk.vcx
        .simulate_resize(gpui::size(gpui::px(2400.0), gpui::px(2300.0)));
    desk.update(|s, cx| s.open_settings(SettingsPage::Machines, cx));
}

fn device(id: &str) -> v1::Device {
    v1::Device {
        r#ref: Some(v1::Ref {
            kind: "devices".to_owned(),
            id: id.to_owned(),
            revision: 1,
            ..Default::default()
        }),
        label: "Field tablet".to_owned(),
        ..Default::default()
    }
}

#[gpui::test]
fn moving_a_thread_is_unavailable_and_never_pauses_it(cx: &mut TestAppContext) {
    for shadow in [false, true] {
        let mut desk = Desk::open(cx, shadow);
        assert!(!desk.session.read_with(&desk.vcx, |s, _| s.is_paused()));

        open_machines(&mut desk);
        desk.click(leak(format!("env-row-{ENV_STUDIO}")));
        desk.click("env-handoff-unavailable");
        for id in ["env-handoff-arm", "env-handoff-confirm"] {
            assert!(!desk.shows(id), "{id} must not come back");
        }
        assert!(!desk.shows(leak(format!("env-handoff-pick-{ENV_STUDIO}"))));

        assert_eq!(*desk.host.commands.lock(), Vec::<&str>::new());
        assert!(!desk.session.read_with(&desk.vcx, |s, _| s.is_paused()));
    }
}

#[test]
fn no_view_reaches_the_unfinished_handoff_command() {
    let mut dirs = vec![std::path::PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src"
    ))];
    let mut callers = Vec::new();
    let mut definitions = 0;
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).expect("source dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            definitions += text.matches("fn handoff_thread_to_environment(").count();
            let uses = text.matches("handoff_thread_to_environment").count()
                + text.matches(".handoff_mission(").count();
            if uses > 0 && !path.ends_with("src/session.rs") {
                callers.push(path);
            }
        }
    }
    assert_eq!(definitions, 1, "the scan must see the command it guards");
    assert_eq!(callers, Vec::<std::path::PathBuf>::new());
}

#[gpui::test]
fn unanswered_device_list_reads_as_loading(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx, false);
    open_machines(&mut desk);
    assert!(desk.shows("env-devices-loading"));
    assert!(!desk.shows("env-devices-empty"));
}

#[gpui::test]
fn failed_device_list_offers_retry_instead_of_looking_empty(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx, false);
    desk.host.fail();
    open_machines(&mut desk);
    assert!(desk.shows("env-devices-failed"));
    assert!(!desk.shows("env-devices-empty"));

    desk.host.answer(Vec::new());
    desk.click("env-devices-retry");
    assert!(desk.shows("env-devices-empty"));
    assert!(!desk.shows("env-devices-failed"));
}

#[gpui::test]
fn failed_device_refresh_keeps_the_last_list_and_offers_retry(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx, false);
    desk.host.answer(vec![device("dev-tablet")]);
    open_machines(&mut desk);
    assert!(desk.shows("env-devices-list"));

    desk.host.fail();
    desk.update(|s, cx| {
        let mut snapshot = (*s.snapshot).clone();
        snapshot.revision += 1;
        s.snapshot = std::sync::Arc::new(snapshot);
        cx.notify();
    });
    assert!(desk.shows("env-devices-list"));
    assert!(desk.shows("env-devices-stale"));

    desk.host.answer(vec![device("dev-tablet")]);
    desk.click("env-devices-retry");
    assert!(desk.shows("env-devices-list"));
    assert!(!desk.shows("env-devices-stale"));
}

#[gpui::test]
fn sync_sign_in_exists_only_in_the_demo(cx: &mut TestAppContext) {
    let mut live = Desk::open(cx, false);
    live.update(|s, _| s.coordination_account.enabled = true);
    open_machines(&mut live);
    assert!(live.shows("settings-coord-unavailable"));
    for id in ["settings-coord-signin", "settings-coord-toggle"] {
        assert!(!live.shows(id), "{id} does nothing on a live host");
    }
    assert!(live.shows("env-coord-unavailable"));
    assert!(!live.shows("env-coord-signin"));

    let mut demo = Desk::open(cx, true);
    demo.update(|s, _| s.coordination_account.enabled = true);
    open_machines(&mut demo);
    assert!(demo.shows("settings-coord-signin"));
    assert!(demo.shows("settings-coord-toggle"));
}

#[gpui::test]
fn public_ip_form_starts_closed_with_the_checks_unticked(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx, false);
    let form = [
        "env-direct-check-tls",
        "env-direct-check-firewall",
        "env-direct-connect-disabled",
    ];
    open_machines(&mut desk);
    assert!(form.iter().all(|id| !desk.shows(id)));
    desk.click("env-direct-ip-disclosure");
    assert!(form.iter().all(|id| desk.shows(id)));
    desk.click("env-direct-ip-disclosure");
    assert!(form.iter().all(|id| !desk.shows(id)));
}

#[gpui::test]
fn account_popover_offers_sync_controls_on_shadow_only(cx: &mut TestAppContext) {
    for shadow in [false, true] {
        let mut desk = Desk::open(cx, shadow);
        desk.update(|s, cx| s.toggle_account_popover(cx));
        assert!(desk.shows("account-popover-card"));
        for id in ["account-popover-coord-toggle", "account-sign-in"] {
            assert_eq!(desk.shows(id), shadow, "{id}");
        }
    }
}
