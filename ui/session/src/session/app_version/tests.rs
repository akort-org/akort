use std::sync::Arc;

use gpui::{Entity, TestAppContext};

use super::*;
use crate::session::TrayIcon;
use crate::test_support::test_session;
use crate::v1;

const MANAGED: BackgroundHost = BackgroundHost::Managed {
    tray: TrayIcon::Visible,
};

fn session_with(cx: &mut TestAppContext, host_version: &str) -> Entity<DesktopSession> {
    let session = test_session(cx, true);
    session.update(cx, |s, cx| {
        s.background = Some(BackgroundMode::new(true));
        s.set_background_host(MANAGED, cx);
        s.set_app_version("0.1.0", cx);
        Arc::make_mut(&mut s.snapshot).update_status = Some(Arc::new(v1::UpdateStatus {
            current_version: host_version.to_owned(),
            ..Default::default()
        }));
    });
    session
}

#[gpui::test]
fn a_newer_managed_host_asks_to_open_akort_again(cx: &mut TestAppContext) {
    let session = session_with(cx, "0.1.1");
    let kept =
        "Akort was updated to 0.1.1. Close all Akort windows and open Akort again to use it.";
    session.update(cx, |s, cx| {
        assert_eq!(s.version_notice().as_deref(), Some(kept));
        s.clear_status_notice(cx);
        assert_eq!(s.version_notice().as_deref(), Some(kept), "it stays");

        s.set_keep_running(false, cx);
        let stops = format!("{kept} This stops running agents.");
        assert_eq!(s.version_notice(), Some(stops));

        s.set_background_host(BackgroundHost::External, cx);
        let external = s.version_notice().expect("the versions differ");
        assert!(external.contains("0.1.0") && external.contains("0.1.1"));
        assert!(external.ends_with("Update both to the same one."));

        s.set_background_host(BackgroundHost::Unknown, cx);
        assert_eq!(s.version_notice(), None);
    });
}

#[gpui::test]
fn equal_or_unknown_versions_say_nothing(cx: &mut TestAppContext) {
    for version in ["0.1.0", "", "  "] {
        let session = session_with(cx, version);
        session.read_with(cx, |s, _| {
            assert_eq!(s.version_notice(), None, "{version:?}")
        });
    }
}

const HIDDEN: BackgroundHost = BackgroundHost::Managed {
    tray: TrayIcon::Unavailable,
};

fn app(text: &'static str) -> AppVersion {
    AppVersion {
        text,
        warned: RefCell::default(),
    }
}

fn said(text: &'static str, host_version: &str, host: BackgroundHost) -> Option<String> {
    let mut background = BackgroundMode::new(true);
    background.host = host;
    notice(&app(text), host_version, background)
}

#[test]
fn an_older_window_is_told_about_the_update() {
    // Numbers, not text, decide: "0.9.0" sorts after "0.10.0" as text.
    for (window, host) in [
        ("0.1.0", "0.1.1"),
        ("0.9.0", "0.10.0"),
        ("0.2.0-rc.1", "0.2.0"),
    ] {
        let text = said(window, host, MANAGED).expect("the versions differ");
        let start = format!("Akort was updated to {host}. ");
        assert!(text.starts_with(&start), "{text}");
    }
}

#[test]
fn a_newer_window_says_how_to_replace_its_old_host() {
    for (host, how) in [
        (MANAGED, "choose Quit Akort in the "),
        (HIDDEN, "turn off Keep running in background, "),
    ] {
        let text = said("0.10.0", "0.9.0", host).expect("the versions differ");
        let start = format!(
            "Akort 0.10.0 is open, but its host still runs 0.9.0. To finish the update, {how}"
        );
        assert!(text.starts_with(&start), "{text}");
        assert!(text.ends_with("This stops running agents."), "{text}");
    }
}

#[test]
fn equal_versions_say_nothing_even_when_their_builds_differ() {
    for (window, host) in [("0.1.0", "0.1.0"), ("0.1.0+a", "0.1.0+b")] {
        for who in [MANAGED, HIDDEN, BackgroundHost::External] {
            assert_eq!(said(window, host, who), None, "{window} {host}");
        }
    }
}

#[test]
fn versions_that_cannot_be_compared_get_the_neutral_text() {
    for (window, host) in [("0.1.0", "nightly"), ("dev", "0.1.0")] {
        for who in [MANAGED, HIDDEN, BackgroundHost::External] {
            let expected = Some(neutral_text(window, host));
            assert_eq!(said(window, host, who), expected);
        }
    }
}

#[test]
fn each_host_version_that_cannot_be_compared_is_warned_about_once() {
    let window = app("0.1.0");
    assert_eq!(window.cmp_host("0.2.0"), Some(Ordering::Less));
    assert_eq!(*window.warned.borrow(), None);
    assert_eq!(window.cmp_host("nightly"), None);
    assert!(!window.is_first_failure("nightly"), "warned about already");
    assert!(window.is_first_failure("main"));
}
