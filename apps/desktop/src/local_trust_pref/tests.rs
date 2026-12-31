use akort_gpui::session::{BackgroundHost, BackgroundMode, TrayIcon};
use akort_ui_session::test_support::test_session;
use gpui::TestAppContext;

use super::*;
use crate::handoff::tests::TempDir;

fn managed_session(cx: &mut TestAppContext) -> Entity<DesktopSession> {
    let session = test_session(cx, true);
    session.update(cx, |s, cx| {
        s.background = Some(BackgroundMode::new(true));
        let tray = TrayIcon::Visible;
        s.set_background_host(BackgroundHost::Managed { tray }, cx);
    });
    session
}

fn shown(session: &Entity<DesktopSession>, cx: &TestAppContext) -> Option<bool> {
    session.read_with(cx, |s, _| s.worker_containment.map(|c| c.allow_uncontained))
}

fn has_problem(session: &Entity<DesktopSession>, cx: &TestAppContext) -> bool {
    session.read_with(cx, |s, _| s.worker_choice_problem().is_some())
}

#[test]
fn a_missing_or_broken_file_means_off() {
    let dir = TempDir::new("worker-trust");
    let file = dir.path().join(TRUST_FILE);
    assert_eq!(load(dir.path()), (false, None), "missing");
    for allow in [true, false] {
        save(dir.path(), allow).unwrap();
        assert_eq!(load(dir.path()), (allow, None));
    }
    for garbage in ["", "ON", "yes"] {
        std::fs::write(&file, garbage).unwrap();
        let (allow, problem) = load(dir.path());
        assert!(!allow && problem.is_some(), "{garbage:?}");
    }
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    let (allow, problem) = load(dir.path());
    assert!(!allow);
    assert!(matches!(
        problem,
        Some(DesktopStateProblem::Unreadable { .. })
    ));
}

#[gpui::test]
fn a_choice_is_saved_and_a_failed_save_is_undone_and_shown(cx: &mut TestAppContext) {
    let dir = TempDir::new("worker-trust-follow");
    let session = managed_session(cx);
    cx.update(|cx| LocalTrustPref::follow(&session, dir.path().to_path_buf(), cx));
    cx.run_until_parked();
    assert_eq!(shown(&session, cx), Some(false));
    let file = dir.path().join(TRUST_FILE);
    assert!(!file.exists(), "reading writes nothing");

    session.update(cx, |s, cx| s.set_allow_uncontained(true, cx));
    cx.run_until_parked();
    assert_eq!(load(dir.path()), (true, None));

    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    session.update(cx, |s, cx| s.set_allow_uncontained(false, cx));
    cx.run_until_parked();
    assert_eq!(shown(&session, cx), Some(true), "back to the saved value");
    assert_eq!(session.read_with(cx, |s, _| s.toasts.len()), 1);
}

#[gpui::test]
fn an_unusable_file_is_shown_until_a_choice_replaces_it(cx: &mut TestAppContext) {
    let dir = TempDir::new("worker-trust-broken");
    let file = dir.path().join(TRUST_FILE);
    std::fs::write(&file, "maybe").unwrap();
    let session = managed_session(cx);
    cx.update(|cx| LocalTrustPref::follow(&session, dir.path().to_path_buf(), cx));
    cx.run_until_parked();
    assert_eq!(shown(&session, cx), Some(false));
    assert!(has_problem(&session, cx));

    session.update(cx, |s, cx| s.set_allow_uncontained(true, cx));
    cx.run_until_parked();
    assert_eq!(load(dir.path()), (true, None));
    assert!(!has_problem(&session, cx));

    std::fs::write(&file, "off").unwrap();
    session.update(cx, |s, cx| s.open_settings(SettingsPage::App, cx));
    cx.run_until_parked();
    assert_eq!(shown(&session, cx), Some(false), "another window's choice");
}
