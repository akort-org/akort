//! What each signal costs, and store changes that reach past the snapshot.

use std::time::Duration;

use gpui::{TestAppContext, VisualTestContext};

use super::*;
use crate::views::popout::PopoutView;
use crate::views::shell::root::AGE_TICK;
use crate::window_tests::scale::once;
use akort_ui_chat::agent_chat::overlays::open_lightbox_for_window;
use akort_ui_kit::scale_counters::{REGIONS, Region};
use akort_ui_session::session::{CommandCenterView, DesktopSession, StagedHandoff, WindowKey};
use akort_ui_session::test_support::scale::{coordinator_id, mission_id, put_row};
use akort_ui_work::tree::hover::TreeWindowRegistry;

/// Regions that draw on any notify; the rail, header and status compare what they show.
const UNCOMPARED: [Region; 3] = [Region::Chat, Region::Panel, Region::Overlays];

#[gpui::test]
fn a_store_change_that_drops_a_staged_switch_counts_as_a_notify(cx: &mut TestAppContext) {
    let mut app = open(cx);
    let agent = coordinator_id(0);
    app.act(|session, cx| {
        let handoff = StagedHandoff {
            target_route: Default::default(),
            account_key: String::new(),
            display_label: "another route".to_owned(),
            context_mode: Default::default(),
            timing: Default::default(),
        };
        session.staged_handoffs.insert(agent.clone(), handoff);
        cx.notify();
    });
    app.take_counts();

    app.publish(|snapshot| {
        let pin = v1::Pin {
            generation: 1,
            ..Default::default()
        };
        Arc::make_mut(&mut snapshot.pins).insert(agent.clone(), pin);
    });
    assert_eq!(app.take_counts().renders, once(&UNCOMPARED));
    app.session.read_with(&app.vcx, |session, _| {
        assert!(session.staged_handoffs.is_empty());
    });
    assert_fresh(&mut app, "staged switch applied");
}

/// Losing the open thread lands on Home, which no UI action asked for.
#[gpui::test]
fn a_store_change_that_opens_another_page_moves_the_whole_window(cx: &mut TestAppContext) {
    let mut app = open(cx);
    assert!(app.vcx.debug_bounds("home-composer-field").is_none());
    let notified = std::rc::Rc::new(std::cell::Cell::new(0));
    let _observer = app.vcx.update(|_, cx| {
        let notified = notified.clone();
        cx.observe(&app.session, move |_, _| notified.set(notified.get() + 1))
    });
    app.publish(|snapshot| {
        Arc::make_mut(&mut snapshot.missions).remove(&mission_id(0));
    });
    assert!(app.vcx.debug_bounds("home-composer-field").is_some());
    assert_eq!(notified.get(), 1);
    let page = once(&[Region::Rail, Region::Header, Region::Overlays]);
    assert_eq!(app.take_counts().renders, page);
    assert_fresh(&mut app, "landed on Home");
}

#[gpui::test]
fn closed_overlays_ignore_the_store(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.publish(|snapshot| add_request(snapshot, "request-1"));
    let readers = once(&[Region::Rail, Region::Header, Region::Chat, Region::Panel]);
    assert_eq!(app.take_counts().renders, readers);
}

#[gpui::test]
fn every_open_overlay_follows_the_store(cx: &mut TestAppContext) {
    type Show = fn(&mut DesktopSession, &mut gpui::Context<DesktopSession>);
    let layers: [(&str, Show); 8] = [
        ("import", |s, _| s.import_modal_open = true),
        ("palette", |s, _| s.command_palette_open = true),
        ("route picker", |s, _| s.route_picker_open = true),
        ("new thread", |s, _| s.new_thread_popover_open = true),
        ("account", |s, _| s.account_popover_open = true),
        ("toast", |s, cx| {
            s.push_error_toast("Something failed", None, cx);
        }),
        ("context menu", |s, cx| {
            s.open_context_menu_in_window(coordinator_id(0), (300.0, 200.0), None, cx);
        }),
        ("lightbox", |_, cx| {
            open_lightbox_for_window(None, shot(), cx)
        }),
    ];
    for (name, show) in layers {
        let mut app = open(cx);
        app.act(|session, cx| {
            show(session, cx);
            cx.notify();
        });
        app.take_counts();
        app.publish(|snapshot| put_row(snapshot, 1, 90, "A background row".to_owned()));
        // Only the palette orders threads by their newest row.
        let for_a_row = usize::from(name == "palette");
        let renders = app.take_counts().renders;
        assert_eq!(renders[Region::Overlays as usize], for_a_row, "{name}, row");
        assert_fresh(&mut app, name);
        app.take_counts();
        app.publish(|snapshot| add_request(snapshot, "request-1"));
        let renders = app.take_counts().renders;
        assert_eq!(renders[Region::Overlays as usize], 1, "{name}, request");
        assert_fresh(&mut app, name);
    }
}

#[gpui::test]
fn ages_are_drawn_again_on_every_tick(cx: &mut TestAppContext) {
    let mut app = open(cx);
    for _ in 0..2 {
        app.vcx.executor().advance_clock(AGE_TICK);
        assert_eq!(app.take_counts().renders, once(&[Region::Panel]));
    }
    app.vcx.executor().advance_clock(AGE_TICK / 2);
    assert_eq!(app.take_counts().renders, [0; REGIONS]);
}

/// Runs the timers due within `time`, then the callbacks for the next frame, and returns how many there were.
fn next_frame_after(app: &mut ScaleApp, time: Duration) -> usize {
    app.vcx.executor().advance_clock(time);
    app.vcx.run_until_parked();
    let asked = app.vcx.update(|window, cx| window.simulate_next_frame(cx));
    app.vcx.run_until_parked();
    asked
}

/// Only the header's loader may turn, on whichever surface the job is listed as well.
#[gpui::test]
fn a_running_download_repaints_only_the_header(cx: &mut TestAppContext) {
    type Show = fn(&mut DesktopSession, &mut gpui::Context<DesktopSession>);
    let surfaces: [(&str, bool, Show); 4] = [
        ("thread", false, |_, _| {}),
        ("overview", true, |s, cx| {
            s.open_command_center(CommandCenterView::Overview, cx);
        }),
        ("ongoing", true, |s, cx| {
            s.open_command_center(CommandCenterView::Ongoing, cx);
        }),
        ("drawer", true, |s, cx| s.toggle_command_center(cx)),
    ];
    for (name, lists_job, show) in surfaces {
        for reduce_motion in [true, false] {
            let at = format!("{name}, reduce motion: {reduce_motion}");
            let mut app = open(cx);
            app.vcx.update(|_, cx| cx.set_reduce_motion(reduce_motion));
            app.publish(|snapshot| {
                snapshot.update_status = Some(Arc::new(v1::UpdateStatus {
                    phase: Some(v1::UpdatePhase::Staging as i32),
                    progress: Some(v1::UpdateProgress {
                        downloaded_bytes: 40,
                        total_bytes: 100,
                    }),
                    ..Default::default()
                }));
            });
            app.act(show);
            let job = app.vcx.debug_bounds("cc-job-update");
            assert_eq!(job.is_some(), lists_job, "{at}");
            // The drawer's entrance ends well within these frames.
            for _ in 0..5 {
                next_frame_after(&mut app, Duration::from_millis(100));
            }
            app.take_counts();
            for _ in 0..20 {
                let asked = next_frame_after(&mut app, Duration::from_millis(500));
                assert_eq!(asked, 0, "{at}: something asks for every frame");
            }
            let mut renders = app.take_counts().renders;
            let header = std::mem::take(&mut renders[Region::Header as usize]);
            assert_eq!(renders, [0; REGIONS], "{at}");
            assert_eq!(header == 0, reduce_motion, "{at}: {header}");
            // An open window would add its age tick to the counts of the next one.
            app.vcx.update(|window, _| window.remove_window());
        }
    }
}

/// The lightbox learns a new window size only while it is drawn, so it needs a second frame.
#[gpui::test]
fn a_resized_lightbox_fills_the_window_without_another_event(cx: &mut TestAppContext) {
    let mut app = open(cx);
    let window_id = app.window_id();
    app.act(|_, cx| {
        open_lightbox_for_window(Some(window_id), shot(), cx);
        cx.notify();
    });
    resize(&mut app, 1300.0, 800.0);
    assert_fresh(&mut app, "resized lightbox");
}

#[gpui::test]
fn a_pop_out_shows_a_store_change(cx: &mut TestAppContext) {
    let mut app = open(cx);
    let popout = cx.open_window(size(px(1100.0), px(820.0)), {
        let session = app.session.clone();
        move |window, cx| PopoutView::new(session, WindowKey::tree(mission_id(0)), window, cx)
    });
    let mut vcx = VisualTestContext::from_window(popout.into(), cx);
    let mut painted = move |refresh: bool| {
        if refresh {
            vcx.update(|window, _| window.refresh());
        }
        vcx.run_until_parked();
        text_of(&vcx.update(|window, _| window.painted_quads()))
    };
    let before = painted(false);
    app.publish(|snapshot| {
        set_agent_state(snapshot, "worker-0000", v1::AgentState::NeedsYou);
    });
    let after = painted(false);
    assert_ne!(before, after);
    assert_eq!(after, painted(true));
}

#[gpui::test]
fn a_reveal_asked_for_by_another_page_is_drawn(cx: &mut TestAppContext) {
    let mut app = open(cx);
    // A camera on the move follows the clock, so two pictures of it differ.
    app.vcx.update(|_, cx| cx.set_reduce_motion(true));
    app.act(|s, cx| {
        s.pending_reveal_agent = Some("worker-0000".into());
        cx.notify();
    });
    assert_fresh(&mut app, "reveal");
}

#[gpui::test]
fn a_gliding_reveal_ends_on_a_fresh_picture(cx: &mut TestAppContext) {
    let mut app = open(cx);
    let before = text_of(&picture(&mut app));
    app.act(|s, cx| {
        s.pending_reveal_agent = Some("worker-0000".into());
        cx.notify();
    });
    let window_id = app.window_id();
    app.vcx.update(|window, cx| {
        let slot = cx
            .default_global::<TreeWindowRegistry>()
            .slot_mut(window_id);
        let tween = slot.camera_tween.as_mut().expect("the camera glides");
        tween.started_at -= Duration::from_secs(1);
        assert!(window.simulate_next_frame(cx) > 0);
    });
    assert_ne!(before, text_of(&picture(&mut app)));
    assert_fresh(&mut app, "reveal after the glide");
}
