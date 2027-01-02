//! Each fault of the connection reaches the caller, and the host sees exactly what it should.

use std::time::Duration;

use akort_client_core::{AkortClient, ClientError, Inbound, v1};
use akort_demo::{DEVICE, DemoHost, FaultClient, ids};
use tokio::sync::mpsc;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;

async fn within<T>(work: impl Future<Output = T>) -> T {
    let done = tokio::time::timeout(Duration::from_secs(20), work).await;
    done.expect("no result in time")
}

fn target() -> v1::Target {
    v1::Target {
        environment_id: ids::ENV_LOCAL.to_owned(),
        ..Default::default()
    }
}

fn new_project(id: &str) -> v1::UpsertProjectRequest {
    v1::UpsertProjectRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: akort_proto::new_request_id(),
            target: Some(v1::Target {
                project_id: Some(id.to_owned()),
                ..target()
            }),
            expected_revision: 0,
            device_id: DEVICE.to_owned(),
        }),
        name: id.to_owned(),
        ..Default::default()
    }
}

fn has_project(host: &DemoHost, id: &str) -> bool {
    let id = id.to_owned();
    host.change(move |tx| Ok(tx.get::<v1::Project>(&id).is_some()))
}

/// An event stream that follows the projects; the first frame says that the host accepted it.
async fn open(client: &FaultClient) -> (mpsc::Sender<v1::ClientFrame>, Inbound) {
    let (outbound, frames) = mpsc::channel(1);
    let subscribe = v1::SubscribeRequest {
        interest_id: "projects".to_owned(),
        generation: 1,
        target: Some(target()),
        collection: "projects".to_owned(),
        ..Default::default()
    };
    let frame = Some(v1::client_frame::Frame::Subscribe(subscribe));
    let sent = outbound.send(v1::ClientFrame { frame }).await;
    sent.expect("subscribe");
    let opened = within(client.sync_events(ReceiverStream::new(frames))).await;
    (outbound, opened.expect("open the stream"))
}

#[tokio::test]
async fn fault_client_fails_one_call_that_the_host_never_sees() {
    let host = DemoHost::start();
    let client = FaultClient::wrap(host.client());
    client.fail_next_call("upsert_project");
    let failed = within(client.upsert_project(new_project("proj-one"))).await;
    assert!(failed.expect_err("the call fails").is_transport());
    assert!(!has_project(&host, "proj-one"));
    let sent = within(client.upsert_project(new_project("proj-one"))).await;
    sent.expect("only one call fails");
    assert!(has_project(&host, "proj-one"));
    assert_eq!(client.calls("upsert_project"), 2);
}

#[tokio::test]
async fn fault_client_holds_a_call_before_the_host_sees_it() {
    let host = DemoHost::start();
    let client = FaultClient::wrap(host.client());
    let mut held = client.hold_next_call("upsert_project");
    let sending = tokio::spawn(client.upsert_project(new_project("proj-one")));
    within(held.arrived()).await;
    assert!(!has_project(&host, "proj-one"));
    held.release();
    let sent = within(sending).await.expect("the call ends");
    sent.expect("the host takes it");
    assert!(has_project(&host, "proj-one"));
}

#[tokio::test]
async fn fault_client_holds_events_until_they_are_released_or_cut() {
    let host = DemoHost::start();
    let client = FaultClient::wrap(host.client());
    client.hold_events();
    let (_outbound, mut events) = open(&client).await;
    let mut first = tokio::spawn(async move { (events.next().await, events) });
    // The reply comes over the connection of the held stream.
    let sent = within(client.upsert_project(new_project("proj-held"))).await;
    sent.expect("calls go on");
    assert!(!first.is_finished());
    client.release_events();
    let (frame, mut events) = within(&mut first).await.expect("the reader runs");
    frame.expect("a frame").expect("the stream is whole");

    client.hold_events();
    client.cut_streams();
    let cut = within(events.next()).await.expect("an error comes first");
    assert!(cut.expect_err("the stream is cut").is_transport());
    assert!(within(events.next()).await.is_none());
}

#[tokio::test]
async fn fault_client_cuts_a_stream_that_is_still_opening() {
    let host = DemoHost::start();
    let client = FaultClient::wrap(host.client());
    let (_outbound, frames) = mpsc::channel(1);
    let opening = client.sync_events(ReceiverStream::new(frames));
    client.cut_streams();
    let cut: Result<Inbound, ClientError> = within(opening).await;
    assert!(cut.err().expect("it does not open").is_transport());
    let (_outbound, mut events) = open(&client).await;
    let frame = within(events.next()).await.expect("a frame");
    frame.expect("a new stream works");
}
