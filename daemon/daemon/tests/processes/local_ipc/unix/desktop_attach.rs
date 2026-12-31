//! `AttachDesktop` over the served UDS and loopback listeners.

use akort_client::{BackendMode, ClientError, attach_desktop};
use akort_daemon_kernel::ipc::UNIX_SOCKET_FILE;
use akort_daemon_runtime::desktop::DETACH_GRACE;
use akort_rpc::v1::desktop_service_client::DesktopServiceClient;
use tokio_stream::StreamExt;
use v1::desktop_event::Event;

use super::*;

const ANSWER: Duration = Duration::from_secs(20);

fn desktop(channel: &Channel) -> DesktopServiceClient<Channel> {
    DesktopServiceClient::new(channel.clone())
}

fn request(instance_id: &str) -> v1::AttachDesktopRequest {
    v1::AttachDesktopRequest {
        instance_id: instance_id.into(),
    }
}

async fn attach(rig: &Rig, id: &str) -> Result<tonic::Streaming<v1::DesktopEvent>, ClientError> {
    let mode = BackendMode::Unix {
        path: rig.state_dir().join(UNIX_SOCKET_FILE),
    };
    tokio::time::timeout(
        ANSWER,
        attach_desktop(&mode, None, "owner", OWNER_DEVICE, id),
    )
    .await
    .expect("attach answers in time")
}

async fn next(
    events: &mut tonic::Streaming<v1::DesktopEvent>,
) -> Option<Result<Event, tonic::Status>> {
    tokio::time::timeout(ANSWER, events.next())
        .await
        .expect("an event or the end in time")
        .map(|item| item.map(|event| event.event.expect("event is set")))
}

fn supervision(rig: &Rig, managed: bool, tray: v1::DesktopTrayState) -> Event {
    let state_dir = std::fs::canonicalize(rig.state_dir()).expect("state dir");
    Event::Supervision(v1::DesktopSupervision {
        managed,
        tray: Some(tray as i32),
        state_dir: state_dir.to_str().expect("utf8").to_owned(),
        allows_uncontained_workers: Some(false),
    })
}

#[tokio::test]
async fn the_owner_attaches_over_local_ipc_and_a_dropped_stream_detaches() {
    let rig = Rig::start().await;
    let hub = rig.daemon.desktop().clone();
    let mut events = attach(&rig, "ui-1").await.expect("owner attaches");
    let first = next(&mut events).await.expect("open").expect("event");
    assert_eq!(first, supervision(&rig, false, v1::DesktopTrayState::Off));
    hub.set_tray(v1::DesktopTrayState::Visible);
    let changed = next(&mut events).await.expect("open").expect("event");
    assert_eq!(
        changed,
        supervision(&rig, false, v1::DesktopTrayState::Visible)
    );
    assert!(hub.raise());
    let raised = next(&mut events).await.expect("open").expect("event");
    assert_eq!(raised, Event::Raise(v1::RaiseDesktop {}));

    hub.set_managed();
    drop(events);
    // Nothing is left to raise once the server noticed; only then does the grace run out at once.
    let grace_over = async {
        while hub.raise() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::pause();
        tokio::time::advance(DETACH_GRACE).await;
        tokio::time::resume();
    };
    let (abandoned, detached) = tokio::join!(
        tokio::time::timeout(ANSWER, hub.abandoned(|| false)),
        tokio::time::timeout(ANSWER, grace_over),
    );
    detached.expect("the server noticed the dropped stream");
    abandoned.expect("a managed akortd ends after its last desktop");
    let late = attach(&rig, "ui-2").await.expect_err("closing");
    assert!(
        late.is_transport(),
        "a stopping akortd is retried: {late:?}"
    );
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn quit_and_revocation_end_the_stream() {
    let rig = Rig::start().await;
    let mut revoked = attach(&rig, "ui-1").await.expect("owner attaches");
    next(&mut revoked)
        .await
        .expect("open")
        .expect("supervision");
    rig.daemon.mesh().runtime().bump_authz_epoch(OWNER_DEVICE);
    let status = next(&mut revoked).await.expect("open").expect_err("cut");
    assert_eq!(status.code(), Code::PermissionDenied);

    let mut events = attach(&rig, "ui-1").await.expect("owner attaches again");
    next(&mut events).await.expect("open").expect("supervision");
    rig.daemon.desktop().quit();
    let quit = next(&mut events).await.expect("open").expect("event");
    assert_eq!(quit, Event::Quit(v1::QuitDesktop {}));
    assert!(next(&mut events).await.is_none(), "the stream ends cleanly");
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn close_lets_the_server_drain_an_open_stream() {
    let rig = Rig::start().await;
    let mut events = attach(&rig, "ui-1").await.expect("owner attaches");
    next(&mut events).await.expect("open").expect("supervision");
    rig.daemon.desktop().close();
    tokio::time::timeout(ANSWER, rig.stop())
        .await
        .expect("no open stream holds the drain");
    assert!(next(&mut events).await.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_owner_on_local_ipc_may_attach() {
    let rig = Rig::start().await;
    let tcp = desktop(&rig.tcp)
        .attach_desktop(owner(&rig.daemon, request("ui-1")))
        .await;
    denied(tcp, "the owner over loopback TCP");

    rig.insert_agent_token().await;
    let agent = desktop(&rig.uds)
        .attach_desktop(bearer(AGENT_BEARER, request("ui-1")))
        .await;
    denied(agent, "an agent over UDS");

    rig.mint(mint(&rid(), "default", None)).await;
    let bridge = read_bearer(&rig.bridge_file());
    let bridge = desktop(&rig.uds)
        .attach_desktop(bearer(&bridge, request("ui-1")))
        .await;
    denied(bridge, "a bridge over UDS");

    let anonymous = desktop(&rig.uds)
        .attach_desktop(request("ui-1"))
        .await
        .expect_err("no credential");
    assert_eq!(anonymous.code(), Code::Unauthenticated);
    assert!(
        !rig.daemon.desktop().raise(),
        "no refusal left an attachment"
    );

    for bad in [String::new(), "x".repeat(129)] {
        assert!(matches!(
            attach(&rig, &bad).await,
            Err(ClientError::InvalidArgument(_))
        ));
    }
    attach(&rig, &"x".repeat(128))
        .await
        .expect("the longest id");
    rig.daemon.desktop().close();
    rig.stop().await;
}
