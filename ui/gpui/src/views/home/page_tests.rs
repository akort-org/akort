//! What the page tells the session about its cards, its project filter, and Stop's first click.

use std::sync::Arc;

use gpui::{
    ClickEvent, Modifiers, Pixels, ScrollDelta, ScrollEvent, TestAppContext, VisualTestContext,
    point, px,
};

use super::{page_state, work};
use crate::v1;
use crate::window_tests::scale::ScaleApp;
use akort_client::StoreSnapshot;
use akort_client::shadow::atlas::MISSION_LIVE;
use akort_ui_session::command_center::Action;
use akort_ui_session::session::{CommandCenterView, ManagementView, STOP_WAITS};
use akort_ui_session::test_support::scale::{Scale, mission_id};
use akort_ui_session::test_support::{shadow_session, wait_until};

fn open_home(cx: &mut TestAppContext) -> ScaleApp {
    let scale = Scale {
        visible_rows: 20,
        other_rows: 200,
        agents: 200,
        threads: 200,
        projects: 20,
    };
    let mut app = ScaleApp::open(scale, cx);
    app.act(|session, cx| session.open_management(Some(ManagementView::Home), cx));
    app
}

fn scroll(app: &mut ScaleApp, by: f32) {
    app.vcx.simulate_event(ScrollEvent {
        position: point(px(900.0), px(500.0)),
        delta: ScrollDelta::Pixels(point(px(0.0), px(by))),
        ..Default::default()
    });
    app.vcx.run_until_parked();
}

fn is_drawn(app: &mut ScaleApp, selector: &'static str) -> bool {
    app.vcx.debug_bounds(selector).is_some()
}

fn banner_prompt(id: &str) -> v1::OwnerRequest {
    v1::OwnerRequest {
        r#ref: Some(v1::Ref {
            id: id.to_owned(),
            kind: "requests".to_owned(),
            ..Default::default()
        }),
        body: Some(v1::owner_request::Body::ActionPrompt(
            v1::ActionPromptBody {
                title: "Sign in again".to_owned(),
                surface: Some(v1::PromptSurface::Banner as i32),
                ..Default::default()
            },
        )),
        ..Default::default()
    }
}

#[gpui::test]
fn a_banner_returns_when_its_card_is_scrolled_away(cx: &mut TestAppContext) {
    let mut app = open_home(cx);
    // In an inactive window no card counts as seen, which would end the banner for good.
    app.vcx.deactivate_window();
    app.publish(|snapshot| {
        let requests = Arc::make_mut(&mut snapshot.requests);
        requests.insert("prompt".to_owned(), banner_prompt("prompt"));
    });
    let has_banner = |app: &ScaleApp| {
        app.session
            .read_with(&app.vcx, |s, _| s.shown_prompt_banner().is_some())
    };
    assert!(!has_banner(&app), "its card is on the page");
    scroll(&mut app, -9_000.0);
    assert!(has_banner(&app), "no card is built any more");
    scroll(&mut app, 1_000_000.0);
    assert!(!has_banner(&app));

    app.act(|session, cx| session.open_management(Some(ManagementView::Docs), cx));
    app.session
        .read_with(&app.vcx, |s, _| assert_eq!(s.drawn_requests(), None));
}

#[gpui::test]
fn the_first_click_on_stop_ends_with_time_and_with_any_key(cx: &mut TestAppContext) {
    let mut app = open_home(cx);
    app.act(|session, cx| session.open_command_center(CommandCenterView::Ongoing, cx));
    let id = app.session.entity_id();
    let thread = mission_id(0);
    let is_armed = |app: &mut ScaleApp| {
        let thread = mission_id(0);
        app.vcx
            .update(|_, cx| page_state(id, cx).arming.is_stop_shown(&thread))
    };
    let arm = |app: &mut ScaleApp| {
        let stop = app
            .session
            .update(&mut app.vcx, |_, cx| work::action_callback(cx));
        let action = Action::Stop(thread.clone());
        app.vcx
            .update(|window, cx| stop(action, &ClickEvent::default(), window, cx));
        assert!(is_armed(app));
    };

    arm(&mut app);
    app.vcx.executor().advance_clock(STOP_WAITS / 2);
    assert!(is_armed(&mut app));
    app.vcx.executor().advance_clock(STOP_WAITS);
    app.vcx.run_until_parked();
    assert!(!is_armed(&mut app), "the work may be another by now");

    arm(&mut app);
    app.vcx.simulate_keystrokes("j");
    assert!(!is_armed(&mut app));

    arm(&mut app);
    app.vcx.simulate_modifiers_change(Modifiers::shift());
    app.vcx.simulate_modifiers_change(Modifiers::none());
    assert!(!is_armed(&mut app), "a modifier alone is a key too");
}

#[gpui::test]
fn stop_is_sent_once_also_when_the_thread_changed_between_the_clicks(cx: &mut TestAppContext) {
    let (rt, store, session) = shadow_session(cx);
    wait_until(cx, &rt, &session, |s| {
        s.snapshot.missions.contains_key(MISSION_LIVE)
    });
    let vcx = cx.add_empty_window();
    let id = session.entity_id();
    let click = |vcx: &mut VisualTestContext| {
        let action = Action::Stop(MISSION_LIVE.to_owned());
        let run = session.update(vcx, |_, cx| work::action_callback(cx));
        vcx.update(|window, cx| {
            page_state(id, cx).arming.press();
            run(action, &ClickEvent::default(), window, cx);
            page_state(id, cx).arming.release();
        });
    };
    let stops = || {
        let snapshot = store.snapshot();
        let sent = snapshot.pending.values();
        sent.filter(|command| {
            command.method.contains("stop_all") || command.method.contains("StopAll")
        })
        .count()
    };
    let revision = |s: &StoreSnapshot| {
        let mission = s.missions[MISSION_LIVE].r#ref.as_ref();
        mission.map(|r| r.revision)
    };

    click(vcx);
    assert_eq!(stops(), 0, "the first click only arms");
    let shown = revision(&store.snapshot());
    rt.block_on(store.pause_tree(MISSION_LIVE)).expect("pauses");
    wait_until(vcx, &rt, &session, |s| revision(&s.snapshot) != shown);
    click(vcx);
    assert_eq!(stops(), 1, "whether it still may is for the host to say");
    click(vcx);
    assert_eq!(stops(), 1, "Stop was back at its first step");
}

#[gpui::test]
fn the_filter_can_be_left_when_its_project_is_the_last_one(cx: &mut TestAppContext) {
    let mut app = open_home(cx);
    app.act(|session, cx| {
        session.center.project = Some("proj-001".to_owned());
        cx.notify();
    });
    app.publish(|snapshot| {
        Arc::make_mut(&mut snapshot.projects).retain(|id, _| id == "proj-001");
    });
    assert!(is_drawn(&mut app, "home-filter-all"));

    app.publish(|snapshot| {
        let projects = Arc::make_mut(&mut snapshot.projects);
        projects.get_mut("proj-001").expect("a project").settings = Some(v1::ProjectSettings {
            archived: true,
            ..Default::default()
        });
    });
    app.session.read_with(&app.vcx, |s, _| {
        assert_eq!(s.center.project, None);
        let notices = s
            .toasts
            .iter()
            .filter(|t| t.title == "Showing all projects");
        assert_eq!(notices.count(), 1);
    });
}

#[gpui::test]
fn the_composers_chip_moves_the_filter_along(cx: &mut TestAppContext) {
    let mut app = open_home(cx);
    app.act(|session, cx| {
        session.center.project = Some("proj-001".to_owned());
        cx.notify();
    });
    let chip = app
        .vcx
        .debug_bounds("home-composer-project")
        .expect("a chip");
    app.vcx.simulate_click(chip.center(), Modifiers::none());
    app.vcx.run_until_parked();
    let filter = app
        .session
        .read_with(&app.vcx, |s, _| s.center.project.clone());
    assert!(
        filter.is_some() && filter.as_deref() != Some("proj-001"),
        "{filter:?}"
    );
    let target = app
        .session
        .update(&mut app.vcx, |s, cx| super::composer_project_id(s, cx));
    assert_eq!(target, filter);
}

#[gpui::test]
fn the_pills_take_their_own_height_above_a_list(cx: &mut TestAppContext) {
    let mut app = open_home(cx);
    app.act(|session, cx| session.open_command_center(CommandCenterView::Recent, cx));
    let last = app
        .vcx
        .debug_bounds("home-filter-proj-019")
        .expect("the last pill");
    let list = app.vcx.debug_bounds("home-recent").expect("the list");
    let gap: Pixels = list.top() - last.bottom();
    assert!(gap >= px(0.0) && gap <= px(17.0), "{gap:?}");
}

#[gpui::test]
fn ongoing_page_shows_memory_line_above_empty_state_and_follows_filter(cx: &mut TestAppContext) {
    let mut app = open_home(cx);
    app.publish(|snapshot| {
        Arc::make_mut(&mut snapshot.missions).clear();
        snapshot.update_status = None;
        let projects = Arc::make_mut(&mut snapshot.projects);
        projects
            .get_mut("proj-001")
            .expect("proj-001")
            .settings
            .get_or_insert_default()
            .memory_max_mib = 26 * 1024;
    });
    app.act(|session, cx| {
        session.open_command_center(CommandCenterView::Ongoing, cx);
        session.set_resource_usage_for_test(
            Some(v1::GetResourceUsageResponse {
                unavailable_reason: None,
                pool_bytes: 54 << 30,
                shared_max_bytes: 28 << 30,
                rows: vec![v1::ProjectMemory {
                    project_id: "proj-001".to_owned(),
                    used_bytes: 19 << 30,
                    max_bytes: Some(26 << 30),
                    high_bytes: None,
                    state: Some(v1::LimitState::Applied as i32),
                    detail: String::new(),
                }],
                shared_error: None,
            }),
            None,
            cx,
        );
    });

    app.session
        .read_with(&app.vcx, |s, _| assert!(s.resource_usage_visible()));
    let memory = app
        .vcx
        .debug_bounds("cc-ongoing-memory")
        .expect("memory line");
    let empty = app
        .vcx
        .debug_bounds("home-ongoing-empty")
        .expect("empty state");
    assert!(memory.bottom() <= empty.top());

    app.act(|session, cx| {
        session.center.project = Some("proj-001".to_owned());
        cx.notify();
    });
    assert!(is_drawn(&mut app, "cc-ongoing-memory"));

    app.act(|session, cx| {
        session.center.project = Some("proj-002".to_owned());
        cx.notify();
    });
    assert!(!is_drawn(&mut app, "cc-ongoing-memory"));

    app.act(|session, cx| session.open_command_center(CommandCenterView::Overview, cx));
    app.session
        .read_with(&app.vcx, |s, _| assert!(!s.resource_usage_visible()));
}
