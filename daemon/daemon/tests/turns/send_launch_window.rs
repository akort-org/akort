//! The account's launch window counts launches in flight: idle threads and finished turns never use it up.

use std::sync::Arc;

use akort_daemon::AkortDaemon;
use akort_daemon::error::ROUTES_BUSY_REASON;
use akort_daemon::fixture::ids;
use akort_daemon::v1;

use super::chat_ux_trio_r2_recheck::Rig;
use super::send_auto_pin::{connect_only, create, host, reason, send};
use crate::common::{self, TestDir, assert_accepted, assert_rejected, clock, entity, meta, owner};

const WINDOW: u32 = 8;

/// Only `claude-team` can run anything, with a window of eight.
async fn one_account(dir: &TestDir) -> Arc<AkortDaemon> {
    let d = common::open_seeded(dir, clock());
    connect_only(&d, &[ids::HARNESS_CLAUDE]).await;
    host(&d, |tx| {
        let mut other = tx
            .get::<v1::Account>(ids::ACCOUNT_CLAUDE_MAX)
            .cloned()
            .unwrap();
        other.status = Some(v1::AccountLifecycleStatus::AccountStatusDisabled as i32);
        tx.put(other);
    })
    .await;
    assert_eq!(window(&d), (WINDOW, 0));
    d
}

fn window(d: &AkortDaemon) -> (u32, u32) {
    d.read(|s| {
        let meta = &s.internal.accounts[ids::ACCOUNT_CLAUDE_TEAM];
        (meta.aimd_window, meta.launches_in_window)
    })
}

#[tokio::test]
async fn idle_threads_never_use_up_the_account() {
    let dir = TestDir::new("window-idle");
    let d = one_account(&dir).await;
    let mut last = None;
    for _ in 0..WINDOW + 2 {
        last = Some(create(&d).await);
    }
    assert_eq!(window(&d), (WINDOW, 0));
    assert_accepted(&send(&d, &last.unwrap(), None, false).await);
    assert_eq!(window(&d), (WINDOW, 1));
}

#[tokio::test]
async fn finished_turns_give_their_launch_back() {
    let dir = TestDir::new("window-sequential");
    let d = one_account(&dir).await;
    let rig = Rig::new(&d);
    for _ in 0..WINDOW + 2 {
        let thread = create(&d).await;
        assert_accepted(&send(&d, &thread, None, false).await);
        rig.drain().await;
        assert_eq!(window(&d).1, 1);
        rig.settle(&thread.agent).await;
        assert_eq!(window(&d), (WINDOW, 0));
    }
}

#[tokio::test]
async fn a_full_window_refuses_the_ninth_as_busy_until_one_is_stopped() {
    let dir = TestDir::new("window-full");
    let d = one_account(&dir).await;
    let mut running = Vec::new();
    for _ in 0..WINDOW {
        let thread = create(&d).await;
        assert_accepted(&send(&d, &thread, None, false).await);
        running.push(thread);
    }
    let ninth = create(&d).await;
    let refused = send(&d, &ninth, None, false).await;
    assert_rejected(&refused, v1::IssueCode::GateBlocked);
    assert_eq!(reason(&refused), ROUTES_BUSY_REASON);

    let stop = v1::StopAgentRequest {
        meta: meta(entity(&running[0].agent), 0),
        turn_id: String::new(),
    };
    assert_accepted(&d.submit(&owner(), stop).await.unwrap());
    assert_accepted(&send(&d, &ninth, None, false).await);
}

#[tokio::test]
async fn a_send_that_never_ran_gives_its_launch_back() {
    let dir = TestDir::new("window-not-executed");
    let d = one_account(&dir).await;
    let thread = create(&d).await;
    assert_accepted(&send(&d, &thread, None, false).await);
    assert_eq!(window(&d).1, 1);
    let agent = thread.agent.clone();
    host(&d, move |tx| {
        let mut pin = tx.get::<v1::Pin>(&agent).cloned().unwrap();
        pin.route.as_mut().unwrap().harness_key = "gone".into();
        tx.put(pin);
    })
    .await;
    let rig = Rig::new(&d);
    let report = d
        .drain_agent_outbox_gated(&rig.4, rig.2.clone())
        .await
        .unwrap();
    assert_eq!(report.failed, 1, "{report:?}");
    assert_eq!(window(&d), (WINDOW, 0));
}

#[tokio::test]
async fn a_rate_limit_still_halves_the_window() {
    let dir = TestDir::new("window-halve");
    let d = one_account(&dir).await;
    let thread = create(&d).await;
    let error = v1::ProviderError {
        class: Some(v1::ErrorClass::MicroRateLimit as i32),
        retry_after_ms: Some(30_000),
        ..Default::default()
    };
    d.report_provider_error(&thread.agent, 1, error)
        .await
        .unwrap();
    assert_eq!(window(&d).0, WINDOW / 2);
    let refused = {
        let unpinned = create(&d).await;
        send(&d, &unpinned, None, false).await
    };
    assert_eq!(reason(&refused), ROUTES_BUSY_REASON);
}
