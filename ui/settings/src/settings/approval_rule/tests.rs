//! A rule keeps its own revision: nothing is written from values the host did not return.

use std::time::{Duration, Instant};

use gpui::TestAppContext;

use super::super::test_support::Harness;
use super::*;
use akort_ui_session::session::SettingsPage;

const ROLE: &str = "builder";
const OPEN: &str = "model-open";
const STRICT: &str = "model-strict";

fn stored(h: &Harness, model: &str) -> v1::ModelApprovalPolicy {
    h.rt.block_on(h.store.model_approval_policy(ROLE, model))
        .expect("rule reads")
}

/// Stores a rule as another window would; this session is not told.
fn put_rule(h: &Harness, model: &str, require: bool, quota: Option<u32>) {
    let policy = v1::ModelApprovalPolicy {
        require_owner_approval: require,
        min_remaining_quota_pct: quota,
        ..stored(h, model)
    };
    h.rt.block_on(h.store.set_model_approval_policy(policy))
        .expect("rule is stored");
}

fn seed_rules(h: &Harness) {
    put_rule(h, OPEN, false, None);
    put_rule(h, STRICT, true, Some(50));
}

fn link(h: &mut Harness, model: &str) {
    h.session.update(&mut h.vcx, |s, cx| {
        let anchor = SettingsAnchor::RoleModel {
            role: ROLE.to_owned(),
            model: model.to_owned(),
        };
        s.open_settings_at(SettingsPage::Models, anchor, cx);
    });
    h.vcx.run_until_parked();
}

/// Drives the host until every rule that was asked for or sent has its answer.
fn settle(h: &mut Harness) {
    let id = h.session.entity_id();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        h.drive();
        let busy = h.vcx.read(|cx| {
            let mut entries = rules(id, cx).into_iter().flat_map(BTreeMap::values);
            entries.any(|entry| entry.sending || entry.load == Load::Running)
        });
        if !busy {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "a rule is still loading or saving"
        );
    }
}

fn shown(h: &Harness, model: &str) -> RuleView {
    h.session
        .read_with(&h.vcx, |s, cx| approval_rule(s, ROLE, model, cx))
}

fn known(ask_first: bool, keep_free_pct: Option<u32>) -> RuleView {
    RuleView::Known {
        values: RuleValues {
            ask_first,
            keep_free_pct,
        },
        outdated: false,
    }
}

fn load(h: &mut Harness, model: &str) {
    h.session.update(&mut h.vcx, |s, cx| {
        load_rules(s, ROLE, [model.to_owned()], true, cx);
    });
}

fn set_ask(h: &mut Harness, model: &str, ask: bool) -> bool {
    h.session.update(&mut h.vcx, |s, cx| {
        edit_rule(s, ROLE, model, |values| values.ask_first = ask, cx)
    })
}

#[gpui::test]
fn a_link_to_a_rule_shows_its_stored_values_and_writes_nothing(cx: &mut TestAppContext) {
    let mut h = Harness::open(cx, true);
    seed_rules(&h);
    let writes = h.sent("set_model_approval_policy");
    for (model, stored) in [(STRICT, known(true, Some(50))), (OPEN, known(false, None))] {
        link(&mut h, model);
        settle(&mut h);
        assert_eq!(shown(&h, model), stored, "{model}");
        assert!(h.shows("settings-anchor"), "{model} is marked");
    }
    assert!(set_ask(&mut h, OPEN, true), "it can be changed right away");
    assert_eq!(h.sent("set_model_approval_policy"), writes);
}

#[gpui::test]
fn a_rule_is_loading_until_the_host_answers_and_cannot_be_changed_before(cx: &mut TestAppContext) {
    let mut h = Harness::open(cx, true);
    // Stored without reading it first, so nothing in this app knows the rule.
    let policy = strict_default_model_policy(ROLE, STRICT, 1);
    let policy = v1::ModelApprovalPolicy {
        min_remaining_quota_pct: Some(50),
        ..policy
    };
    h.rt.block_on(h.store.set_model_approval_policy(policy))
        .expect("rule is stored");
    link(&mut h, STRICT);
    assert_eq!(shown(&h, STRICT), RuleView::Loading);
    assert!(h.shows("models-rule-loading-other-0"));
    assert!(!h.shows("models-ask-other-0"), "no guessed switch");
    assert!(!set_ask(&mut h, STRICT, false));
    assert!(!has_unsaved_rule(&h));
    settle(&mut h);
    assert_eq!(shown(&h, STRICT), known(true, Some(50)));
}

fn has_unsaved_rule(h: &Harness) -> bool {
    let id = h.session.entity_id();
    h.vcx.read(|cx| has_unsaved(id, Some(ROLE), cx))
}

#[gpui::test]
fn one_rule_is_saved_with_its_own_values_and_revision(cx: &mut TestAppContext) {
    let mut h = Harness::open(cx, true);
    seed_rules(&h);
    link(&mut h, STRICT);
    settle(&mut h);
    let open_before = stored(&h, OPEN);
    h.vcx.run_until_parked();
    assert!(set_ask(&mut h, STRICT, false));
    let writes = h.sent("set_model_approval_policy");
    h.click("models-save-save");
    settle(&mut h);
    assert_eq!(h.sent("set_model_approval_policy"), writes + 1);
    let strict = stored(&h, STRICT);
    assert!(!strict.require_owner_approval);
    assert_eq!(strict.min_remaining_quota_pct, Some(50));
    assert_eq!(stored(&h, OPEN), open_before, "the other rule is untouched");
    assert!(
        set_ask(&mut h, STRICT, true),
        "the saved revision is loaded"
    );
    h.click("models-save-save");
    settle(&mut h);
    assert!(stored(&h, STRICT).require_owner_approval);
}

#[gpui::test]
fn a_load_that_was_overtaken_is_ignored(cx: &mut TestAppContext) {
    let mut h = Harness::open(cx, true);
    seed_rules(&h);
    link(&mut h, OPEN);
    settle(&mut h);
    load(&mut h, OPEN);
    let id = h.session.entity_id();
    h.vcx.update(|_, cx| {
        let entry = rules_mut(id, cx).get_mut(&rule_key(ROLE, OPEN)).unwrap();
        entry.load_seq += 1;
        entry.load = Load::Idle;
        entry.loaded.as_mut().unwrap().policy_revision = 99;
    });
    settle(&mut h);
    h.vcx.read(|cx| {
        let entry = entry(id, &rule_key(ROLE, OPEN), cx).unwrap();
        assert_eq!(entry.loaded.as_ref().unwrap().policy_revision, 99);
    });
}

#[gpui::test]
fn a_failed_load_says_so_and_keeps_the_rule_locked(cx: &mut TestAppContext) {
    let mut h = Harness::open(cx, true);
    seed_rules(&h);
    let writes = h.sent("set_model_approval_policy");
    link(&mut h, OPEN);
    settle(&mut h);
    h.break_host();
    load(&mut h, OPEN);
    settle(&mut h);
    assert_eq!(shown(&h, OPEN), RuleView::Failed);
    assert!(!h.shows("models-ask-other-0"));
    assert!(!set_ask(&mut h, OPEN, true));
    h.restore_host();
    h.click("models-rule-retry-other-0");
    settle(&mut h);
    assert_eq!(shown(&h, OPEN), known(false, None));
    assert_eq!(h.sent("set_model_approval_policy"), writes);
}

#[gpui::test]
fn a_rule_changed_elsewhere_blocks_the_save_until_it_is_discarded(cx: &mut TestAppContext) {
    let mut h = Harness::open(cx, true);
    seed_rules(&h);
    link(&mut h, OPEN);
    settle(&mut h);
    assert!(set_ask(&mut h, OPEN, true));
    put_rule(&h, OPEN, false, Some(35));
    load(&mut h, OPEN);
    settle(&mut h);
    assert!(matches!(
        shown(&h, OPEN),
        RuleView::Known { outdated: true, .. }
    ));
    assert!(!set_ask(&mut h, OPEN, false), "locked");
    let writes = h.sent("set_model_approval_policy");
    assert!(h.shows("models-save-blocked"));
    h.click("models-save-save");
    settle(&mut h);
    assert_eq!(h.sent("set_model_approval_policy"), writes);
    h.click("models-save-discard");
    assert_eq!(shown(&h, OPEN), known(false, Some(35)));
}

#[gpui::test]
fn a_refused_rule_save_keeps_the_edited_values(cx: &mut TestAppContext) {
    let mut h = Harness::open(cx, true);
    seed_rules(&h);
    link(&mut h, STRICT);
    settle(&mut h);
    assert!(set_ask(&mut h, STRICT, false));
    h.break_host();
    h.click("models-save-save");
    settle(&mut h);
    assert!(h.shows("approval-save-error"));
    assert_eq!(
        shown(&h, STRICT),
        known(false, Some(50)),
        "the edit is kept"
    );
    assert!(has_unsaved_rule(&h));
    h.restore_host();
    h.click("models-save-save");
    settle(&mut h);
    assert!(!h.shows("approval-save-error"));
    assert!(!stored(&h, STRICT).require_owner_approval);
}

#[gpui::test]
fn an_edit_made_while_saving_never_lands_on_someone_elses_rule(cx: &mut TestAppContext) {
    let h = Harness::open(cx, true);
    let id = h.session.entity_id();
    let policy = |ask, revision| v1::ModelApprovalPolicy {
        role_key: ROLE.to_owned(),
        model_key: OPEN.to_owned(),
        require_owner_approval: ask,
        min_remaining_quota_pct: None,
        policy_revision: revision,
    };
    let mut vcx = h.vcx.clone();
    let newer = RuleValues {
        ask_first: false,
        keep_free_pct: Some(10),
    };
    for (receipt, theirs, base) in [(Some(3), 4, 3), (None, 4, 2), (Some(3), 3, 3)] {
        vcx.update(|_, cx| {
            let entry = rules_mut(id, cx).entry(rule_key(ROLE, OPEN)).or_default();
            entry.sending = true;
            entry.draft = Some(RuleDraft {
                base: 2,
                values: newer,
            });
            let result = SentRule {
                sent: policy(true, 2),
                outcome: Ok(receipt),
                read: Some(policy(theirs == 3, theirs)),
            };
            settle_sent(id, vec![result], cx);
            let entry = entry_draft(id, cx);
            assert_eq!(entry.base, base);
            assert_eq!(entry.values, newer);
        });
    }
}

fn entry_draft(id: EntityId, cx: &App) -> RuleDraft {
    entry(id, &rule_key(ROLE, OPEN), cx)
        .and_then(|entry| entry.draft)
        .expect("the newer edit is kept")
}

#[gpui::test]
fn two_sessions_keep_separate_rule_drafts(cx: &mut TestAppContext) {
    let mut first = Harness::open(cx, true);
    let mut second = Harness::open(cx, true);
    for h in [&mut first, &mut second] {
        seed_rules(h);
        link(h, OPEN);
        settle(h);
    }
    assert!(set_ask(&mut first, OPEN, true));
    assert_eq!(shown(&first, OPEN), known(true, None));
    assert_eq!(shown(&second, OPEN), known(false, None));
    assert!(has_unsaved_rule(&first) && !has_unsaved_rule(&second));
}
