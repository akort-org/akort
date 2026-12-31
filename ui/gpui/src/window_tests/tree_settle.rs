//! A reveal moves the tree's camera and then leaves the window idle.

use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{TestAppContext, VisualTestContext, px, size};

use crate::v1;
use crate::views::popout::PopoutView;
use crate::window_tests::scale::ScaleApp;
use akort_ui_kit::scale_counters::REGIONS;
use akort_ui_session::session::WindowKey;
use akort_ui_session::test_support::scale::{Scale, coordinator_id, mission_id, put_row};
use akort_ui_work::tree::hover;

/// Far more frames than a move of the camera that is made to end at once.
const FRAME_LIMIT: usize = 10;

fn open(agents: usize, cx: &mut TestAppContext) -> ScaleApp {
    let scale = Scale {
        visible_rows: 20,
        other_rows: 20,
        agents,
        threads: 4,
        projects: 3,
    };
    ScaleApp::open(scale, cx)
}

fn reveal(app: &mut ScaleApp, agent_id: &str) {
    app.act(|session, cx| session.request_reveal_agent(agent_id.to_owned(), cx));
}

/// Delivers frames until none is asked for, with any camera move already at its end.
fn run_to_idle(app: &mut ScaleApp) {
    for _ in 0..FRAME_LIMIT {
        app.vcx.update(|window, cx| {
            let slot = cx
                .default_global::<hover::TreeWindowRegistry>()
                .slot_mut(window.window_handle().window_id());
            if let Some(tween) = &mut slot.camera_tween {
                tween.started_at = Instant::now() - Duration::from_secs(1);
            }
        });
        let asked = app.vcx.update(|window, cx| window.simulate_next_frame(cx));
        app.vcx.run_until_parked();
        if asked == 0 {
            app.take_counts();
            app.vcx.run_until_parked();
            assert_eq!(app.take_counts().renders, [0; REGIONS]);
            return;
        }
    }
    panic!("the window still asks for frames after {FRAME_LIMIT}");
}

fn camera_is_settled(app: &mut ScaleApp) -> bool {
    app.vcx.update(|window, cx| {
        let slot = cx
            .default_global::<hover::TreeWindowRegistry>()
            .slot_mut(window.window_handle().window_id());
        slot.camera_tween.is_none() && slot.pending_camera_commit.is_none()
    })
}

fn state(app: &ScaleApp) -> (Option<String>, Option<String>, bool) {
    app.session.read_with(&app.vcx, |session, _| {
        (
            session.selected_agent_id.clone(),
            session.pending_reveal_agent.clone(),
            session.tree_camera_custom,
        )
    })
}

#[gpui::test]
fn a_reveal_moves_the_camera_once_and_goes_idle(cx: &mut TestAppContext) {
    let mut app = open(10, cx);
    reveal(&mut app, "worker-0000");
    assert!(!camera_is_settled(&mut app));
    run_to_idle(&mut app);
    assert!(camera_is_settled(&mut app));
    let revealed = (Some("worker-0000".to_owned()), None, true);
    assert_eq!(state(&app), revealed);

    // The agent is selected already, so only the camera asks for the frames.
    reveal(&mut app, "worker-0000");
    assert!(!camera_is_settled(&mut app));
    run_to_idle(&mut app);
    assert!(camera_is_settled(&mut app));
    assert_eq!(state(&app), revealed);
}

#[gpui::test]
fn a_folded_agent_is_unfolded_and_then_revealed(cx: &mut TestAppContext) {
    let mut app = open(60, cx);
    assert!(app.vcx.debug_bounds("tree-card-worker-0050").is_none());
    reveal(&mut app, "worker-0050");
    run_to_idle(&mut app);
    assert!(camera_is_settled(&mut app));
    assert_eq!(state(&app), (Some("worker-0050".to_owned()), None, true));
    assert!(app.vcx.debug_bounds("tree-card-worker-0050").is_some());
}

#[gpui::test]
fn an_agent_outside_the_tree_is_not_looked_for_forever(cx: &mut TestAppContext) {
    let mut app = open(10, cx);
    for (agent, selected) in [
        ("missing".to_owned(), None),
        (coordinator_id(1), Some(coordinator_id(1))),
    ] {
        app.act(|session, cx| {
            session.selected_agent_id = None;
            cx.notify();
        });
        reveal(&mut app, &agent);
        run_to_idle(&mut app);
        assert_eq!(state(&app), (selected, None, false), "{agent}");
    }
}

/// A pop-out owns its cache, so no other test can add builds to it.
#[gpui::test]
fn only_what_the_topology_reads_builds_it_again(cx: &mut TestAppContext) {
    let mut app = open(10, cx);
    let popout = cx.open_window(size(px(1100.0), px(820.0)), {
        let session = app.session.clone();
        move |window, cx| PopoutView::new(session, WindowKey::tree(mission_id(0)), window, cx)
    });
    let local = popout
        .read_with(cx, |view, _| view.local_state().clone())
        .expect("the pop-out is open");
    let vcx = VisualTestContext::from_window(popout.into(), cx);
    vcx.run_until_parked();
    // An agent of another thread has no card here, and that alone must not cost a build per frame.
    local.update(cx, |local, cx| {
        local.tree.selected_agent_id = Some(coordinator_id(1));
        cx.notify();
    });
    vcx.run_until_parked();
    let builds = |app: &ScaleApp| {
        local.read_with(&app.vcx, |local, _| {
            (local.cache.topology_builds, local.cache.topology_revision)
        })
    };
    let (built, changed) = builds(&app);
    assert!(built > 0);

    for ordinal in 0..3 {
        app.publish(|snapshot| put_row(snapshot, 0, ordinal, "Streamed".to_owned()));
    }
    assert_eq!(builds(&app), (built, changed));

    app.publish(|snapshot| {
        let agents = Arc::make_mut(&mut snapshot.agents);
        agents.get_mut("worker-0000").expect("a worker").state =
            Some(v1::AgentState::Failed as i32);
    });
    assert_eq!(builds(&app), (built + 1, changed));

    app.publish(|snapshot| {
        let missions = Arc::make_mut(&mut snapshot.missions);
        missions.get_mut(&mission_id(0)).expect("a thread").root_id = coordinator_id(1);
    });
    assert_eq!(builds(&app), (built + 2, changed + 1));
}
