//! Settings writes: one running change locks the next.

use gpui::TestAppContext;

use super::bridge::confirm_token_for_test;
use super::test_support::Harness;
use super::*;
use akort_ui_session::session::SettingsPage;

fn open_page(h: &mut Harness, page: SettingsPage) {
    h.session
        .update(&mut h.vcx, |s, cx| s.open_settings(page, cx));
    h.vcx.run_until_parked();
}

#[gpui::test]
fn removing_bridge_access_locks_both_token_actions(cx: &mut TestAppContext) {
    let mut h = Harness::open(cx, true);
    let id = h.session.entity_id();
    open_page(&mut h, SettingsPage::Tools);
    h.click("settings-bridge-mint");
    h.drive();
    let ui = h.vcx.read(|cx| bridge_token_ui_state(id, cx));
    assert!(
        matches!(ui.confirmed, BridgeTokenState::Minted(_)),
        "{ui:?}"
    );

    h.click("settings-bridge-revoke");
    h.click("settings-bridge-mint");
    h.click("settings-bridge-revoke");
    let ui = h.vcx.read(|cx| bridge_token_ui_state(id, cx));
    assert_eq!(ui.pending, Some(BridgeOperation::Revoking));
    h.drive();
    let ui = h.vcx.read(|cx| bridge_token_ui_state(id, cx));
    assert_eq!(ui.confirmed, BridgeTokenState::Revoked);
    assert_eq!(ui.pending, None);
    assert_eq!(h.sent("mint_bridge_token"), 1);
    assert_eq!(h.sent("revoke_bridge_token"), 1);
}

#[gpui::test]
fn a_failed_bridge_removal_keeps_the_token_and_shows_why(cx: &mut TestAppContext) {
    let mut h = Harness::open(cx, true);
    let id = h.session.entity_id();
    open_page(&mut h, SettingsPage::Tools);
    let token = BridgeTokenDisplay {
        token_id: "btok-unknown".to_owned(),
        token_path: "/state/bridge.token".to_owned(),
        expires_at_label: "later".to_owned(),
        profile_id: "default".to_owned(),
    };
    h.session.update(&mut h.vcx, |_, cx| {
        confirm_token_for_test(id, token.clone(), cx);
        cx.notify();
    });
    h.vcx.run_until_parked();
    h.click("settings-bridge-revoke");
    h.drive();
    let ui = h.vcx.read(|cx| bridge_token_ui_state(id, cx));
    assert_eq!(ui.confirmed, BridgeTokenState::Minted(token));
    assert_eq!(ui.pending, None);
    assert!(ui.error.is_some());
    assert!(h.shows("settings-bridge-revoke"), "removal can be retried");
}

fn shown_policy(h: &mut Harness) -> v1::UpdatePolicy {
    h.session.read_with(&h.vcx, |s, _| {
        s.update_status()
            .and_then(|status| status.policy.clone())
            .expect("policy is loaded")
    })
}

#[gpui::test]
fn quick_update_policy_edits_do_not_overwrite_each_other(cx: &mut TestAppContext) {
    let mut h = Harness::open(cx, true);
    open_page(&mut h, SettingsPage::App);
    h.session
        .update(&mut h.vcx, |s, cx| s.refresh_update_status(cx));
    h.drive();
    let before = shown_policy(&mut h);

    let elsewhere = v1::UpdatePolicy {
        drain_grace_secs: before.drain_grace_secs + 30,
        ..before.clone()
    };
    h.rt.block_on(h.store.set_update_policy(elsewhere))
        .expect("another window saves");
    let writes = h.sent("set_update_policy");

    h.click("settings-update-auto-check");
    h.click("settings-update-auto-stage");
    let id = h.session.entity_id();
    assert!(h.vcx.read(|cx| update_policy_edit(id, cx)).pending);
    assert_eq!(
        shown_policy(&mut h).auto_check,
        before.auto_check,
        "the confirmed value stays on screen while saving"
    );
    h.drive();
    assert_eq!(h.sent("set_update_policy"), writes + 1);
    h.click("settings-update-auto-stage");
    h.drive();

    let after = shown_policy(&mut h);
    assert_eq!(after.auto_check, !before.auto_check);
    assert_eq!(after.auto_stage, !before.auto_stage);
    assert_eq!(after.drain_grace_secs, before.drain_grace_secs + 30);
    assert_eq!(
        h.vcx.read(|cx| update_policy_edit(id, cx)),
        UpdatePolicyEdit::default()
    );
}

#[gpui::test]
fn a_failed_update_policy_edit_keeps_the_confirmed_policy(cx: &mut TestAppContext) {
    let mut h = Harness::open(cx, true);
    let id = h.session.entity_id();
    open_page(&mut h, SettingsPage::App);
    h.session
        .update(&mut h.vcx, |s, cx| s.refresh_update_status(cx));
    h.drive();
    let before = shown_policy(&mut h);
    h.session.update(&mut h.vcx, |s, cx| {
        let patch = UpdatePolicyPatch {
            drain_grace_secs: Some(u32::MAX),
            ..Default::default()
        };
        trigger_update_policy_edit(s, patch, cx);
    });
    h.drive();
    let edit = h.vcx.read(|cx| update_policy_edit(id, cx));
    assert!(!edit.pending);
    assert!(edit.error.expect("shown").contains("was not saved"));
    assert_eq!(shown_policy(&mut h), before);

    h.break_host();
    h.click("settings-update-auto-check");
    h.drive();
    let edit = h.vcx.read(|cx| update_policy_edit(id, cx));
    assert!(edit.error.expect("shown").contains("was not saved"));
    assert_eq!(shown_policy(&mut h), before);
}
