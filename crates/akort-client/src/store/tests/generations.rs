use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::design::decision_only_gate;
use super::helpers::{reference, shadow_store, test_state};
use crate::store::bounded::{check_row, guide_pr_id};
use crate::store::cursor_flush::CursorLedger;
use crate::store::listing::ShortLists;
use crate::store::scheduled::ScheduledTasksWatermark;
use crate::store::validate::validate_update_status;
use crate::store::{State, StoreSnapshot};
use crate::sync::InterestTable;
use crate::v1::event::Change;
use crate::{ClientError, v1};

#[test]
fn an_older_roi_response_never_overwrites_a_newer_one() {
    let mut state = State {
        view: StoreSnapshot::default(),
        table: InterestTable::new(String::from("env-local")),
        commands: BTreeMap::new(),
        unrecorded: BTreeMap::new(),
        cursors: CursorLedger::default(),
        seen: BTreeSet::new(),
        seen_order: VecDeque::new(),
        refresh_requests: 0,
        refresh_applied: BTreeMap::new(),
        refresh_scoped_latest: BTreeMap::new(),
        global_guide_invalidated_gen: 0,
        scheduled_tasks_watermark: ScheduledTasksWatermark::default(),
        project_sync: crate::project_sync::ProjectSyncState::default(),
        in_flight_project_reads: 0,
        short_lists: ShortLists::default(),
        page_reads: Default::default(),
    };
    let summary = |cost| v1::MissionRoiSummary {
        observed_cost_micros: cost,
        ..Default::default()
    };
    let older = state.begin_refresh();
    let newer = state.begin_refresh();
    let other = state.begin_refresh();
    assert!(state.apply_roi_summary("m1", newer, summary(2)));
    assert!(!state.apply_roi_summary("m1", older, summary(1)));
    assert_eq!(state.view.roi_summaries["m1"].observed_cost_micros, 2);
    assert!(
        state.apply_roi_summary("m2", older, summary(7)),
        "generations are compared per mission"
    );
    assert!(state.apply_roi_summary("m1", other, summary(3)));
    assert_eq!(state.view.roi_summaries["m1"].observed_cost_micros, 3);
}

#[test]
fn refresh_generations_drop_older_responses_per_key() {
    let mut state = State {
        view: StoreSnapshot::default(),
        table: InterestTable::new(String::from("env-local")),
        commands: BTreeMap::new(),
        unrecorded: BTreeMap::new(),
        cursors: CursorLedger::default(),
        seen: BTreeSet::new(),
        seen_order: VecDeque::new(),
        refresh_requests: 0,
        refresh_applied: BTreeMap::new(),
        refresh_scoped_latest: BTreeMap::new(),
        global_guide_invalidated_gen: 0,
        scheduled_tasks_watermark: ScheduledTasksWatermark::default(),
        project_sync: crate::project_sync::ProjectSyncState::default(),
        in_flight_project_reads: 0,
        short_lists: ShortLists::default(),
        page_reads: Default::default(),
    };
    let older = state.begin_refresh();
    let newer = state.begin_refresh();
    assert!(state.accept_generation("tab_bindings", newer));
    assert!(!state.accept_generation("tab_bindings", older));
    assert!(state.accept_generation("import_items:m1", older));
    assert!(
        state.accept_generation("tab_bindings", newer),
        "same request may reapply"
    );
}

#[test]
fn guide_invalidation_ids_name_their_pr() {
    assert_eq!(guide_pr_id("guide-pr-7-12"), "pr-7");
    assert_eq!(guide_pr_id("guide-pr-x"), "guide-pr-x");
    assert_eq!(guide_pr_id("guide--3"), "guide--3");
    assert_eq!(guide_pr_id("pr-9"), "pr-9");
}

#[test]
fn f713_scoped_snapshots_never_advance_the_global_replacement_generation() {
    let mut state = test_state();
    let global = state.begin_refresh();
    let scoped = state.begin_refresh();
    assert!(state.accept_listing("thread_read_grants", "mission-1", false, scoped));
    assert!(
        state.accept_listing("thread_read_grants", "all", true, global),
        "an earlier global snapshot still installs after a scoped one"
    );
    assert!(!state.accept_listing("thread_read_grants", "mission-1", false, global));
    assert!(state.accept_listing("thread_read_grants", "mission-2", false, global));

    let mut grant = v1::ThreadReadGrant {
        r#ref: reference("thread_read_grant", "g", 5),
        thread_id: "th".into(),
        grantee_id: "agent".into(),
        grantee_kind: Some(v1::ThreadReadGranteeKind::Agent as i32),
        ..Default::default()
    };
    state.view.apply_thread_read_grant(grant.clone()).unwrap();
    grant.r#ref = reference("thread_read_grant", "g", 2);
    grant.grantee_id = "older".into();
    state
        .view
        .hydrate(|v| &mut v.thread_read_grants, vec![grant], true);
    assert_eq!(state.view.thread_read_grants["g"].grantee_id, "agent");
}

#[tokio::test]
async fn f729_malformed_detail_reads_are_refused_even_when_superseded() {
    let store = shadow_store();
    let inner = store.inner.clone();
    let (older, newer) = {
        let mut state = inner.state.lock();
        (state.begin_refresh(), state.begin_refresh())
    };
    let good = decision_only_gate(v1::DesignGateState::Waived);
    inner
        .reduce_fresh("design_gate:n", newer, check_row(&good), |view| {
            view.apply_design_gate(good.clone())
        })
        .unwrap();
    let mut bad = good.clone();
    bad.state = Some(99);
    let result = inner.reduce_fresh("design_gate:n", older, check_row(&bad), |view| {
        view.apply_design_gate(bad.clone())
    });
    assert!(matches!(result, Err(ClientError::InvalidArgument(_))));
    assert_eq!(store.snapshot().rejected_malformed_events, 1);
    let status = v1::UpdateStatus::default();
    let result = inner.reduce_fresh(
        "update_status",
        older,
        validate_update_status(&status),
        |view| view.apply_update_status(status.clone()),
    );
    assert!(result.is_err());
    assert_eq!(store.snapshot().rejected_malformed_events, 2);
    let fine = good.clone();
    assert_eq!(
        inner.reduce_fresh("design_gate:n", older, check_row(&fine), |_| {
            panic!("superseded valid reads never apply")
        }),
        Ok(())
    );
}

#[test]
fn f730_guide_invalidations_supersede_in_flight_guide_reads() {
    let mut state = test_state();
    let in_flight = state.begin_refresh();
    state.apply_event(v1::Event {
        change: Some(Change::Invalidated(v1::Ref {
            kind: "guides".into(),
            id: "guide-pr-1-3".into(),
            ..Default::default()
        })),
        ..Default::default()
    });
    assert!(state.view.is_pr_guide_stale("pr-1"));
    assert!(!state.accept_guide_generation("pr-1", in_flight));
    assert!(
        state.accept_guide_generation("pr-2", in_flight),
        "other PRs unaffected"
    );
    let after = state.begin_refresh();
    assert!(state.accept_guide_generation("pr-1", after));

    let in_flight = state.begin_refresh();
    state.apply_event(v1::Event {
        change: Some(Change::Invalidated(v1::Ref {
            kind: "guide".into(),
            ..Default::default()
        })),
        ..Default::default()
    });
    assert!(
        !state.accept_guide_generation("pr-3", in_flight),
        "global covers every PR"
    );
    let after = state.begin_refresh();
    assert!(state.accept_guide_generation("pr-3", after));
}

#[tokio::test]
async fn f730_review_guide_landing_after_invalidation_keeps_the_stale_mark() {
    let store = shadow_store();
    let generation = store.inner.state.lock().begin_refresh();
    {
        let mut state = store.inner.state.lock();
        state.apply_event(v1::Event {
            change: Some(Change::Invalidated(v1::Ref {
                kind: "guides".into(),
                id: "pr-1".into(),
                ..Default::default()
            })),
            ..Default::default()
        });
        assert!(!state.accept_guide_generation("pr-1", generation));
        store.inner.publish(&mut state);
    }
    assert!(store.snapshot().is_pr_guide_stale("pr-1"));
}
