//! Unknown mission project ids trigger bounded project-list refreshes as deltas arrive.

use std::cell::RefCell;
use std::sync::Arc;

use akort_client::AkortStore;
use akort_client::shadow::atlas::IMPORT_SHADOW_CLAUDE as CLAUDE;
use gpui::TestAppContext;
use tokio::sync::oneshot;

use super::host::Setup;
use super::{import, listed, run};
use crate::session::HistoryImportPhase::Running;
use crate::v1;

fn load_projects(setup: &Setup, cx: &mut TestAppContext) {
    setup.session.update(cx, |s, cx| s.refresh_projects(cx));
    setup.until(cx, |s| s.projects_loaded && !s.projects_fetch_in_flight);
}

fn create_project(rt: &tokio::runtime::Runtime, store: &AkortStore, name: &str) -> String {
    let receipt = rt
        .block_on(store.upsert_project(None, name, None, v1::ProjectSettings::default(), None))
        .expect("project created");
    receipt.result.expect("project ref").id
}

fn create_mission(
    rt: &tokio::runtime::Runtime,
    store: &AkortStore,
    project_id: &str,
    goal: &str,
) -> String {
    let receipt = rt
        .block_on(store.create_mission(
            project_id,
            goal,
            Some(goal.to_owned()),
            v1::RuntimeMode::ApprovalRequired,
            v1::InteractionMode::Default,
            v1::WorktreePolicy::SharedCheckout,
            None,
        ))
        .expect("mission created");
    receipt.result.expect("mission ref").id
}

fn wait_entered(setup: &Setup, cx: &mut TestAppContext, entered: oneshot::Receiver<()>) {
    let rx = RefCell::new(Some(entered));
    setup.until(cx, |_| {
        let mut slot = rx.borrow_mut();
        let Some(rx) = slot.as_mut() else {
            return true;
        };
        match rx.try_recv() {
            Ok(()) => {
                *slot = None;
                true
            }
            Err(oneshot::error::TryRecvError::Empty) => false,
            Err(oneshot::error::TryRecvError::Closed) => panic!("project list gate dropped"),
        }
    });
}

#[gpui::test]
fn mission_delta_for_unknown_project_during_import_makes_project_visible_before_commit(
    cx: &mut TestAppContext,
) {
    let setup = Setup::open(cx);
    load_projects(&setup, cx);
    let (rt, store) = setup
        .session
        .read_with(cx, |s, _| (s.rt.clone(), s.store.clone()));
    let project_id = create_project(&rt, &store, "Imported Repo");
    setup.until(cx, |s| s.snapshot.projects.contains_key(&project_id));

    let release_commit = setup.hold_commit(CLAUDE);
    run(&setup, cx, Vec::new(), vec![import(&setup, CLAUDE)]);
    setup.until(cx, |s| {
        s.history_import
            .current()
            .is_some_and(|source| source.id == CLAUDE)
    });
    setup.settle(cx);

    // High synthetic revisions avoid colliding with the store's own revision counter on refresh.
    setup.session.update(cx, |s, cx| {
        let mut next = (*s.snapshot).clone();
        next.revision = next.revision.max(10_000) + 1;
        let mut projects = (*next.projects).clone();
        projects.remove(&project_id);
        next.projects = Arc::new(projects);
        s.publish_for_test(Arc::new(next), cx);
        assert!(!s.snapshot.projects.contains_key(&project_id));
        assert!(!s.projects_fetch_in_flight);
    });

    setup.session.update(cx, |s, cx| {
        let mut next = (*s.snapshot).clone();
        next.revision += 1;
        let mut missions = (*next.missions).clone();
        missions.insert(
            "m-imported-live".to_owned(),
            v1::Mission {
                r#ref: Some(v1::Ref {
                    kind: "missions".to_owned(),
                    id: "m-imported-live".to_owned(),
                    revision: 1,
                    ..Default::default()
                }),
                project_id: project_id.clone(),
                title: "Imported thread".to_owned(),
                ..Default::default()
            },
        );
        next.missions = Arc::new(missions);
        s.publish_for_test(Arc::new(next), cx);
        assert!(s.projects_fetch_in_flight);
    });

    setup.until(cx, |s| s.snapshot.projects.contains_key(&project_id));
    assert_eq!(setup.phases(cx), listed(&[(CLAUDE, Running)]));

    release_commit.send(()).expect("the commit waits");
    setup.finish(cx);
}

#[gpui::test]
fn unknown_project_never_listed_by_host_triggers_exactly_one_refresh(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    load_projects(&setup, cx);
    let (rt, store, shadow) = setup.session.read_with(cx, |s, _| {
        (
            s.rt.clone(),
            s.store.clone(),
            s.shadow.clone().expect("shadow"),
        )
    });
    let ghost_project = create_project(&rt, &store, "Ghost");
    let ghost_mission = create_mission(&rt, &store, &ghost_project, "orphan mission");
    let other_project = create_project(&rt, &store, "Other");
    setup.until(cx, |s| {
        s.snapshot.projects.contains_key(&ghost_project)
            && s.snapshot.projects.contains_key(&other_project)
            && s.snapshot.missions.contains_key(&ghost_mission)
    });

    let (first_entered, first_release) = shadow.pause_next_project_list();
    assert!(shadow.delete_project(&ghost_project));
    wait_entered(&setup, cx, first_entered);

    let (mut second_entered, _second_release) = shadow.pause_next_project_list();
    first_release.send(()).expect("first refresh waits");
    setup.until(cx, |s| !s.projects_fetch_in_flight);
    setup.settle(cx);

    let other_mission = create_mission(&rt, &store, &other_project, "bump missions");
    setup.until(cx, |s| s.snapshot.missions.contains_key(&other_mission));
    setup.settle(cx);

    setup.session.read_with(cx, |s, _| {
        assert!(!s.snapshot.projects.contains_key(&ghost_project));
        assert!(!s.projects_fetch_in_flight);
    });
    assert!(matches!(
        second_entered.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
}

#[gpui::test]
fn unknown_project_seen_during_fetch_is_fetched_afterwards(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    load_projects(&setup, cx);
    let (rt, store, shadow) = setup.session.read_with(cx, |s, _| {
        (
            s.rt.clone(),
            s.store.clone(),
            s.shadow.clone().expect("shadow"),
        )
    });

    let (first_entered, first_release) = shadow.pause_next_project_list();
    setup.session.update(cx, |s, cx| s.refresh_projects(cx));
    wait_entered(&setup, cx, first_entered);

    let during_project = create_project(&rt, &store, "During Fetch");
    let during_mission = create_mission(&rt, &store, &during_project, "arrived mid-fetch");
    assert!(shadow.delete_project(&during_project));
    setup.until(cx, |s| {
        s.snapshot.missions.contains_key(&during_mission)
            && !s.snapshot.projects.contains_key(&during_project)
    });
    setup
        .session
        .read_with(cx, |s, _| assert!(s.projects_fetch_in_flight));

    let (second_entered, second_release) = shadow.pause_next_project_list();
    first_release.send(()).expect("first fetch waits");
    wait_entered(&setup, cx, second_entered);

    second_release.send(()).expect("second fetch waits");
    setup.until(cx, |s| !s.projects_fetch_in_flight);
}
