//! What makes the sidebar draw again, what it builds, and where it stays scrolled.

use std::time::Duration;

use gpui::{
    Bounds, Context, Entity, Modifiers, Pixels, ScrollDelta, ScrollEvent, TestAppContext, point,
};

use super::*;
use crate::views::shell::ShellUiState;
use crate::views::shell::models::rail::{RailModel, RailState};
use crate::views::sidebar::RailContent;
use akort_ui_kit::scale_counters::{Counts, Surface};
use akort_ui_session::favicon_cache::{FaviconCache, favicon_cache_key};
use akort_ui_session::session::{CommandCenterView, DesktopSession, ManagementView, PanelTab};
use akort_ui_session::test_support::scale::{mission_id, put_row};

const RAIL: usize = Part::Rail as usize;
/// Rows of 33 px in a 960 px window, plus 200 px of overdraw on either side.
const VISIBLE_AND_OVERDRAW: usize = 40;

fn open_projects(projects: usize, threads: usize, cx: &mut TestAppContext) -> ScaleApp {
    let scale = Scale {
        visible_rows: 20,
        other_rows: threads,
        agents: threads,
        threads,
        projects,
    };
    ScaleApp::open(scale, cx)
}

fn shell_ui(app: &ScaleApp) -> Entity<ShellUiState> {
    app.root
        .read_with(&app.vcx, |root, _| root.shell_ui.clone())
}

fn change_shell(app: &mut ScaleApp, change: impl FnOnce(&mut ShellUiState)) {
    shell_ui(app).update(&mut app.vcx, |ui, cx| {
        change(ui);
        cx.notify();
    });
    app.vcx.run_until_parked();
}

fn collapse_all(app: &mut ScaleApp) {
    let projects = app.scale.projects;
    change_shell(app, |ui| {
        ui.collapsed_projects = (0..projects).map(|ix| format!("proj-{ix:03}")).collect();
    });
}

fn sidebar(counts: &Counts) -> (usize, usize) {
    let rows = counts.rows(Surface::Sidebar);
    (rows.built, rows.visited)
}

fn bounds(app: &mut ScaleApp, id: String) -> Option<Bounds<Pixels>> {
    app.vcx.debug_bounds(Box::leak(id.into_boxed_str()))
}

fn scroll(app: &mut ScaleApp, by: f32) {
    app.vcx.simulate_event(ScrollEvent {
        position: point(px(100.0), px(500.0)),
        delta: ScrollDelta::Pixels(point(px(0.0), px(by))),
        modifiers: Modifiers::default(),
        ..Default::default()
    });
    app.vcx.run_until_parked();
}

fn edit_mission(app: &mut ScaleApp, edit: impl FnOnce(&mut v1::Mission)) {
    app.publish(|snapshot| {
        let missions = Arc::make_mut(&mut snapshot.missions);
        edit(missions.get_mut(&mission_id(1)).expect("the thread exists"));
    });
}

fn edit_project(app: &mut ScaleApp, edit: impl FnOnce(&mut v1::Project)) {
    app.publish(|snapshot| {
        let projects = Arc::make_mut(&mut snapshot.projects);
        edit(projects.get_mut("proj-001").expect("the project exists"));
    });
}

fn act(app: &mut ScaleApp, action: impl FnOnce(&mut DesktopSession)) {
    app.act(|session, cx| {
        action(session);
        cx.notify();
    });
}

#[gpui::test]
fn every_input_changes_the_model(cx: &mut TestAppContext) {
    type Change = fn(&mut ScaleApp);
    let changes: [(&str, Change); 22] = [
        ("project rename", |app| {
            edit_project(app, |p| p.name = "Renamed".to_owned());
        }),
        ("project icon", |app| {
            edit_project(app, |p| {
                p.settings.get_or_insert_default().favicon_path = "icon.svg".to_owned();
            });
        }),
        ("project archived", |app| {
            edit_project(app, |p| p.settings.get_or_insert_default().archived = true);
        }),
        ("thread title", |app| {
            edit_mission(app, |m| m.title = "Another title".to_owned());
        }),
        ("thread counts", |app| {
            edit_mission(app, |m| m.counts.as_mut().unwrap().needs_you = 1);
        }),
        ("thread host", |app| {
            edit_mission(app, |m| {
                m.r#ref.as_mut().unwrap().environment_id = "env-other".to_owned();
            });
        }),
        ("thread archived", |app| {
            edit_mission(app, |m| m.archived = true)
        }),
        ("host name", |app| {
            app.publish(|snapshot| {
                let host = v1::Environment {
                    name: "Build box".to_owned(),
                    ..Default::default()
                };
                Arc::make_mut(&mut snapshot.environments).insert("env-remote".to_owned(), host);
            });
        }),
        ("host route", |app| {
            app.publish(|snapshot| {
                let route = v1::ConnectionRoute {
                    environment_id: "env-remote".to_owned(),
                    kind: Some(v1::ConnectionRouteKind::Ssh as i32),
                    preferred: true,
                    ..Default::default()
                };
                Arc::make_mut(&mut snapshot.connection_routes).insert("route".to_owned(), route);
            });
        }),
        ("requests badge", |app| {
            app.publish(|snapshot| add_request(snapshot, "request-1"));
        }),
        ("scheduled task", |app| {
            app.publish(|snapshot| {
                let task = v1::ScheduledTask {
                    enabled: true,
                    ..Default::default()
                };
                Arc::make_mut(&mut snapshot.scheduled_tasks).insert("task".to_owned(), task);
            });
        }),
        ("truncated list", |app| {
            app.publish(|snapshot| {
                Arc::make_mut(&mut snapshot.truncated_lists).insert("missions".to_owned(), 5_000);
            });
        }),
        ("active thread", |app| {
            app.act(|session, cx| session.select_mission(mission_id(1), cx));
        }),
        ("page", |app| {
            app.act(|s, cx| s.open_management(Some(ManagementView::Docs), cx));
        }),
        ("needs you page", |app| {
            app.act(|s, cx| s.open_command_center(CommandCenterView::NeedsYou, cx));
        }),
        ("settings", |app| act(app, |s| s.settings_open = true)),
        ("import", |app| act(app, |s| s.import_modal_open = true)),
        ("account", |app| act(app, |s| s.account_popover_open = true)),
        ("folded", |app| act(app, |s| s.sidebar_collapsed = true)),
        ("filter", |app| {
            change_shell(app, |ui| ui.filter_active_missions = true);
        }),
        ("collapse", |app| {
            change_shell(app, |ui| ui.toggle_project("proj-001"));
        }),
        ("invalidated icon", |app| {
            app.vcx.update(|_, cx| {
                cx.default_global::<FaviconCache>().invalidate("proj-001");
            });
        }),
    ];
    for (name, change) in changes {
        let mut app = open(cx);
        app.publish(|snapshot| {
            let missions = Arc::make_mut(&mut snapshot.missions);
            let remote = missions.get_mut(&mission_id(2)).expect("the thread exists");
            remote.r#ref.as_mut().unwrap().environment_id = "env-remote".to_owned();
        });
        let state = RailState::new(Some(shell_ui(&app)), false);
        let model = |app: &mut ScaleApp| -> RailModel {
            let session = app.session.clone();
            app.vcx.update(|_, cx| state.model(session.read(cx), cx))
        };
        let before = model(&mut app);
        assert!(before == model(&mut app), "unchanged, before: {name}");
        change(&mut app);
        assert!(before != model(&mut app), "{name}");
        app.vcx.update(|window, _| window.remove_window());
    }
}

#[gpui::test]
fn the_needs_you_row_marks_its_page_and_not_a_threads_tab(cx: &mut TestAppContext) {
    let mut app = open(cx);
    let state = RailState::new(Some(shell_ui(&app)), false);
    let mut marked = |change: fn(&mut DesktopSession, &mut Context<DesktopSession>)| {
        app.act(change);
        let session = app.session.clone();
        let model = app.vcx.update(|_, cx| state.model(session.read(cx), cx));
        (model.home_active, model.needs_you_active)
    };
    assert_eq!(
        marked(|s, cx| s.set_tab(PanelTab::NeedsYou, cx)),
        (false, false)
    );
    let overview = marked(|s, cx| s.open_command_center(CommandCenterView::Overview, cx));
    assert_eq!(overview, (true, false));
    let needs_you = marked(|s, cx| s.open_command_center(CommandCenterView::NeedsYou, cx));
    assert_eq!(needs_you, (false, true));
}

#[gpui::test]
fn the_archive_toggle_changes_the_model(cx: &mut TestAppContext) {
    let mut app = open(cx);
    edit_project(&mut app, |p| {
        p.settings.get_or_insert_default().archived = true;
    });
    let state = RailState::new(Some(shell_ui(&app)), false);
    let rows = |app: &mut ScaleApp| {
        let session = app.session.clone();
        let model = app.vcx.update(|_, cx| state.model(session.read(cx), cx));
        match &*model.projects.content.0 {
            RailContent::Rows(rows) => rows.len(),
            RailContent::Tiles(_) => 0,
        }
    };
    let closed = rows(&mut app);
    change_shell(&mut app, ShellUiState::toggle_archived_projects);
    assert!(rows(&mut app) > closed);
    assert_fresh(&mut app, "archive opened");
}

#[gpui::test]
fn work_elsewhere_leaves_the_rail_alone(cx: &mut TestAppContext) {
    let mut app = open(cx);
    act(&mut app, |s| s.composer_draft.push('a'));
    app.publish(|snapshot| put_row(snapshot, 0, 19, "A longer answer".to_owned()));
    app.publish(|snapshot| put_row(snapshot, 1, 0, "In the background".to_owned()));
    app.publish(|snapshot| set_agent_state(snapshot, "worker-0000", v1::AgentState::NeedsYou));
    let card = bounds(&mut app, "tree-card-coordinator-0000".to_owned()).expect("the tree's root");
    app.vcx
        .simulate_mouse_move(card.center(), None, Modifiers::default());
    app.vcx.executor().advance_clock(Duration::from_secs(1));
    let counts = app.take_counts();
    assert_eq!(counts.renders[RAIL], 0);
    assert_eq!(sidebar(&counts), (0, 0));
}

#[gpui::test]
fn only_rows_near_the_viewport_are_built(cx: &mut TestAppContext) {
    let mut app = open_projects(100, 1_000, cx);
    let (built, visited) = sidebar(&app.take_counts());
    println!("first frame: {built} built / {visited} visited");
    assert!((1..=VISIBLE_AND_OVERDRAW).contains(&built), "{built}");

    scroll(&mut app, -10_000.0);
    let (built, visited) = sidebar(&app.take_counts());
    println!("scrolled: {built} built / {visited} visited");
    assert!((1..=VISIBLE_AND_OVERDRAW).contains(&built), "{built}");
    assert_eq!(visited, 0, "scrolling reads no thread");

    act(&mut app, |s| s.sidebar_collapsed = true);
    let (built, visited) = sidebar(&app.take_counts());
    println!("folded: {built} built / {visited} visited");
    assert!((1..=VISIBLE_AND_OVERDRAW).contains(&built), "{built}");
    assert_eq!(visited, 0, "folding reuses the grouping");
}

#[gpui::test]
fn collapsed_projects_cost_only_their_header(cx: &mut TestAppContext) {
    let mut app = open_projects(100, 1_000, cx);
    app.take_counts();
    collapse_all(&mut app);
    let (built, visited) = sidebar(&app.take_counts());
    assert!((1..=VISIBLE_AND_OVERDRAW).contains(&built), "{built}");
    assert_eq!(visited, 0, "collapsing reads no thread");

    app.publish(|_| {});
    act(&mut app, |_| {});
    assert_eq!(sidebar(&app.take_counts()), (0, 0));

    app.act(|session, cx| session.select_mission(mission_id(7), cx));
    assert_eq!(sidebar(&app.take_counts()).1, 0, "a switch reads no thread");
}

#[gpui::test]
fn the_list_stays_where_the_reader_left_it(cx: &mut TestAppContext) {
    let mut app = open_projects(100, 200, cx);
    scroll(&mut app, -1_500.0);
    let shown = (0..100)
        .map(|ix| format!("rail-project-proj-{ix:03}"))
        .find(|id| bounds(&mut app, id.clone()).is_some_and(|b| b.top() > px(500.0)))
        .expect("a project is in view");
    let before = bounds(&mut app, shown.clone());

    app.publish(|snapshot| {
        let project = v1::Project {
            r#ref: Some(v1::Ref {
                id: "proj-new".to_owned(),
                ..Default::default()
            }),
            name: "A new first project".to_owned(),
            ..Default::default()
        };
        Arc::make_mut(&mut snapshot.projects).insert("proj-new".to_owned(), project);
    });
    assert_eq!(
        bounds(&mut app, shown.clone()),
        before,
        "a project was added above"
    );

    change_shell(&mut app, |ui| ui.toggle_project("proj-000"));
    assert_eq!(
        bounds(&mut app, shown.clone()),
        before,
        "a project above was collapsed"
    );

    app.act(|session, cx| session.select_mission(mission_id(1), cx));
    assert_eq!(
        bounds(&mut app, shown.clone()),
        before,
        "a thread above was opened"
    );
    app.act(|session, cx| session.select_mission(mission_id(199), cx));
    assert_eq!(bounds(&mut app, shown), before, "a thread below was opened");
    assert_fresh(&mut app, "scrolled sidebar");
}

/// Lets the runtime finish the icon loads that are in flight.
fn load_icons(app: &mut ScaleApp) {
    let rt = app.session.read_with(&app.vcx, |s, _| Arc::clone(&s.rt));
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    for pass in 0u32.. {
        app.vcx.run_until_parked();
        let loading = app.vcx.read(|cx| {
            cx.try_global::<FaviconCache>()
                .map_or(0, |c| c.in_flight_len())
        });
        if loading == 0 {
            return;
        }
        assert!(std::time::Instant::now() < deadline, "icons did not settle");
        rt.block_on(async {
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            if pass >= 16 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });
    }
}

fn has_answer(app: &mut ScaleApp, project: usize) -> bool {
    let id = format!("proj-{project:03}");
    app.vcx.read(|cx| {
        let cache = cx.global::<FaviconCache>();
        cache.state(&id, &favicon_cache_key(0, "")).is_some()
    })
}

fn projects_in_view(app: &mut ScaleApp) -> Vec<usize> {
    (0..app.scale.projects)
        .filter(|ix| bounds(app, format!("rail-project-proj-{ix:03}")).is_some())
        .collect()
}

#[gpui::test]
fn an_icon_that_never_loads_does_not_repaint_the_rail(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.publish(|snapshot| put_row(snapshot, 0, 19, "While loading".to_owned()));
    assert_eq!(app.take_counts().renders[RAIL], 0, "loading");

    load_icons(&mut app);
    assert!(app.take_counts().renders[RAIL] > 0, "an answer arrived");
    for text in ["One", "Two"] {
        app.publish(|snapshot| put_row(snapshot, 0, 19, text.to_owned()));
        act(&mut app, |s| s.composer_draft.push('a'));
        assert_eq!(app.take_counts().renders[RAIL], 0, "failed");
    }
}

#[gpui::test]
fn the_palette_neither_starves_nor_takes_the_icons_of_the_rail(cx: &mut TestAppContext) {
    let mut app = open_projects(200, 2, cx);
    load_icons(&mut app);
    let in_rail = projects_in_view(&mut app);
    assert!(!in_rail.is_empty());
    app.take_counts();

    // More projects than the cache holds, each looked at once while the rail does not redraw its rows.
    for project in 40..200 {
        act(&mut app, |s| {
            s.command_palette_open = true;
            s.command_palette_query = format!("Project {project:03}");
        });
        load_icons(&mut app);
        assert!(has_answer(&mut app, project), "palette: {project}");
        for shown in &in_rail {
            assert!(has_answer(&mut app, *shown), "rail: {shown} at {project}");
        }
    }
    act(&mut app, |s| s.command_palette_open = false);
    scroll(&mut app, -100_000.0);
    load_icons(&mut app);
    let now_in_rail = projects_in_view(&mut app);
    assert_ne!(now_in_rail, in_rail);
    for project in now_in_rail {
        assert!(has_answer(&mut app, project), "after scrolling: {project}");
    }
}
