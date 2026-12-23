//! Role rules: an edit survives refused, lost and competing saves.

use super::*;

const ROLE: &str = "implementer";

/// Runs `look` on the open role's draft.
fn role_draft<R>(h: &Harness, look: impl FnOnce(&PolicyDraft) -> R) -> R {
    let st = ui_state().lock();
    look(&st.role_drafts[&(h.session.entity_id(), ROLE.to_owned())])
}

/// What the host has stored for the role's quota switch.
fn stored_quota_rule(h: &Harness) -> Option<bool> {
    find_policy_for_role(&h.store.snapshot(), ROLE)
        .and_then(|policy| policy.trigger.as_ref())
        .map(|trigger| trigger.on_macro_quota)
}

fn revision(h: &Harness) -> Option<u64> {
    role_policy_base(&h.store.snapshot(), ROLE).map(|(_, revision)| revision)
}

#[gpui::test]
fn role_rules_stay_unsaved_until_the_host_accepts_them(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    show(&mut h, SettingsPage::Models);
    let before = role_draft(&h, |d| d.on_macro_quota);
    h.click("trig-macro");
    h.click("chain-save");
    assert!(role_draft(&h, |d| d.dirty), "sending is not saving");
    h.drive();
    assert_eq!(stored_quota_rule(&h), Some(!before));
    role_draft(&h, |d| {
        assert!(!d.dirty);
        assert_eq!(d.on_macro_quota, !before);
        assert_eq!(d.save, role_save::RoleSave::Idle);
    });

    h.click("trig-macro");
    h.click("chain-save");
    h.click("trig-model-err");
    let model_error = role_draft(&h, |d| d.on_model_error);
    h.drive();
    assert_eq!(stored_quota_rule(&h), Some(before));
    role_draft(&h, |d| {
        assert!(d.dirty, "an edit made while saving is still unsaved");
        assert_eq!(d.on_model_error, model_error);
    });
    assert!(!h.shows("chain-reload"), "our own save is not a conflict");
    let saved = revision(&h);
    h.click("chain-save");
    h.drive();
    assert!(revision(&h) > saved);
    role_draft(&h, |d| assert!(!d.dirty));
}

#[gpui::test]
fn a_refused_role_save_keeps_the_draft_and_shows_why(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    show(&mut h, SettingsPage::Models);
    h.click("trig-macro");
    h.click("chain-save");
    h.drive();
    let base = role_draft(&h, |d| d.base.clone());
    assert!(base.is_some(), "the role has rules of its own now");

    h.click("trig-macro");
    let wanted = role_draft(&h, |d| d.on_macro_quota);
    let mut elsewhere = find_policy_for_role(&h.store.snapshot(), ROLE)
        .cloned()
        .expect("saved rules");
    if let Some(trigger) = elsewhere.trigger.as_mut() {
        trigger.on_model_error = !trigger.on_model_error;
    }
    h.rt.block_on(h.store.set_fallback_policy(elsewhere, Vec::new()))
        .expect("another window saves first");
    h.click("chain-save");
    assert!(matches!(
        role_draft(&h, |d| d.save.clone()),
        role_save::RoleSave::Sending { .. }
    ));
    h.drive();

    role_draft(&h, |d| {
        assert!(
            matches!(&d.save, role_save::RoleSave::Failed(why) if why.contains("revision conflict")),
            "{:?}",
            d.save
        );
        assert!(d.dirty);
        assert_eq!(d.on_macro_quota, wanted);
        assert_eq!(d.base, base);
    });
    assert!(h.shows("role-save-error"));
    assert!(h.shows("chain-reload"), "the newer rules can be loaded");

    h.click("chain-reload");
    role_draft(&h, |d| {
        assert_eq!(d.on_macro_quota, !wanted, "the host's rules are shown");
        assert!(d.base > base);
    });
    h.click("trig-macro");
    h.click("chain-save");
    h.drive();
    assert_eq!(stored_quota_rule(&h), Some(wanted));
}

#[gpui::test]
fn an_unanswered_role_save_keeps_the_draft(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    show(&mut h, SettingsPage::Models);
    h.click("trig-macro");
    let wanted = role_draft(&h, |d| d.on_macro_quota);
    h.break_host();
    h.click("chain-save");
    h.drive();
    role_draft(&h, |d| {
        assert!(
            matches!(d.save, role_save::RoleSave::Failed(_)),
            "{:?}",
            d.save
        );
        assert!(d.dirty);
        assert_eq!(d.on_macro_quota, wanted);
    });
    assert!(h.shows("role-save-error"));

    h.restore_host();
    h.click("chain-save");
    h.drive();
    assert_eq!(stored_quota_rule(&h), Some(wanted), "saving again works");
}

#[test]
fn a_saved_role_that_could_not_be_read_back_waits_instead_of_reverting() {
    let old = Some(("policy-role-implementer".to_owned(), 1));
    let saved = Some(("policy-role-implementer".to_owned(), 2));
    let accepted = |edits| PolicyDraft {
        base: old.clone(),
        dirty: true,
        edits,
        save: role_save::RoleSave::Accepted {
            edits: 1,
            saved: saved.clone(),
            unread: true,
        },
        ..PolicyDraft::default()
    };
    let mut waiting = PolicyDraft {
        dirty: false,
        ..accepted(1)
    };
    waiting.settle(&old);
    assert!(waiting.save_wait().is_some());
    assert!(!waiting.needs_hydrate(&old), "old rules never replace it");
    waiting.settle(&saved);
    assert!(waiting.needs_hydrate(&saved));

    let mut edited = accepted(2);
    edited.settle(&saved);
    assert_eq!(edited.base, saved, "newer edits continue on our own save");
    let theirs = Some(("policy-role-implementer".to_owned(), 3));
    let mut overtaken = accepted(2);
    overtaken.settle(&theirs);
    assert!(overtaken.outdated(&theirs));
}

#[gpui::test]
fn role_rules_that_appear_while_editing_are_not_overwritten(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    let session_id = h.session.entity_id();
    let role = "implementer".to_owned();
    show(&mut h, SettingsPage::Models);
    let saves = h.sent("set_fallback_policy");
    let was_on = {
        let mut st = ui_state().lock();
        let draft = st
            .role_drafts
            .get_mut(&(session_id, role.clone()))
            .expect("the page loaded a draft");
        assert_eq!(draft.base, None, "seeded without rules of its own");
        draft.on_macro_quota = !draft.on_macro_quota;
        draft.dirty = true;
        !draft.on_macro_quota
    };
    h.edit_snapshot(|snapshot| {
        Arc::make_mut(&mut snapshot.policies).insert(
            "policy-role-implementer".to_owned(),
            v1::FallbackPolicy {
                r#ref: Some(v1::Ref {
                    id: "policy-role-implementer".to_owned(),
                    revision: 7,
                    ..Default::default()
                }),
                scope: Some(v1::fallback_policy::Scope::RoleKey(role.clone())),
                trigger: Some(v1::FallbackTrigger {
                    on_macro_quota: was_on,
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
    });
    h.click("chain-save");
    h.click("chain-reload");
    let st = ui_state().lock();
    let draft = &st.role_drafts[&(session_id, role)];
    assert_eq!(
        draft.base,
        Some(("policy-role-implementer".to_owned(), 7)),
        "the form now shows the saved rules"
    );
    assert_eq!(draft.on_macro_quota, was_on);
    assert!(!draft.dirty);
    drop(st);
    h.drive();
    assert_eq!(h.sent("set_fallback_policy"), saves);
}
