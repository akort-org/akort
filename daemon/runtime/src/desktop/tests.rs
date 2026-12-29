use std::cell::Cell;
use std::future::Future;

use tokio_stream::StreamExt;

use super::*;
use crate::daemon::test_support::{TempDir, clock, open};
use crate::mesh::{ChannelBinding, ConnCtx, Locality, MeshPeer, PeerPin, Transport, pin_peer};
use crate::mesh_rpc::{forward, signed_read};

const ATTACH_PATH: &str = "/akort.v1.DesktopService/AttachDesktop";
const SECOND: Duration = Duration::from_secs(1);

fn hub() -> Arc<DesktopHub> {
    Arc::new(DesktopHub::new())
}

fn managed() -> Arc<DesktopHub> {
    let hub = hub();
    hub.set_managed();
    hub
}

fn attach(hub: &Arc<DesktopHub>, id: &str) -> DesktopEvents {
    hub.attach(id.to_owned()).expect("attach")
}

/// The next event if one is ready now: `Ok(None)` is the end of the stream, `Err(())` nothing yet.
async fn ready(events: &mut DesktopEvents) -> Result<Option<Event>, ()> {
    std::future::poll_fn(|cx| {
        Poll::Ready(match Pin::new(&mut *events).poll_next(cx) {
            Poll::Ready(item) => Ok(item.map(|item| item.expect("ok").event.expect("event"))),
            Poll::Pending => Err(()),
        })
    })
    .await
}

fn supervision(managed: bool, tray: v1::DesktopTrayState) -> Event {
    Event::Supervision(v1::DesktopSupervision {
        managed,
        tray: Some(tray as i32),
        ..Default::default()
    })
}

fn raise() -> Event {
    Event::Raise(v1::RaiseDesktop {})
}

fn quit() -> Event {
    Event::Quit(v1::QuitDesktop {})
}

fn assert_refused(hub: &Arc<DesktopHub>) {
    let status = hub.attach("late".into()).err().expect("closing");
    assert_eq!(status.code(), tonic::Code::Unavailable);
}

async fn within<F: Future>(limit: Duration, future: F) -> Option<F::Output> {
    tokio::time::timeout(limit, future).await.ok()
}

/// The time `abandoned` took, or `None` when it still pends after an hour.
async fn abandoned_after(hub: &DesktopHub) -> Option<Duration> {
    let start = Instant::now();
    within(Duration::from_secs(3600), hub.abandoned(|| false))
        .await
        .map(|()| start.elapsed())
}

/// `after`, allowing for the timer's millisecond granularity.
fn assert_after(took: Option<Duration>, after: Duration) {
    let took = took.expect("abandoned resolves");
    assert!(
        took >= after && took < after + Duration::from_millis(10),
        "{took:?}, expected {after:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn the_first_event_is_the_supervision_and_it_follows_changes() {
    use v1::DesktopTrayState::{Off, Unavailable, Visible};
    let hub = hub();
    let mut events = attach(&hub, "a");
    assert_eq!(ready(&mut events).await, Ok(Some(supervision(false, Off))));
    assert_eq!(ready(&mut events).await, Err(()));

    hub.set_tray(Off);
    assert_eq!(ready(&mut events).await, Err(()), "no change, no event");
    hub.set_managed();
    hub.set_tray(Visible);
    assert_eq!(
        ready(&mut events).await,
        Ok(Some(supervision(true, Visible))),
        "two changes collapse into the current state"
    );
    assert_eq!(ready(&mut events).await, Err(()));

    let waiting = tokio::spawn(async move { events.next().await });
    tokio::task::yield_now().await;
    hub.set_tray(Unavailable);
    let woken = within(SECOND, waiting).await.expect("woken").expect("join");
    assert_eq!(
        woken.expect("open").expect("ok").event,
        Some(supervision(true, Unavailable))
    );
}

#[tokio::test(start_paused = true)]
async fn raise_reaches_only_the_desktop_attached_last() {
    let hub = hub();
    assert!(!hub.raise(), "nothing is attached");
    let (mut first, mut second) = (attach(&hub, "a"), attach(&hub, "b"));
    for events in [&mut first, &mut second] {
        ready(events).await.expect("supervision");
    }
    assert!(hub.raise() && hub.raise());
    assert_eq!(ready(&mut first).await, Err(()));
    assert_eq!(ready(&mut second).await, Ok(Some(raise())));
    assert_eq!(ready(&mut second).await, Err(()), "repeats collapse");
    drop(second);
    assert!(hub.raise());
    assert_eq!(ready(&mut first).await, Ok(Some(raise())));
    drop(first);
    assert!(!hub.raise());
}

#[tokio::test(start_paused = true)]
async fn quit_reaches_every_desktop_before_its_stream_ends() {
    let hub = managed();
    let (mut first, mut second) = (attach(&hub, "a"), attach(&hub, "b"));
    ready(&mut first).await.expect("supervision");
    hub.quit();
    hub.close();
    for events in [&mut first, &mut second] {
        assert_eq!(ready(events).await, Ok(Some(quit())));
        assert_eq!(ready(events).await, Ok(None));
    }
    assert!(!hub.raise());
    assert_refused(&hub);
}

#[tokio::test(start_paused = true)]
async fn close_ends_waiting_streams_without_quit() {
    let hub = managed();
    let mut events = attach(&hub, "a");
    ready(&mut events).await.expect("supervision");
    let waiting = tokio::spawn(async move { events.next().await.is_none() });
    tokio::task::yield_now().await;
    hub.close();
    assert!(within(SECOND, waiting).await.expect("woken").expect("join"));
    assert_refused(&hub);
    assert_eq!(
        abandoned_after(&hub).await,
        None,
        "already stopping for another reason"
    );
}

#[tokio::test(start_paused = true)]
async fn a_managed_akortd_ends_after_the_detach_grace() {
    let hub = managed();
    let events = attach(&hub, "a");
    let waiting = tokio::spawn({
        let hub = hub.clone();
        async move { abandoned_after(&hub).await }
    });
    tokio::time::sleep(STARTUP_GRACE * 2).await;
    assert!(!waiting.is_finished(), "a desktop is attached");
    drop(events);
    assert_after(
        waiting.await.expect("join"),
        STARTUP_GRACE * 2 + DETACH_GRACE,
    );
    assert_refused(&hub);
}

#[tokio::test(start_paused = true)]
async fn a_managed_akortd_nobody_reaches_ends_after_the_startup_grace() {
    let hub = managed();
    assert_after(abandoned_after(&hub).await, STARTUP_GRACE);
    assert_refused(&hub);
}

#[tokio::test(start_paused = true)]
async fn the_startup_grace_starts_when_a_slow_boot_is_over() {
    let hub = hub();
    tokio::time::sleep(STARTUP_GRACE * 2).await;
    hub.set_managed();
    assert_after(abandoned_after(&hub).await, STARTUP_GRACE);
    assert_refused(&hub);
}

#[tokio::test(start_paused = true)]
async fn a_waiter_follows_a_startup_grace_that_starts_again() {
    let hub = managed();
    let waiting = tokio::spawn({
        let hub = hub.clone();
        async move { abandoned_after(&hub).await }
    });
    let passed = STARTUP_GRACE - SECOND;
    tokio::time::sleep(passed).await;
    hub.set_managed();
    assert_after(waiting.await.expect("join"), passed + STARTUP_GRACE);
}

#[tokio::test(start_paused = true)]
async fn set_managed_never_extends_a_detach() {
    let hub = managed();
    drop(attach(&hub, "a"));
    let passed = DETACH_GRACE - SECOND;
    tokio::time::sleep(passed).await;
    hub.set_managed();
    assert_after(abandoned_after(&hub).await, SECOND);
}

#[tokio::test(start_paused = true)]
async fn an_early_detach_uses_the_detach_grace() {
    let hub = managed();
    drop(attach(&hub, "a"));
    assert_after(abandoned_after(&hub).await, DETACH_GRACE);
}

#[tokio::test(start_paused = true)]
async fn an_unmanaged_akortd_is_never_abandoned() {
    let hub = hub();
    assert_eq!(abandoned_after(&hub).await, None);
    drop(attach(&hub, "a"));
    assert_eq!(abandoned_after(&hub).await, None);
    drop(attach(&hub, "a"));
}

#[tokio::test(start_paused = true)]
async fn two_desktops_are_both_waited_for() {
    let hub = managed();
    let (first, second) = (attach(&hub, "a"), attach(&hub, "b"));
    drop(second);
    assert!(
        within(STARTUP_GRACE * 2, hub.abandoned(|| false))
            .await
            .is_none()
    );
    drop(first);
    assert_after(abandoned_after(&hub).await, DETACH_GRACE);
}

#[tokio::test(start_paused = true)]
async fn a_reattach_inside_the_grace_restarts_it() {
    let hub = managed();
    drop(attach(&hub, "a"));
    let nearly = DETACH_GRACE - Duration::from_millis(100);
    assert!(within(nearly, hub.abandoned(|| false)).await.is_none());
    let back = attach(&hub, "a");
    assert!(
        within(STARTUP_GRACE * 2, hub.abandoned(|| false))
            .await
            .is_none()
    );
    drop(back);
    assert_after(abandoned_after(&hub).await, DETACH_GRACE);
}

#[tokio::test(start_paused = true)]
async fn a_stale_drop_never_detaches_the_replacement() {
    let hub = managed();
    let mut stale = attach(&hub, "a");
    ready(&mut stale).await.expect("supervision");
    let mut current = attach(&hub, "a");
    assert_eq!(ready(&mut stale).await, Ok(None), "replaced streams end");
    drop(stale);
    assert!(
        within(STARTUP_GRACE * 2, hub.abandoned(|| false))
            .await
            .is_none()
    );
    ready(&mut current).await.expect("supervision");
    assert!(hub.raise());
    assert_eq!(ready(&mut current).await, Ok(Some(raise())));
    drop(current);
    assert_after(abandoned_after(&hub).await, DETACH_GRACE);
}

#[tokio::test(start_paused = true)]
async fn keep_running_is_asked_once_per_detach() {
    let hub = managed();
    let (keep, asked) = (Cell::new(true), Cell::new(0));
    let keep_running = || {
        asked.set(asked.get() + 1);
        keep.get()
    };
    let mut abandoned = pin!(hub.abandoned(keep_running));
    drop(attach(&hub, "a"));
    assert!(within(STARTUP_GRACE * 10, &mut abandoned).await.is_none());
    assert_eq!(asked.get(), 1, "kept until the next detach");
    keep.set(false);
    assert!(within(STARTUP_GRACE * 10, &mut abandoned).await.is_none());
    drop(attach(&hub, "a"));
    assert!(
        within(DETACH_GRACE + SECOND, &mut abandoned)
            .await
            .is_some()
    );
    assert_eq!(asked.get(), 2);
}

#[tokio::test(start_paused = true)]
async fn an_attach_during_the_decision_wins_and_one_after_it_is_refused() {
    let hub = managed();
    let arrived = Cell::new(None);
    let decide = || {
        if hub.state.lock().last_generation == 0 {
            arrived.set(Some(attach(&hub, "a")));
        }
        false
    };
    let mut abandoned = pin!(hub.abandoned(decide));
    assert!(within(STARTUP_GRACE * 2, &mut abandoned).await.is_none());
    drop(arrived.take().expect("attached while deciding"));
    assert!(
        within(DETACH_GRACE + SECOND, &mut abandoned)
            .await
            .is_some()
    );
    assert_refused(&hub);
}

#[test]
fn concurrent_attach_and_expiry_have_one_winner() {
    for _ in 0..500 {
        let hub = managed();
        let start = std::sync::Barrier::new(2);
        let (attached, expired) = std::thread::scope(|scope| {
            let attaching = scope.spawn(|| {
                start.wait();
                hub.attach("a".into()).ok()
            });
            start.wait();
            let expired = hub.expire(0);
            (attaching.join().expect("join"), expired)
        });
        assert_ne!(attached.is_some(), expired);
    }
}

#[tokio::test]
async fn neither_forwarding_entry_point_carries_the_attach() {
    let dir = TempDir::new("desktop-forward");
    let daemon = open(&dir, clock());
    let noise_static = [5; 32];
    daemon
        .host(move |tx| {
            let peer = PeerPin {
                env_id: "gw".into(),
                ed25519_pub: [8; 32],
                noise_x25519_pub: noise_static,
                sealing_x25519_pub: [0; 32],
                revoked: false,
            };
            pin_peer(tx, &peer, 0)
        })
        .await
        .expect("host")
        .expect("pin the relaying peer");
    let relayed = ConnCtx {
        locality: Locality::Remote,
        transport: Transport::MeshNoise,
        binding: ChannelBinding::Noise([6; 32]),
        mesh_peer: Some(MeshPeer {
            env_id: "gw".into(),
            noise_static,
        }),
        device_static: None,
    };

    let mut command = Request::new(v1::ForwardedCommandEnvelope {
        method: ATTACH_PATH.into(),
        ..Default::default()
    });
    command.extensions_mut().insert(relayed.clone());
    let refused = forward::forward_signed_command(&daemon, command)
        .await
        .expect_err("not a command");
    assert_eq!(refused.code(), tonic::Code::PermissionDenied);
    assert!(
        refused.message().contains("not a forwardable command"),
        "{refused}"
    );

    let mut read = Request::new(v1::ForwardSignedReadRequest {
        service_method: ATTACH_PATH.into(),
        read_proof: Some(v1::DeviceReadProof::default()),
        ..Default::default()
    });
    read.extensions_mut().insert(relayed);
    let refused = signed_read::forward_signed_read(&daemon, read)
        .await
        .expect_err("not a read");
    assert_eq!(refused.code(), tonic::Code::PermissionDenied);
    assert!(refused.message().contains("not forwardable"), "{refused}");
    daemon.shutdown();
}
