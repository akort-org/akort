//! The boards the capture harness opens show the state the mocks do.

use akort_client::shadow::atlas::{ACCOUNT_CODEX_STUDIO, ACCOUNT_CODEX_TEAM, ACCOUNT_NORTH};

use super::*;

fn open(cx: &mut TestAppContext, stem: &str) -> Harness {
    let mut h = Harness::open(cx, false);
    open_stem(&mut h, stem);
    h
}

fn open_stem(h: &mut Harness, stem: &str) {
    h.session.update(&mut h.vcx, |s, cx| {
        s.apply_initial_view(stem).expect("known stem");
        cx.notify();
    });
    h.vcx.run_until_parked();
}

fn leak(id: String) -> &'static str {
    Box::leak(id.into_boxed_str())
}

#[gpui::test]
fn the_provider_board_shows_folders_and_the_team_actions(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    let mut h = open(cx, "settings-provider");
    for id in [ACCOUNT_NORTH, ACCOUNT_CODEX_TEAM, ACCOUNT_CODEX_STUDIO] {
        assert!(h.shows(leak(format!("acct-path-{id}"))), "{id}");
    }
    assert!(h.shows(leak(format!("disconnect-{ACCOUNT_CODEX_TEAM}"))));
    assert!(!h.shows(leak(format!("disconnect-{ACCOUNT_NORTH}"))));
    assert!(!h.shows("settings-anchor"), "nothing is outlined");
    h.session.update(&mut h.vcx, |s, cx| {
        s.open_settings(SettingsPage::Provider("codex".to_owned()), cx);
    });
    h.vcx.run_until_parked();
    assert!(
        !h.shows(leak(format!("disconnect-{ACCOUNT_CODEX_TEAM}"))),
        "the next visit starts closed"
    );
}

#[gpui::test]
fn the_project_board_has_stored_folders_and_an_unsaved_icon(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    let mut h = open(cx, "settings-project");
    let id = h.session.entity_id();
    let draft = h.session.update(&mut h.vcx, |_, cx| {
        crate::views::project_settings::draft_for_session(id, cx)
    });
    let folders: Vec<&str> = draft.tracked_folders.iter().map(|f| &*f.name).collect();
    assert_eq!(folders, ["mobile", "infra"]);
    assert_eq!(
        (draft.monogram.as_str(), draft.color.key()),
        ("A", "violet")
    );
    assert!(draft.icon_dirty && !draft.folders_dirty && !draft.name_dirty);
    assert!(h.shows("project-settings-save"));
}

#[gpui::test]
fn the_keyboard_and_pending_sign_in_boards_open(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    let mut h = open(cx, "settings-add-account-pending");
    assert!(h.shows("add-account-started"));
    assert_eq!(h.sent("launch_local_account_login"), 0);
    open_stem(&mut h, "settings-keyboard");
    h.session.read_with(&h.vcx, |s, _| {
        assert_eq!(s.settings_page, SettingsPage::Keyboard);
    });
}
