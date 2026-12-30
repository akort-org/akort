use std::time::Duration;

use akort_client::InterestStatus;
use akort_ui_session::test_support::shadow_session;
use gpui::{Bounds, Pixels, Render, TestAppContext, VisualTestContext, Window, size};

use super::*;

const THREAD: &str = "thread-phase";
const REASON: &str = "transcripts are not served";

fn failed(reason: &str) -> InterestPhase {
    InterestPhase::Failed(reason.into())
}

fn snapshot(interest_id: &str, generation: u64, phase: InterestPhase) -> StoreSnapshot {
    let applied_cursor = (phase == InterestPhase::Live).then_some(1);
    StoreSnapshot {
        interests: Arc::new(vec![InterestStatus {
            interest_id: interest_id.to_owned(),
            generation,
            phase,
            applied_cursor,
            caught_up: true,
        }]),
        ..Default::default()
    }
}

fn phase(snapshot: &StoreSnapshot, thread_id: &str, has_rows: bool) -> ConversationPhase {
    phase_of(snapshot, snapshot, thread_id, has_rows)
}

#[test]
fn a_failed_load_says_so_and_keeps_loaded_rows_until_it_recovers() {
    let broken = snapshot(TRANSCRIPT, 1, failed(REASON));
    assert_eq!(
        phase(&broken, THREAD, false),
        ConversationPhase::Failed(REASON.into())
    );
    assert_eq!(
        phase(&broken, THREAD, true),
        ConversationPhase::Outdated(REASON.into())
    );

    let retried = snapshot(TRANSCRIPT, 2, InterestPhase::Loading);
    assert_eq!(phase(&retried, THREAD, false), ConversationPhase::Loading);
    assert_eq!(phase(&retried, THREAD, true), ConversationPhase::Ready);

    let loaded = snapshot(TRANSCRIPT, 2, InterestPhase::Live);
    assert_eq!(phase(&loaded, THREAD, false), ConversationPhase::Empty);
    assert_eq!(phase(&loaded, THREAD, true), ConversationPhase::Ready);
}

#[test]
fn a_failure_of_the_thread_shown_before_is_not_one_of_this_thread() {
    let shown = snapshot(TRANSCRIPT, 1, failed(REASON));
    for latest in [
        snapshot(TRANSCRIPT, 2, InterestPhase::Loading),
        snapshot(TRANSCRIPT, 2, failed(REASON)),
        StoreSnapshot::default(),
    ] {
        assert_eq!(
            phase_of(&shown, &latest, THREAD, false),
            ConversationPhase::Loading
        );
    }
}

#[test]
fn a_thread_whose_agents_cannot_load_has_failed_too() {
    let broken = snapshot(TREE, 1, failed(REASON));
    assert_eq!(
        phase(&broken, "", false),
        ConversationPhase::Failed(REASON.into())
    );
    let loaded = snapshot(TREE, 2, InterestPhase::Live);
    assert_eq!(phase(&loaded, "", false), ConversationPhase::NoCoordinator);
}

/// Shows a failure in a pane 400 pixels wide, as the placeholder or as the marker over rows.
struct Host {
    session: Entity<DesktopSession>,
    reason: String,
    has_rows: bool,
}

impl Render for Host {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (reason, has_rows) = (Arc::<str>::from(self.reason.as_str()), self.has_rows);
        let body = self.session.update(cx, |_, cx| {
            if has_rows {
                assert!(
                    render_phase_placeholder(&ConversationPhase::Outdated(reason.clone()), cx)
                        .is_none()
                );
                render_outdated_marker(&reason, 0.0, cx)
            } else {
                render_phase_placeholder(&ConversationPhase::Failed(reason), cx)
                    .expect("a placeholder")
            }
        });
        div().relative().w(px(400.0)).h(px(500.0)).child(body)
    }
}

fn bounds(vcx: &mut VisualTestContext, selector: &'static str) -> Bounds<Pixels> {
    vcx.debug_bounds(selector).expect(selector)
}

#[gpui::test]
fn a_long_reason_stays_in_the_pane_and_retry_starts_a_new_session(cx: &mut TestAppContext) {
    let (rt, store, session) = shadow_session(cx);
    for (has_rows, notice, retry) in [
        (false, "conversation-failed-reason", "conversation-retry"),
        (true, "conversation-outdated", "conversation-outdated-retry"),
    ] {
        let session = session.clone();
        let (_host, vcx) = cx.add_window_view(|_, _| Host {
            session,
            reason: "transcripts are not served by this host ".repeat(40),
            has_rows,
        });
        let mut vcx = vcx.clone();
        vcx.simulate_resize(size(px(800.0), px(600.0)));
        vcx.run_until_parked();
        for selector in [notice, retry] {
            let shown = bounds(&mut vcx, selector);
            assert!(shown.left() >= px(0.0) && shown.right() <= px(400.0));
            assert!(shown.top() >= px(0.0) && shown.bottom() <= px(500.0));
        }

        let generation =
            |snapshot: &StoreSnapshot| snapshot.interest("environment").expect("open").generation;
        let before = generation(&store.snapshot());
        let button = bounds(&mut vcx, retry).center();
        vcx.simulate_click(button, Default::default());
        rt.block_on(async {
            let retried = store.wait_for(move |snapshot| {
                generation(snapshot) > before && interest_loaded(snapshot, snapshot, "environment")
            });
            tokio::time::timeout(Duration::from_secs(10), retried)
                .await
                .expect("a new session in time")
                .expect("an open store");
        });
    }
}
