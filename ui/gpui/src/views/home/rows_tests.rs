//! What Home builds, what it reads, and where it stays scrolled, with 1,000 threads in 100 projects.

use std::sync::Arc;

use akort_client::StoreSnapshot;
use gpui::{Pixels, ScrollDelta, ScrollEvent, TestAppContext, point, px, size};

use super::cards::listed_projects;
use super::{MAX_THREADS_PER_PROJECT, composer_input, live_filter, scroll_to_top};
use crate::v1;
use crate::window_tests::scale::ScaleApp;
use akort_ui_kit::scale_counters::{Rows, Surface};
use akort_ui_session::project_index::project_index;
use akort_ui_session::session::ManagementView;
use akort_ui_session::test_support::scale::{Scale, mission_id, put_row};

const PROJECTS: usize = 100;
const THREADS: usize = 1_000;
/// Four card rows of two: the 960 px window and 300 px of overdraw on either side, at about 400 px a card.
const VISIBLE_AND_OVERDRAW: usize = 8;
/// A card counts itself and its thread lines.
const CARD: usize = 1 + MAX_THREADS_PER_PROJECT;

fn open_home(cx: &mut TestAppContext) -> ScaleApp {
    let scale = Scale {
        visible_rows: 20,
        other_rows: THREADS,
        agents: THREADS,
        threads: THREADS,
        projects: PROJECTS,
    };
    let mut app = ScaleApp::open(scale, cx);
    app.take_counts();
    app.act(|session, cx| session.open_management(Some(ManagementView::Home), cx));
    app
}

fn home_rows(app: &mut ScaleApp) -> Rows {
    app.take_counts().rows(Surface::Home)
}

fn scroll(app: &mut ScaleApp, by: f32) {
    app.vcx.simulate_event(ScrollEvent {
        position: point(px(900.0), px(500.0)),
        delta: ScrollDelta::Pixels(point(px(0.0), px(by))),
        ..Default::default()
    });
    app.vcx.run_until_parked();
}

fn top_of(app: &mut ScaleApp, selector: String) -> Option<Pixels> {
    let selector: &'static str = Box::leak(selector.into_boxed_str());
    app.vcx.debug_bounds(selector).map(|bounds| bounds.top())
}

/// A thread of a left card on screen, and where. A right card changes rows when the pairs shift.
fn shown_thread(app: &mut ScaleApp) -> (String, Pixels) {
    (0..PROJECTS)
        .find_map(|thread| {
            let selector = format!("home-thread-{}", mission_id(thread));
            let top = top_of(app, selector.clone())?;
            (top > px(100.0)).then_some((selector, top))
        })
        .expect("a first thread of some project is on screen")
}

fn draft(app: &mut ScaleApp) -> String {
    app.vcx
        .update(|_, cx| composer_input(cx).read(cx).text().to_owned())
}

fn composer_focused(app: &mut ScaleApp) -> bool {
    app.vcx
        .update(|window, cx| composer_input(cx).read(cx).is_focused(window))
}

fn request(id: &str, resolved: bool) -> v1::OwnerRequest {
    v1::OwnerRequest {
        r#ref: Some(v1::Ref {
            id: id.to_owned(),
            kind: "requests".to_owned(),
            ..Default::default()
        }),
        source_mission_id: Some(mission_id(0)),
        body: Some(v1::owner_request::Body::Approval(v1::ApprovalBody {
            summary: "Run the snapshot".to_owned(),
            ..Default::default()
        })),
        resolution: resolved.then(Default::default),
        ..Default::default()
    }
}

fn put_request(snapshot: &mut StoreSnapshot, id: &str, resolved: bool) {
    Arc::make_mut(&mut snapshot.requests).insert(id.to_owned(), request(id, resolved));
}

fn put_update(snapshot: &mut StoreSnapshot, phase: v1::UpdatePhase) {
    snapshot.update_status = Some(Arc::new(v1::UpdateStatus {
        phase: Some(phase as i32),
        ..Default::default()
    }));
}

fn put_thread(snapshot: &mut StoreSnapshot, project: &str, thread: &str) {
    let mission = v1::Mission {
        project_id: project.to_owned(),
        title: thread.to_owned(),
        ..Default::default()
    };
    Arc::make_mut(&mut snapshot.missions).insert(thread.to_owned(), mission);
}

#[gpui::test]
fn only_cards_near_the_viewport_are_built(cx: &mut TestAppContext) {
    let mut app = open_home(cx);
    let first = home_rows(&mut app);
    println!("first frame: {} cards, {first:?}", first.built / CARD);
    assert!((CARD..=CARD * VISIBLE_AND_OVERDRAW).contains(&first.built));
    assert!(first.visited <= VISIBLE_AND_OVERDRAW * THREADS / PROJECTS);

    for _ in 0..4 {
        scroll(&mut app, -900.0);
        let scrolled = home_rows(&mut app);
        println!("scrolled: {} cards, {scrolled:?}", scrolled.built / CARD);
        assert!((CARD..=CARD * VISIBLE_AND_OVERDRAW).contains(&scrolled.built));
        assert!(scrolled.visited <= VISIBLE_AND_OVERDRAW * THREADS / PROJECTS);
    }

    app.vcx.update(|window, _| window.refresh());
    let repainted = home_rows(&mut app);
    println!(
        "same cards again: {} cards, {repainted:?}",
        repainted.built / CARD
    );
    assert!(repainted.built > 0);
    assert_eq!(repainted.visited, 0);

    app.publish(|_| {});
    assert_eq!(home_rows(&mut app), Rows::default());
    app.publish(|snapshot| put_row(snapshot, 1, 0, "A longer streamed answer".to_owned()));
    assert_eq!(home_rows(&mut app), Rows::default());
}

#[gpui::test]
fn the_end_of_a_long_page_can_be_reached_in_one_scroll(cx: &mut TestAppContext) {
    let mut app = open_home(cx);
    scroll(&mut app, -1_000_000.0);
    let last = format!("home-threads-more-proj-{:03}", PROJECTS - 1);
    let button = Box::leak(last.into_boxed_str());
    let bounds = app.vcx.debug_bounds(button).expect("the last card");
    assert!(bounds.bottom() < px(960.0), "{bounds:?}");
}

#[gpui::test]
fn the_composer_keeps_its_text_and_focus_while_scrolled_away(cx: &mut TestAppContext) {
    let mut app = open_home(cx);
    assert!(composer_focused(&mut app));
    app.vcx.simulate_input("Fix ");
    for by in [-400.0, -9_000.0] {
        scroll(&mut app, by);
        assert!(composer_focused(&mut app));
        app.vcx.simulate_input("it ");
    }
    assert!(top_of(&mut app, "home-filter-all".to_owned()).is_none());
    let (selector, top) = shown_thread(&mut app);
    app.vcx.simulate_input("now");
    assert_eq!(
        top_of(&mut app, selector),
        Some(top),
        "typing moved the page"
    );
    assert_eq!(draft(&mut app), "Fix it it now");

    scroll(&mut app, 1_000_000.0);
    assert!(composer_focused(&mut app));
    app.vcx.simulate_input("!");
    assert_eq!(draft(&mut app), "Fix it it now!");
}

#[gpui::test]
fn scrolling_back_does_not_take_the_focus(cx: &mut TestAppContext) {
    let mut app = open_home(cx);
    app.vcx.update(|window, cx| window.blur(cx));
    scroll(&mut app, -9_000.0);
    assert!(top_of(&mut app, "home-composer-field".to_owned()).is_none());
    scroll(&mut app, 1_000_000.0);
    assert!(top_of(&mut app, "home-composer-field".to_owned()).is_some());
    assert!(!composer_focused(&mut app));
}

#[gpui::test]
fn changes_elsewhere_leave_the_page_where_it_is(cx: &mut TestAppContext) {
    let mut app = open_home(cx);
    app.publish(|snapshot| {
        put_request(snapshot, "request-1", false);
        put_request(snapshot, "request-2", false);
    });
    assert!(top_of(&mut app, "home-review-request-1".to_owned()).is_some());
    scroll(&mut app, -9_000.0);
    fn assert_still(app: &mut ScaleApp, change: &str, edit: impl FnOnce(&mut StoreSnapshot)) {
        let (selector, top) = shown_thread(app);
        app.publish(edit);
        assert_eq!(top_of(app, selector), Some(top), "{change}");
    }
    assert_still(&mut app, "a finished request", |snapshot| {
        put_request(snapshot, "request-1", true);
    });
    assert_still(&mut app, "the last finished request", |snapshot| {
        put_request(snapshot, "request-2", true);
    });
    assert_still(&mut app, "a job that starts", |snapshot| {
        put_update(snapshot, v1::UpdatePhase::Staging);
    });
    assert_still(&mut app, "a job that ends", |snapshot| {
        put_update(snapshot, v1::UpdatePhase::Idle);
    });
    // Every pair of cards after the new one changes.
    assert_still(&mut app, "a thread in a new project", |snapshot| {
        put_thread(snapshot, "proj-0005", "mission-new");
    });
    assert_still(&mut app, "another busiest project", |snapshot| {
        put_thread(snapshot, "proj-099", "mission-more");
    });
    assert_still(&mut app, "a project without threads left", |snapshot| {
        let missions = Arc::make_mut(&mut snapshot.missions);
        for mission in missions.values_mut().filter(|m| m.project_id == "proj-002") {
            mission.archived = true;
        }
    });

    scroll(&mut app, 1_000_000.0);
    assert!(top_of(&mut app, "home-caught-up".to_owned()).is_some());
}

#[gpui::test]
fn background_stands_between_needs_you_and_the_threads_while_a_job_runs(cx: &mut TestAppContext) {
    let mut app = open_home(cx);
    let top = |app: &mut ScaleApp, id: &str| top_of(app, id.to_owned());
    app.publish(|snapshot| put_update(snapshot, v1::UpdatePhase::Available));
    assert_eq!(top(&mut app, "home-background"), None, "nothing runs");

    app.publish(|snapshot| put_update(snapshot, v1::UpdatePhase::Staging));
    let first = format!("home-thread-{}", mission_id(0));
    let needs = top(&mut app, "home-caught-up").expect("the block above");
    let jobs = top(&mut app, "home-background").expect("a job runs");
    let thread = top(&mut app, &first).expect("the first card");
    assert!(
        needs < jobs && jobs < thread,
        "{needs:?} {jobs:?} {thread:?}"
    );

    app.act(|session, cx| {
        session.center.project = Some("proj-000".to_owned());
        cx.notify();
    });
    assert_eq!(
        top(&mut app, "home-background"),
        None,
        "a job has no project"
    );
}

#[gpui::test]
fn overview_can_be_sent_to_the_top(cx: &mut TestAppContext) {
    let mut app = open_home(cx);
    scroll(&mut app, -9_000.0);
    assert!(top_of(&mut app, "home-filter-all".to_owned()).is_none());
    app.act(|_, cx| scroll_to_top(cx));
    assert!(top_of(&mut app, "home-filter-all".to_owned()).is_some());
}

#[gpui::test]
fn recent_stands_beside_overview_only_where_both_have_room(cx: &mut TestAppContext) {
    let mut app = open_home(cx);
    let mut column = |width: f32| {
        app.vcx.simulate_resize(size(px(width), px(960.0)));
        app.vcx.run_until_parked();
        app.vcx.debug_bounds("home-recent-column")
    };
    let wide = column(1_512.0).expect("room for both");
    assert_eq!((wide.size.width, wide.right()), (px(320.0), px(1_512.0)));
    assert!(column(1_300.0).is_none());
}

#[gpui::test]
fn a_filter_shows_its_project_and_home_opens_at_the_top(cx: &mut TestAppContext) {
    let mut app = open_home(cx);
    scroll(&mut app, -9_000.0);
    let filter = |app: &mut ScaleApp, project: Option<&str>| {
        let project = project.map(str::to_owned);
        app.act(|session, cx| {
            session.center.project = project;
            cx.notify();
        });
    };
    filter(&mut app, Some("proj-050"));
    assert!(top_of(&mut app, "home-filter-all".to_owned()).is_some());
    let only = format!("home-thread-{}", mission_id(50));
    assert!(top_of(&mut app, only).is_some());
    let other = format!("home-thread-{}", mission_id(0));
    assert!(top_of(&mut app, other.clone()).is_none());
    filter(&mut app, None);
    assert!(top_of(&mut app, other).is_some());

    scroll(&mut app, -9_000.0);
    app.act(|session, cx| session.open_management(Some(ManagementView::Docs), cx));
    app.act(|session, cx| session.open_management(Some(ManagementView::Home), cx));
    assert!(top_of(&mut app, "home-composer-field".to_owned()).is_some());
    assert!(composer_focused(&mut app));
}

#[gpui::test]
fn a_new_width_keeps_the_project_on_screen(cx: &mut TestAppContext) {
    let mut app = open_home(cx);
    scroll(&mut app, -9_000.0);
    let (selector, _) = shown_thread(&mut app);
    for width in [1_100.0, 1_512.0] {
        app.vcx.simulate_resize(size(px(width), px(960.0)));
        app.vcx.run_until_parked();
        assert!(top_of(&mut app, selector.clone()).is_some(), "at {width}");
    }
}

#[gpui::test]
fn projects_are_narrowed_and_the_busiest_comes_first(cx: &mut TestAppContext) {
    let mut app = open_home(cx);
    app.publish(|snapshot| {
        let missions = Arc::make_mut(&mut snapshot.missions);
        missions.clear();
        let projects = Arc::make_mut(&mut snapshot.projects);
        projects.retain(|id, _| id.as_str() < "proj-005");
        for (id, name) in [
            ("proj-000", "alpha"),
            ("proj-001", "beta"),
            ("proj-002", "empty"),
        ] {
            projects.get_mut(id).expect("a project").name = name.to_owned();
        }
        let old = projects.get_mut("proj-003").expect("a project");
        old.name = "aged".to_owned();
        old.settings = Some(v1::ProjectSettings {
            archived: true,
            ..Default::default()
        });
        projects.get_mut("proj-004").expect("a project").name = "gamma".to_owned();
        for (project, threads) in [(0, 1), (1, 3), (3, 9), (4, 2)] {
            for thread in 0..threads {
                put_thread(
                    snapshot,
                    &format!("proj-{project:03}"),
                    &format!("thread-{project}-{thread}"),
                );
            }
        }
    });
    let index = app.session.read_with(&app.vcx, |s, _| project_index(s));
    let names = |filter| -> Vec<&str> {
        listed_projects(&index, filter)
            .into_iter()
            .map(|ix| index.active[ix].project.name.as_str())
            .collect()
    };
    assert_eq!(names(None), ["beta", "alpha", "gamma"]);
    assert_eq!(names(Some("proj-004")), ["gamma"]);
    assert!(names(Some("proj-002")).is_empty());
    assert!(listed_projects(&Default::default(), None).is_empty());

    assert_eq!(live_filter(&index, Some("proj-001")), Some("proj-001"));
    assert_eq!(live_filter(&index, Some("proj-003")), None);
    assert_eq!(live_filter(&index, Some("gone")), None);
    assert_eq!(live_filter(&index, None), None);
}
