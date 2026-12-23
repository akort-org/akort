//! Settings writes: a rule keeps its own revision, and one running change locks the next.

use gpui::TestAppContext;

use super::approval_rule::{edit_listed_rule, model_key_input, model_role_input, rule_editor};
use super::bridge::confirm_token_for_test;
use super::test_support::Harness;
use super::*;
use crate::session::SettingsPage;

const ROLE: &str = "builder";
const OPEN: &str = "model-open";
const STRICT: &str = "model-strict";

fn open_page(h: &mut Harness, page: SettingsPage) {
    h.session
        .update(&mut h.vcx, |s, cx| s.open_settings(page, cx));
    h.vcx.run_until_parked();
}

fn type_keys(h: &mut Harness, role: &str, model: &str) {
    let (role_input, model_input) = h.session.update(&mut h.vcx, |_, cx| {
        (model_role_input(cx), model_key_input(cx))
    });
    role_input.update(&mut h.vcx, |input, cx| input.set_text(role, cx));
    model_input.update(&mut h.vcx, |input, cx| input.set_text(model, cx));
    h.vcx.run_until_parked();
}

fn stored(h: &Harness, model: &str) -> v1::ModelApprovalPolicy {
    h.rt.block_on(h.store.model_approval_policy(ROLE, model))
        .expect("rule reads")
}

fn put_rule(h: &mut Harness, model: &str, require: bool, quota: Option<u32>) {
    let current = stored(h, model);
    h.session.update(&mut h.vcx, |s, cx| {
        let policy = v1::ModelApprovalPolicy {
            require_owner_approval: require,
            min_remaining_quota_pct: quota,
            ..current
        };
        s.set_model_approval_policy(policy, cx);
    });
    h.drive();
}

fn seed_rules(h: &mut Harness) {
    for (model, require, quota) in [(OPEN, false, None), (STRICT, true, Some(50))] {
        put_rule(h, model, require, quota);
    }
    open_page(h, SettingsPage::Models);
}

fn values(h: &mut Harness) -> (bool, Option<u32>) {
    let id = h.session.entity_id();
    h.vcx.update(|_, cx| {
        let editor = rule_editor(id, cx);
        (editor.require_approval(), editor.min_quota_pct())
    })
}

fn blocked(h: &mut Harness) -> Option<&'static str> {
    h.session.update(&mut h.vcx, |s, cx| {
        rule_editor(cx.entity_id(), cx).blocked(s)
    })
}

#[gpui::test]
fn a_link_to_a_rule_shows_its_stored_values_and_writes_nothing(cx: &mut TestAppContext) {
    let mut h = Harness::open(cx, true);
    seed_rules(&mut h);
    let writes = h.sent("set_model_approval_policy");
    for (model, stored) in [(STRICT, (true, Some(50))), (OPEN, (false, None))] {
        h.session.update(&mut h.vcx, |s, cx| {
            let anchor = SettingsAnchor::RoleModel {
                role: ROLE.to_owned(),
                model: model.to_owned(),
            };
            s.open_settings_at(SettingsPage::Models, anchor, cx);
        });
        h.drive();
        assert_eq!(values(&mut h), stored, "{model}");
        assert_eq!(blocked(&mut h), None, "{model} can be changed right away");
    }
    assert_eq!(h.sent("set_model_approval_policy"), writes);
}

#[gpui::test]
fn changing_the_model_never_saves_the_previous_rules_values(cx: &mut TestAppContext) {
    let mut h = Harness::open(cx, true);
    seed_rules(&mut h);
    let writes = h.sent("set_model_approval_policy");

    type_keys(&mut h, ROLE, OPEN);
    h.click("model-policy-save");
    h.click("model-policy-refresh");
    assert_eq!(blocked(&mut h), Some("Loading the current rule"));
    h.click("model-policy-save");
    h.drive();
    assert_eq!(
        values(&mut h),
        (false, None),
        "the form shows the loaded rule"
    );
    assert_eq!(blocked(&mut h), None);

    type_keys(&mut h, ROLE, STRICT);
    assert_eq!(values(&mut h), (true, None), "auto-allow stays behind");
    h.click("model-policy-save");
    h.click("model-policy-require-toggle");
    h.drive();
    assert_eq!(h.sent("set_model_approval_policy"), writes);
    assert_eq!(values(&mut h), (true, None), "locked until the rule loads");

    h.click("model-policy-refresh");
    h.drive();
    assert_eq!(values(&mut h), (true, Some(50)));
    h.click("model-policy-save");
    h.drive();
    assert_eq!(h.sent("set_model_approval_policy"), writes + 1);
    let strict = stored(&h, STRICT);
    assert!(strict.require_owner_approval);
    assert_eq!(strict.min_remaining_quota_pct, Some(50));
    assert_eq!(blocked(&mut h), None, "the saved revision is loaded again");
}

#[gpui::test]
fn a_load_that_finishes_after_the_keys_changed_is_ignored(cx: &mut TestAppContext) {
    let mut h = Harness::open(cx, true);
    seed_rules(&mut h);
    type_keys(&mut h, ROLE, OPEN);
    h.click("model-policy-refresh");
    type_keys(&mut h, ROLE, STRICT);
    h.drive();
    assert_eq!(values(&mut h), (true, None));
    assert_eq!(
        blocked(&mut h),
        Some("Load the current rule before changing it")
    );
}

#[gpui::test]
fn a_failed_load_says_so_and_keeps_save_disabled(cx: &mut TestAppContext) {
    let mut h = Harness::open(cx, true);
    seed_rules(&mut h);
    let writes = h.sent("set_model_approval_policy");
    type_keys(&mut h, ROLE, OPEN);
    h.click("model-policy-refresh");
    h.drive();
    h.break_host();
    h.click("model-policy-refresh");
    h.drive();
    let id = h.session.entity_id();
    let (_, error) = h.vcx.read(|cx| model_policy_editor_feedback(id, cx));
    let error = error.expect("the failure is shown");
    assert!(error.contains("Could not load the rule"), "{error}");
    assert!(!error.contains("env-not-served"), "{error}");
    assert!(blocked(&mut h).is_some());
    assert_eq!(values(&mut h), (true, None));
    h.restore_host();
    h.click("model-policy-save");
    h.drive();
    assert_eq!(h.sent("set_model_approval_policy"), writes);
}

#[gpui::test]
fn a_rule_changed_elsewhere_must_be_loaded_again(cx: &mut TestAppContext) {
    let mut h = Harness::open(cx, true);
    seed_rules(&mut h);
    let listed = stored(&h, OPEN);
    h.session
        .update(&mut h.vcx, |_, cx| edit_listed_rule(&listed, cx));
    h.vcx.run_until_parked();
    assert_eq!(
        blocked(&mut h),
        None,
        "a listed rule carries its own revision"
    );
    put_rule(&mut h, OPEN, true, None);
    assert_eq!(
        blocked(&mut h),
        Some("This rule changed after you loaded it. Load it again.")
    );
}

#[gpui::test]
fn a_refused_rule_save_keeps_the_edited_values(cx: &mut TestAppContext) {
    let mut h = Harness::open(cx, true);
    seed_rules(&mut h);
    type_keys(&mut h, ROLE, STRICT);
    h.click("model-policy-refresh");
    h.drive();
    h.click("model-policy-require-toggle");
    assert_eq!(values(&mut h), (false, Some(50)));
    h.break_host();
    h.click("model-policy-save");
    h.drive();
    let id = h.session.entity_id();
    let (notice, error) = h.vcx.read(|cx| model_policy_editor_feedback(id, cx));
    assert_eq!(notice, None);
    assert!(error.is_some_and(|why| why.contains("was not saved")));
    assert_eq!(values(&mut h), (false, Some(50)), "the edit is kept");
}

#[gpui::test]
fn two_windows_keep_separate_rule_drafts(cx: &mut TestAppContext) {
    let mut first = Harness::open(cx, true);
    let mut second = Harness::open(cx, true);
    seed_rules(&mut first);
    seed_rules(&mut second);
    type_keys(&mut first, ROLE, OPEN);
    first.click("model-policy-refresh");
    first.drive();
    assert_eq!(values(&mut first), (false, None));
    assert_eq!(values(&mut second), (true, None));
    type_keys(&mut second, ROLE, STRICT);
    assert_eq!(values(&mut first), (false, None));
    assert_eq!(blocked(&mut first), None);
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
