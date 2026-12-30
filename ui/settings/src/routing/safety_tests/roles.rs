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
    h.click("models-recover-2");
    settle(&mut h);
    assert_eq!(stored_quota_rule(&h), Some(before));
    role_draft(&h, |d| {
        assert!(d.dirty, "an edit made while saving is still unsaved");
        assert_eq!(d.failback_policy, v1::FailbackPolicy::FailbackManual);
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

/// What the first model of the role's draft is called on the host.
fn first_model(h: &Harness) -> String {
    role_draft(h, |d| d.chain[0].model_key.clone())
}

fn stored_rule(h: &Harness, model: &str) -> v1::ModelApprovalPolicy {
    h.rt.block_on(h.store.model_approval_policy(ROLE, model))
        .expect("the rule is read")
}

#[gpui::test]
fn an_unanswered_rule_holds_back_the_order_and_is_not_sent_twice(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    open_role(&mut h);
    add_first_model(&mut h);
    settle(&mut h);
    h.click("models-ask-route-0");
    let model = first_model(&h);
    let orders = h.sent("set_fallback_policy");
    h.break_host();
    h.click("models-save-save");
    settle(&mut h);
    assert_eq!(h.sent("set_fallback_policy"), orders, "no order is sent");
    assert!(h.shows("approval-save-error") && h.shows("role-save-error"));
    role_draft(&h, |d| {
        assert!(d.dirty && d.chain_dirty && d.chain.len() == 1);
        assert!(
            matches!(&d.save, role_save::RoleSave::Failed(why)
                if why.contains("model order") && why.contains("the approval rule for")),
            "{:?}",
            d.save
        );
    });

    // The host stored the rule after all; only its answer was lost.
    h.restore_host();
    let rule = v1::ModelApprovalPolicy {
        require_owner_approval: true,
        ..stored_rule(&h, &model)
    };
    h.rt.block_on(h.store.set_model_approval_policy(rule))
        .expect("the rule is stored");
    let stored = stored_rule(&h, &model);
    h.click("models-save-save");
    settle(&mut h);
    assert_eq!(h.sent("set_fallback_policy"), orders + 1);
    assert_eq!(stored_rule(&h, &model), stored, "it was not written again");
    assert!(!h.shows("approval-save-error") && !h.shows("models-save-save"));
}

#[gpui::test]
fn a_save_that_stops_holds_back_the_order_and_reads_what_was_stored(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    let session_id = h.session.entity_id();
    open_role(&mut h);
    add_first_model(&mut h);
    settle(&mut h);
    h.click("models-ask-route-0");
    let rules = h.session.update(&mut h.vcx, |_, cx| {
        let draft = models_ui(session_id, cx).drafts.get_mut(ROLE).unwrap();
        draft.save = role_save::RoleSave::Sending { edits: draft.edits };
        approvals::begin_save(session_id, ROLE, cx)
    });
    assert_eq!(rules.len(), 1);
    let sent = h.rt.block_on(approvals::send_rules(h.store.clone(), rules));
    assert!(approvals::all_saved(&Ok(sent)));
    let stopped = h.rt.block_on(async {
        let task = tokio::spawn(std::future::pending());
        task.abort();
        task.await
    });
    assert!(!approvals::all_saved(&stopped), "nobody knows");
    h.session.update(&mut h.vcx, |s, cx| {
        approvals::finish_save(s, ROLE, stopped, cx);
        assert_eq!(approvals::rules_state(s, ROLE, cx).errors.len(), 1);
        role_save::hold_order(s, ROLE, cx);
    });
    role_draft(&h, |d| {
        assert!(d.dirty && matches!(d.save, role_save::RoleSave::Failed(_)));
    });
    settle(&mut h);
    let left = h.session.read_with(&h.vcx, |s, cx| {
        approvals::has_unsaved(s.entity_id, Some(ROLE), cx)
    });
    assert!(!left, "the stored rule is not sent again");
    let (rules, orders) = (
        h.sent("set_model_approval_policy"),
        h.sent("set_fallback_policy"),
    );
    h.click("models-save-save");
    settle(&mut h);
    assert_eq!(h.sent("set_model_approval_policy"), rules);
    assert_eq!(h.sent("set_fallback_policy"), orders + 1);
}

#[gpui::test]
fn only_stored_rules_bring_up_a_role_the_host_does_not_have(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    const GATED: &str = "gpt-6.3-astra";
    let default = stored_rule(&h, GATED);
    assert!(default.require_owner_approval && !approvals::is_stored(&default));
    for role in ["root", "auditor"] {
        let rule = v1::ModelApprovalPolicy {
            role_key: role.to_owned(),
            ..default.clone()
        };
        h.rt.block_on(h.store.set_model_approval_policy(rule))
            .expect("the rule is stored");
    }
    h.drive();
    h.edit_snapshot(|snapshot| {
        let model = v1::Model {
            model_key: GATED.to_owned(),
            harness_key: "codex".to_owned(),
            ..Default::default()
        };
        Arc::make_mut(&mut snapshot.models).insert(format!("codex/{GATED}"), model);
        let agents = Arc::make_mut(&mut snapshot.agents);
        let agent = agents.values_mut().next().expect("the atlas has agents");
        agent.role_key = "auditor".to_owned();
    });
    show(&mut h, SettingsPage::Models);
    settle(&mut h);
    h.drive();
    let listed = h
        .session
        .update(&mut h.vcx, |s, cx| models_rows(s, 880.0, cx));
    let extra: Vec<&str> = listed
        .iter()
        .map(|row| row.role_key.as_str())
        .filter(|key| !models_text::ROLES.iter().any(|(known, _)| known == key))
        .collect();
    assert_eq!(
        extra,
        ["auditor"],
        "a custom role in use, without a role nothing uses and the ones that only have defaults"
    );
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
