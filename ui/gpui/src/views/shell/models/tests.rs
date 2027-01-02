//! The test renderer paints no text, so each input a user can see is checked in the model.

use std::cell::Cell;
use std::sync::Arc;

use akort_client::{ConnectionState, StoreSnapshot};
use gpui::TestAppContext;

use super::header::{Favicon, HeaderContent, HeaderModel, MenuModel, ThreadHeader, ThreadPill};
use super::status::{Link, StatusModel, UsageTotals};
use super::{ArcMemo, OpenRequests};
use crate::v1;
use crate::views::shell::ShellUiState;
use crate::window_tests::scale::ScaleApp;
use akort_ui_kit::scale_counters::Region;
use akort_ui_kit::theme::AgentState;
use akort_ui_session::session::{
    AgentTarget, DesktopSession, ManagementView, PanelTab, StopTarget,
};
use akort_ui_session::test_support::scale::{Scale, coordinator_id, mission_id, thread_id};

fn open(cx: &mut TestAppContext) -> ScaleApp {
    let scale = Scale {
        visible_rows: 2,
        other_rows: 2,
        agents: 4,
        threads: 2,
        projects: 2,
    };
    ScaleApp::open(scale, cx)
}

type StoreEdit = fn(&mut StoreSnapshot);
type UiEdit = fn(&mut DesktopSession);

fn target() -> AgentTarget {
    AgentTarget {
        agent_id: coordinator_id(0),
        thread_id: thread_id(0),
        mission_id: mission_id(0),
    }
}

fn mission(snapshot: &mut StoreSnapshot) -> &mut v1::Mission {
    Arc::make_mut(&mut snapshot.missions)
        .get_mut(&mission_id(0))
        .expect("the open thread")
}

fn counts(snapshot: &mut StoreSnapshot) -> &mut v1::AgentCounts {
    mission(snapshot).counts.get_or_insert_default()
}

fn project(snapshot: &mut StoreSnapshot) -> &mut v1::Project {
    Arc::make_mut(&mut snapshot.projects)
        .get_mut("proj-000")
        .expect("the open thread's project")
}

fn host(snapshot: &mut StoreSnapshot) -> &mut v1::Environment {
    let id = snapshot.environment_id.clone();
    Arc::make_mut(&mut snapshot.environments)
        .entry(id)
        .or_default()
}

fn header(app: &ScaleApp, memo: &OpenRequests) -> HeaderModel {
    app.session
        .read_with(&app.vcx, |session, cx| HeaderModel::of(session, memo, cx))
}

fn thread(app: &ScaleApp) -> ThreadHeader {
    match header(app, &OpenRequests::default()).content {
        HeaderContent::Thread(thread) => *thread,
        HeaderContent::Page(page) => panic!("{} is open", page.title),
        HeaderContent::Settings(header) => panic!("{:?} is open", header.crumbs),
    }
}

fn status(app: &ScaleApp, memo: &UsageTotals) -> StatusModel {
    app.session
        .read_with(&app.vcx, |session, _| StatusModel::of(session, memo))
}

#[gpui::test]
fn the_header_model_follows_every_store_input(cx: &mut TestAppContext) {
    let edits: [(&str, StoreEdit); 9] = [
        ("title", |s| mission(s).title = "Renamed".to_owned()),
        ("project name", |s| project(s).name = "Renamed".to_owned()),
        ("project icon", |s| {
            let icon = v1::ProjectIcon {
                kind: Some(v1::project_icon::Kind::Emoji(Default::default())),
            };
            project(s).settings.get_or_insert_default().icon = Some(icon);
        }),
        ("another project", |s| {
            mission(s).project_id = "proj-001".to_owned();
        }),
        ("paused", |s| {
            mission(s).pause_phase = Some(v1::PausePhase::Paused as i32);
        }),
        ("running agents", |s| counts(s).running = 7),
        ("needs you", |s| counts(s).needs_you = 1),
        ("stages", |s| counts(s).done = 3),
        ("request", |s| {
            Arc::make_mut(&mut s.requests).insert("one".to_owned(), Default::default());
        }),
    ];
    let mut app = open(cx);
    let memo = OpenRequests::default();
    for (name, edit) in edits {
        let before = header(&app, &memo);
        assert!(before == header(&app, &memo), "{name}: unstable");
        app.publish(edit);
        assert!(before != header(&app, &memo), "{name}");
    }
    app.publish(|s| {
        Arc::make_mut(&mut s.missions).remove(&mission_id(0));
    });
    assert!(matches!(
        header(&app, &memo).content,
        HeaderContent::Page(page) if page.title == "Command Center" && page.exit.is_none()
    ));
}

#[gpui::test]
fn the_header_model_follows_every_ui_input(cx: &mut TestAppContext) {
    let edits: [(&str, UiEdit); 8] = [
        ("active tab", |s| s.active_tab = PanelTab::Details),
        ("inline agent", |s| {
            s.active_tab = PanelTab::Tree;
            s.inline_agent = Some(target());
        }),
        ("panel", |s| s.panel_collapsed = !s.panel_collapsed),
        ("rail", |s| s.sidebar_collapsed = !s.sidebar_collapsed),
        ("drawer", |s| s.drawer_open = !s.drawer_open),
        ("thread", |s| s.active_mission_id = mission_id(1)),
        ("page", |s| s.active_management = Some(ManagementView::Docs)),
        ("settings", |s| {
            s.active_management = None;
            s.settings_open = true;
        }),
    ];
    let mut app = open(cx);
    let memo = OpenRequests::default();
    for (name, edit) in edits {
        let before = header(&app, &memo);
        app.session.update(&mut app.vcx, |session, _| edit(session));
        assert!(before != header(&app, &memo), "{name}");
    }
}

#[gpui::test]
fn the_thread_header_says_what_it_did_before(cx: &mut TestAppContext) {
    let mut app = open(cx);
    let shown = thread(&app);
    assert_eq!(shown.title, "Thread 0000");
    assert_eq!(shown.mission_id, Some(mission_id(0)));
    assert_eq!(shown.project.expect("a project").name, "Project 000");
    assert_eq!(shown.pill, Some(ThreadPill::Running(1)));
    assert_eq!(shown.stages, Some((0, 1)));

    app.publish(|s| {
        project(s).name.clear();
        *counts(s) = v1::AgentCounts {
            queued: 2,
            ..Default::default()
        };
    });
    let shown = thread(&app);
    assert_eq!(shown.project.expect("a project").name, "000");
    assert_eq!(shown.pill, Some(ThreadPill::Other(AgentState::Queued)));
    assert_eq!(shown.stages, None);

    app.publish(|s| mission(s).pause_phase = Some(v1::PausePhase::PausePending as i32));
    assert_eq!(thread(&app).pill, Some(ThreadPill::Paused));

    app.session.update(&mut app.vcx, |session, _| {
        session.active_mission_id.clear();
        session.inline_agent = Some(target());
    });
    let shown = thread(&app);
    assert_eq!(shown.title, "No active thread");
    assert!(shown.mission_id.is_none() && shown.project.is_none() && shown.pill.is_none());
}

#[gpui::test]
fn the_status_model_follows_every_input(cx: &mut TestAppContext) {
    let edits: [(&str, StoreEdit); 7] = [
        ("host name", |s| host(s).name = "Studio".to_owned()),
        ("latency", |s| host(s).latency_ms = Some(12)),
        ("connection", |s| {
            s.connection = ConnectionState::Reconnecting { attempt: 1 };
        }),
        ("update offered", |s| {
            s.update_status = Some(Arc::new(v1::UpdateStatus {
                phase: Some(v1::UpdatePhase::Available as i32),
                ..Default::default()
            }));
        }),
        ("update staged", |s| {
            s.update_status = Some(Arc::new(v1::UpdateStatus {
                phase: Some(v1::UpdatePhase::Staged as i32),
                ..Default::default()
            }));
        }),
        ("tokens", |s| {
            let sample = v1::UsageSample {
                input_tokens: 1_500,
                cached_tokens: 500,
                ..Default::default()
            };
            Arc::make_mut(&mut s.usage_samples).insert("one".to_owned(), sample);
        }),
        ("cost", |s| {
            let sample = v1::UsageSample {
                cost_micros: Some(2_500_000),
                ..Default::default()
            };
            Arc::make_mut(&mut s.usage_samples).insert("two".to_owned(), sample);
        }),
    ];
    let ui_edits: [(&str, UiEdit); 3] = [
        ("notice", |s| s.status_notice = Some("Saved".to_owned())),
        ("dev mode", |s| s.dev_mode = !s.dev_mode),
        ("backend label", |s| {
            s.dev_mode = true;
            s.backend_label = "another backend".to_owned();
        }),
    ];
    let mut app = open(cx);
    let memo = UsageTotals::default();
    app.take_counts();
    for (connection, draws) in [
        (ConnectionState::Reconnecting { attempt: 1 }, 1),
        (ConnectionState::Reconnecting { attempt: 2 }, 0),
        (ConnectionState::Live, 1),
    ] {
        app.publish(|s| s.connection = connection);
        let drawn = app.take_counts().renders[Region::Status as usize];
        assert_eq!(drawn, draws, "{connection:?}");
    }
    for (name, edit) in edits {
        let before = status(&app, &memo);
        app.publish(edit);
        assert_ne!(before, status(&app, &memo), "{name}");
    }
    let lost = status(&app, &memo);
    assert_eq!(lost.link, Link::Lost);
    app.publish(|s| host(s).stale_since = Some(Default::default()));
    assert_eq!(lost, status(&app, &memo), "the mark");
    for (connection, link) in [
        (ConnectionState::Idle, Link::Connecting),
        (ConnectionState::Connecting, Link::Connecting),
        (ConnectionState::Live, Link::Connected),
        (ConnectionState::Closed, Link::Lost),
    ] {
        app.publish(|s| s.connection = connection);
        assert_eq!(status(&app, &memo).link, link, "{connection:?}");
    }
    let usage = status(&app, &memo).usage.expect("usage");
    assert_eq!(
        (usage.tokens.as_str(), usage.cached_pct, usage.cost.as_str()),
        ("2.0k", 25, "$2.50")
    );
    for (name, edit) in ui_edits {
        let before = status(&app, &memo);
        app.session.update(&mut app.vcx, |session, _| edit(session));
        assert_ne!(before, status(&app, &memo), "{name}");
    }
}

#[gpui::test]
fn the_menu_model_follows_the_menu_and_its_thread(cx: &mut TestAppContext) {
    let mut app = open(cx);
    let mut ui = ShellUiState::default();
    let menu = |app: &ScaleApp, ui: &ShellUiState| {
        app.session
            .read_with(&app.vcx, |session, _| MenuModel::of(session, ui))
    };
    assert_eq!(menu(&app, &ui), None);
    ui.pause_menu_open = true;
    let opened = menu(&app, &ui).expect("the menu is open");
    assert_eq!(opened.mission_id, Some(mission_id(0)));
    assert_eq!(opened.thread_id, Some(thread_id(0)));
    let target = app.session.read_with(&app.vcx, |s, cx| {
        let now = cx.background_executor().now();
        StopTarget::arm(&mission_id(0), &s.snapshot, now)
    });
    ui.stop = Some(target.expect("the thread is loaded"));
    let armed = menu(&app, &ui).expect("the menu is open");
    assert_eq!(armed.stop_title.as_deref(), Some("Thread 0000"));
    assert!(armed != opened);
    app.publish(|s| mission(s).pause_phase = Some(v1::PausePhase::Paused as i32));
    assert!(menu(&app, &ui).expect("the menu is open").paused);
}

#[test]
fn a_favicon_is_due_again_only_after_the_cache_moved() {
    let due = |cache_revision| Favicon::Due { cache_revision };
    assert!(Favicon::NoImage == Favicon::NoImage);
    assert!(due(1) == due(1));
    assert!(due(1) != due(2));
    assert!(Favicon::NoImage != due(1));
}

#[test]
fn a_memo_computes_once_per_list() {
    let runs = Cell::new(0);
    let memo = ArcMemo::default();
    let len = |list: &Arc<Vec<u8>>| {
        memo.get(list, |list| {
            runs.set(runs.get() + 1);
            list.len()
        })
    };
    let (one, equal) = (Arc::new(vec![1]), Arc::new(vec![1]));
    assert_eq!((len(&one), len(&one)), (1, 1));
    assert_eq!(runs.get(), 1);
    assert_eq!((len(&equal), len(&one)), (1, 1));
    assert_eq!(runs.get(), 3);
}
