//! Role rules: an edit survives refused, lost and competing saves.

use super::*;

const ROLE: &str = "implementer";

/// Runs `look` on the open role's draft.
fn role_draft<R>(h: &Harness, look: impl FnOnce(&PolicyDraft) -> R) -> R {
    let id = h.session.entity_id();
    h.vcx
        .read(|cx| look(&models_state::peek(id, cx).expect("Models was shown").drafts[ROLE]))
}

/// Drives the host until every load and save the page started has ended.
fn settle(h: &mut Harness) {
    let id = h.session.entity_id();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        h.drive();
        let busy = h.session.read_with(&h.vcx, |s, cx| {
            let ui = models_state::peek(id, cx);
            let saving = |draft: &PolicyDraft| draft.save_wait().is_some();
            ui.is_some_and(|ui| !ui.entries_fetching.is_empty() || ui.drafts.values().any(saving))
                || approvals::rules_state(s, ROLE, cx).sending
        });
        if !busy {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the page is still loading or saving"
        );
    }
}

/// Opens the role, which has no rules of its own yet.
fn open_role(h: &mut Harness) {
    show(h, SettingsPage::Models);
    settle(h);
    h.click("models-unset");
    h.click("models-role-implementer");
    settle(h);
    assert_eq!(role_draft(h, |d| d.base.clone()), None);
}

fn add_first_model(h: &mut Harness) {
    h.click("models-add");
    h.click("models-add-option-0");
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
    open_role(&mut h);
    add_first_model(&mut h);
    let before = role_draft(&h, |d| d.on_macro_quota);
    h.click("trig-macro");
    h.click("models-save-save");
    assert!(role_draft(&h, |d| d.dirty), "sending is not saving");
    settle(&mut h);
    assert_eq!(stored_quota_rule(&h), Some(!before));
    role_draft(&h, |d| {
        assert!(!d.dirty);
        assert_eq!(d.on_macro_quota, !before);
        assert_eq!(d.save, role_save::RoleSave::Idle);
    });

    h.click("trig-macro");
    h.click("models-save-save");
    h.click("trig-model-err");
    let model_error = role_draft(&h, |d| d.on_model_error);
    settle(&mut h);
    assert_eq!(stored_quota_rule(&h), Some(before));
    role_draft(&h, |d| {
        assert!(d.dirty, "an edit made while saving is still unsaved");
        assert_eq!(d.on_model_error, model_error);
    });
    assert!(
        !h.shows("models-save-blocked"),
        "our own save is not a conflict"
    );
    let saved = revision(&h);
    h.click("models-save-save");
    settle(&mut h);
    assert!(revision(&h) > saved);
    role_draft(&h, |d| assert!(!d.dirty));
}

#[gpui::test]
fn a_refused_role_save_keeps_the_draft_and_shows_why(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    open_role(&mut h);
    add_first_model(&mut h);
    h.click("trig-macro");
    h.click("models-save-save");
    settle(&mut h);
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
    h.click("models-save-save");
    assert!(matches!(
        role_draft(&h, |d| d.save.clone()),
        role_save::RoleSave::Sending { .. }
    ));
    settle(&mut h);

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
    assert!(
        h.shows("models-save-blocked"),
        "the newer rules can be loaded"
    );

    h.click("models-save-discard");
    role_draft(&h, |d| {
        assert_eq!(d.on_macro_quota, !wanted, "the host's rules are shown");
        assert!(d.base > base);
    });
    h.click("trig-macro");
    h.click("models-save-save");
    settle(&mut h);
    assert_eq!(stored_quota_rule(&h), Some(wanted));
}

#[gpui::test]
fn an_unanswered_role_save_keeps_the_draft(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    open_role(&mut h);
    add_first_model(&mut h);
    h.click("trig-macro");
    let wanted = role_draft(&h, |d| d.on_macro_quota);
    h.break_host();
    h.click("models-save-save");
    settle(&mut h);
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
    h.click("models-save-save");
    settle(&mut h);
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
    open_role(&mut h);
    let saves = h.sent("set_fallback_policy");
    let was_on = h.session.update(&mut h.vcx, |_, cx| {
        let ui = models_ui(session_id, cx);
        let draft = ui.drafts.get_mut(&role).expect("the page loaded a draft");
        assert_eq!(draft.base, None, "seeded without rules of its own");
        draft.on_macro_quota = !draft.on_macro_quota;
        draft.dirty = true;
        !draft.on_macro_quota
    });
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
    h.click("models-save-save");
    h.click("models-save-discard");
    role_draft(&h, |draft| {
        assert_eq!(
            draft.base,
            Some(("policy-role-implementer".to_owned(), 7)),
            "the form now shows the saved rules"
        );
        assert_eq!(draft.on_macro_quota, was_on);
        assert!(!draft.dirty);
    });
    settle(&mut h);
    assert_eq!(h.sent("set_fallback_policy"), saves);
}

#[gpui::test]
fn a_capture_board_never_writes_rules_to_a_real_host(cx: &mut TestAppContext) {
    for live in [true, false] {
        let mut h = Harness::open(cx, live);
        h.session.update(&mut h.vcx, |s, cx| {
            s.apply_initial_view("settings-models").expect("known stem");
            cx.notify();
        });
        settle(&mut h);
        let (orders, rules) = if live { (0, 0) } else { (5, 1) };
        assert_eq!(h.sent("set_fallback_policy"), orders);
        assert_eq!(h.sent("set_model_approval_policy"), rules);
        assert!(h.shows("models-open-implementer"));
    }
}
