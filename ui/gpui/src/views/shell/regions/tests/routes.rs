//! One input of every region, changed through each route a change can take.

use gpui::{TestAppContext, WindowId};

use super::*;
use crate::window_tests::scale::once;
use akort_ui_chat::agent_chat::overlays::open_lightbox_for_window;
use akort_ui_kit::scale_counters::Region;
use akort_ui_session::session::{Failure, ManagementView, PanelTab, SettingsPage};
use akort_ui_session::test_support::scale::{coordinator_id, put_row, thread_id};

const PAGE_PARTS: [Part; 6] = [
    Part::Rail,
    Part::Header,
    Part::Chat,
    Part::Panel,
    Part::Status,
    Part::Overlays,
];

/// A journal row, which only the Command Center lists.
fn add_failed_agent(snapshot: &mut StoreSnapshot) {
    let id = format!("{:020}-{:032x}", 7, 7);
    let row = v1::ActivityEvent {
        r#ref: Some(v1::Ref {
            id: id.clone(),
            kind: "activity".to_owned(),
            ..Default::default()
        }),
        kind: Some(v1::ActivityKind::AgentFailed as i32),
        severity: Some(v1::ActivitySeverity::Error as i32),
        count: 1,
        ..Default::default()
    };
    Arc::make_mut(&mut snapshot.activity).rows.insert(id, row);
}

/// Changes one store input that `part` shows.
fn change_store(part: Part, snapshot: &mut StoreSnapshot) {
    match part {
        Part::Rail | Part::Drawer | Part::Header => add_request(snapshot, "request-1"),
        Part::Chat => add_queue_item(snapshot, "queue-1", thread_id(0)),
        Part::Panel => set_agent_state(snapshot, "worker-0000", v1::AgentState::NeedsYou),
        Part::Status => offer_update(snapshot),
        Part::Center => add_failed_agent(snapshot),
        Part::Overlays => add_recovery(snapshot, "recovery-1"),
    }
}

/// Changes UI state that `part` shows; the lightbox of Chat and Overlays lives in a gpui global.
fn change_ui(part: Part, app: &mut ScaleApp) {
    let window_id: WindowId = app.window_id();
    app.act(|session, cx| {
        match part {
            Part::Rail | Part::Drawer => session.import_modal_open = !session.import_modal_open,
            Part::Header => session.active_tab = PanelTab::Details,
            Part::Chat => open_lightbox_for_window(Some(window_id), shot(), cx),
            Part::Panel => session.active_tab = PanelTab::Grid,
            Part::Status => session.dev_mode = !session.dev_mode,
            Part::Center => session.report_failure(Failure::action("Pause failed", None), cx),
            Part::Overlays => open_lightbox_for_window(None, shot(), cx),
        }
        cx.notify();
    });
}

#[gpui::test]
fn an_idle_window_equals_a_full_redraw(cx: &mut TestAppContext) {
    let mut app = open(cx);
    assert_fresh(&mut app, "nothing");
}

#[gpui::test]
fn every_region_shows_a_store_change(cx: &mut TestAppContext) {
    for part in PAGE_PARTS {
        let mut app = open(cx);
        assert_shows(&mut app, part, "store", |app| {
            app.publish(|snapshot| change_store(part, snapshot));
        });
    }
}

#[gpui::test]
fn every_region_shows_ui_state_after_a_notify(cx: &mut TestAppContext) {
    for part in PAGE_PARTS {
        let mut app = open(cx);
        // A lightbox covers the window, whichever region draws it.
        let area = if part == Part::Chat {
            Part::Overlays
        } else {
            part
        };
        assert_shows(&mut app, area, "notify", |app| change_ui(part, app));
    }
}

#[gpui::test]
fn a_filter_kept_in_a_global_repaints_the_panel(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.publish(|snapshot| add_request(snapshot, "request-1"));
    app.act(|session, cx| session.set_tab(PanelTab::NeedsYou, cx));
    let filter = app
        .vcx
        .debug_bounds("inbox-filter-Blocking")
        .expect("the inbox has a filter");
    assert_shows(&mut app, Part::Panel, "inbox filter", |app| {
        app.vcx.simulate_click(filter.center(), Default::default());
    });
}

#[gpui::test]
fn shell_ui_repaints_its_two_readers(cx: &mut TestAppContext) {
    let mut app = open(cx);
    let shell_ui = app
        .root
        .read_with(&app.vcx, |root, _| root.shell_ui.clone());
    assert_shows(&mut app, Part::Rail, "collapsed project", |app| {
        shell_ui.update(&mut app.vcx, |ui, cx| {
            ui.toggle_project("proj-000");
            cx.notify();
        });
        app.vcx.run_until_parked();
        let readers = once(&[Region::Rail, Region::Overlays]);
        assert_eq!(app.take_counts().renders, readers);
    });

    assert_eq!(app.vcx.debug_bounds("thread-menu"), None);
    assert_shows(&mut app, Part::Overlays, "thread menu", |app| {
        shell_ui.update(&mut app.vcx, |ui, cx| {
            ui.pause_menu_open = true;
            cx.notify();
        });
    });
    assert!(app.vcx.debug_bounds("thread-menu").is_some());
    app.take_counts();
    app.publish(|snapshot| add_request(snapshot, "request-1"));
    assert_eq!(
        app.take_counts().renders[Region::Overlays as usize],
        1,
        "the menu shows the store"
    );
}

#[gpui::test]
fn coordinator_ui_repaints_the_chat(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.publish(|snapshot| add_queue_item(snapshot, "queue-1", thread_id(0)));
    let coordinator_ui = app.root.read_with(&app.vcx, |root, cx| {
        let body = &root.regions.chat.read(cx).body;
        body.coordinator_ui.clone().expect("the chat has UI state")
    });
    assert_shows(&mut app, Part::Chat, "queue editor", |app| {
        coordinator_ui.update(&mut app.vcx, |ui, cx| {
            ui.queue_editor_open = true;
            cx.notify();
        });
    });
}

/// gpui merges the notifies of one update, so neither signal may stand for the other.
#[gpui::test]
fn both_signals_in_one_update_reach_every_region(cx: &mut TestAppContext) {
    for store_first in [true, false] {
        let mut app = open(cx);
        let before = picture(&mut app);
        app.act(|session, cx| {
            let mut next = (*session.snapshot).clone();
            next.revision += 1;
            for part in PAGE_PARTS {
                change_store(part, &mut next);
            }
            if store_first {
                session.publish_for_test(Arc::new(next), cx);
                session.set_dev_mode(true, cx);
            } else {
                session.set_dev_mode(true, cx);
                session.publish_for_test(Arc::new(next), cx);
            }
        });
        let after = picture(&mut app);
        for part in PAGE_PARTS {
            assert_ne!(
                painted_in(&mut app, part, &before),
                painted_in(&mut app, part, &after),
                "{part:?}, store first: {store_first}"
            );
        }
        assert_fresh(&mut app, "both signals");
    }
}

#[gpui::test]
fn every_region_follows_a_resize(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.publish(|snapshot| {
        for part in PAGE_PARTS {
            change_store(part, snapshot);
        }
    });
    let sizes = [(1200.0, 700.0), (1900.0, 1000.0), (900.0, 1400.0)];
    for (ix, (width, height)) in sizes.into_iter().enumerate() {
        app.take_counts();
        resize(&mut app, width, height);
        let renders = app.take_counts().renders;
        // The rail gives way to a drawer in portrait.
        for region in [
            Region::Header,
            Region::Chat,
            Region::Panel,
            Region::Status,
            Region::Overlays,
        ] {
            assert!(renders[region as usize] > 0, "{region:?}: {renders:?}");
        }
        assert_eq!(renders[Region::Center as usize], 0, "a closed drawer");
        assert_fresh(&mut app, "resize");
        app.publish(|snapshot| add_request(snapshot, &format!("request-{}", ix + 2)));
        assert_fresh(&mut app, "store change after a resize");
    }
}

#[gpui::test]
fn the_portrait_drawer_shows_a_store_change(cx: &mut TestAppContext) {
    let mut app = open(cx);
    resize(&mut app, 900.0, 1400.0);
    app.act(|session, cx| session.set_drawer_open(true, cx));
    assert!(app.vcx.debug_bounds("rail-needs-you").is_some());
    assert_shows(&mut app, Part::Drawer, "request in the drawer", |app| {
        app.publish(|snapshot| add_request(snapshot, "request-1"));
    });
}

#[gpui::test]
fn the_command_center_drawer_shows_store_and_ui_changes(cx: &mut TestAppContext) {
    for from_store in [true, false] {
        let mut app = open(cx);
        // Its entrance follows the clock, so two pictures of it differ.
        app.vcx.update(|_, cx| cx.set_reduce_motion(true));
        app.act(|session, cx| session.toggle_command_center(cx));
        assert_shows(&mut app, Part::Center, "drawer", |app| {
            if from_store {
                app.publish(|snapshot| change_store(Part::Center, snapshot));
            } else {
                change_ui(Part::Center, app);
            }
        });
    }
}

/// Pages whose key leaves the transcript out must not show any of it.
#[gpui::test]
fn no_page_shows_an_old_transcript(cx: &mut TestAppContext) {
    let mut app = open(cx);
    let mut ordinal = app.scale.visible_rows;
    let mut stream = |app: &mut ScaleApp, page: &str| {
        for thread in 0..2 {
            for text in ["One more row", "A longer row\n\n- a\n- b"] {
                app.publish(|snapshot| put_row(snapshot, thread, ordinal, text.to_owned()));
                assert_fresh(app, page);
            }
        }
        ordinal += 1;
    };
    for tab in PanelTab::ALL {
        app.act(|session, cx| session.set_tab(tab, cx));
        stream(&mut app, tab.label());
    }
    app.act(|session, cx| {
        assert!(session.open_agent_inline_by_id(&coordinator_id(0), cx));
    });
    stream(&mut app, "inline chat");
    for view in [
        ManagementView::Home,
        ManagementView::Docs,
        ManagementView::Schedules,
        ManagementView::Usage,
    ] {
        app.act(|session, cx| session.open_management(Some(view), cx));
        stream(&mut app, &format!("{view:?}"));
    }
    app.act(|session, cx| {
        session.open_management(None, cx);
        session.open_settings(SettingsPage::App, cx);
    });
    stream(&mut app, "settings");
}
