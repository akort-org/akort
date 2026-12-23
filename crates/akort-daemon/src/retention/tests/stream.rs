use std::collections::BTreeMap;

use akort_proto::v1::client_frame::Frame as ClientFrame;
use akort_proto::v1::event::Change;
use akort_proto::v1::mission_service_server::MissionService;
use akort_proto::v1::server_frame::Frame;
use tokio::sync::mpsc;
use tokio_stream::{Stream, StreamExt};
use tonic::metadata::MetadataValue;
use tonic::{Request, Status};

use super::*;
use crate::PeerTransport;
use crate::daemon::Actor;
use crate::mesh::ConnCtx;
use crate::server::{AkortService, CREDENTIAL_HEADER};
use crate::state::ref_id;

struct Subscription {
    _inbound: mpsc::Sender<Result<v1::ClientFrame, Status>>,
    frames: std::pin::Pin<Box<dyn Stream<Item = Result<v1::ServerFrame, Status>> + Send>>,
}

impl Subscription {
    /// The owner's transcript events past `after`, or live ones only.
    fn open(rig: &Rig, after: Option<u64>) -> Self {
        let (inbound, rx) = mpsc::channel(1);
        let request = v1::SubscribeRequest {
            interest_id: "i".into(),
            generation: 1,
            collection: "transcript".into(),
            after_cursor: after,
            target: Some(v1::Target {
                environment_id: rig.daemon.environment_id().to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let subscribe = v1::ClientFrame {
            frame: Some(ClientFrame::Subscribe(request)),
        };
        inbound.try_send(Ok(subscribe)).expect("subscribe");
        let frames = crate::stream::sync_events(
            rig.daemon.clone(),
            Actor::owner(),
            ConnCtx::from_peer_transport(PeerTransport::InProcess),
            tokio_stream::wrappers::ReceiverStream::new(rx),
        );
        Self {
            _inbound: inbound,
            frames: Box::pin(frames),
        }
    }

    async fn next(&mut self) -> Frame {
        tokio::time::timeout(Duration::from_secs(10), self.frames.next())
            .await
            .expect("a frame in time")
            .expect("open stream")
            .expect("ok")
            .frame
            .expect("frame")
    }

    /// Delta cursors up to the next caught-up frame, or up to a gap and that gap.
    async fn run(&mut self) -> (Vec<u64>, Option<v1::GapFrame>) {
        let mut deltas = Vec::new();
        loop {
            match self.next().await {
                Frame::Ready(_) => {}
                Frame::Delta(delta) => deltas.push(delta.cursor),
                Frame::CaughtUp(_) => return (deltas, None),
                Frame::Gap(gap) => return (deltas, Some(gap)),
                other => panic!("unexpected frame {other:?}"),
            }
        }
    }
}

#[tokio::test]
async fn a_replay_from_below_the_watermark_is_a_gap_and_from_it_or_above_is_not() {
    let rig = Rig::open(false);
    rig.say(1..11, 10).await;
    let head = rig.daemon.head();
    let floor = head - 5;
    rig.prune_through(floor).await;
    for after in [0, floor - 1] {
        let (deltas, gap) = Subscription::open(&rig, Some(after)).run().await;
        let gap = gap.expect("a gap");
        assert!(deltas.is_empty(), "{after}: nothing before the gap");
        assert_eq!(gap.reason, "replay_unavailable");
        assert_eq!((gap.from_cursor, gap.to_cursor), (after, head));
    }
    for after in [floor, floor + 1, head] {
        let (deltas, gap) = Subscription::open(&rig, Some(after)).run().await;
        assert_eq!(gap, None, "{after}");
        assert_eq!(deltas, (after + 1..=head).collect::<Vec<_>>());
    }
}

#[tokio::test]
async fn a_cursor_hole_that_was_never_pruned_is_no_gap() {
    let rig = Rig::open(false);
    rig.say(1..11, 10).await;
    let head = rig.daemon.head();
    rig.host(move |tx| {
        let hole = "DELETE FROM event_log WHERE cursor <= ?1 OR cursor = ?2";
        let through = (head as i64 - 8, head as i64 - 3);
        tx.sql.execute(hole, through).expect("hole");
        Ok(())
    })
    .await;
    let (deltas, gap) = Subscription::open(&rig, Some(0)).run().await;
    assert_eq!(gap, None);
    let expected = (head - 7..=head).filter(|cursor| *cursor != head - 3);
    assert_eq!(deltas, expected.collect::<Vec<_>>());
}

#[tokio::test]
async fn a_prune_between_two_replay_pages_ends_in_a_gap() {
    let rig = Rig::open(false);
    let start = rig.daemon.head();
    // One page is 512 events and the queue holds 256, so an unread stream is still inside its first page.
    rig.say(1..1_201, 10).await;
    let head = rig.daemon.head();
    let mut stream = Subscription::open(&rig, Some(start));
    assert!(matches!(stream.next().await, Frame::Ready(_)));
    assert!(matches!(stream.next().await, Frame::Delta(_)));
    rig.prune_through(head - 100).await;
    let (deltas, gap) = stream.run().await;
    let gap = gap.expect("the second page is refused");
    assert_eq!(deltas, (start + 2..=start + 512).collect::<Vec<_>>());
    assert_eq!(gap.reason, "replay_unavailable");
    assert_eq!((gap.from_cursor, gap.to_cursor), (start + 512, head));
}

#[tokio::test]
async fn a_live_subscriber_is_unaffected_by_a_prune() {
    let rig = Rig::open(false);
    rig.say(1..11, 10).await;
    let mut stream = Subscription::open(&rig, None);
    assert_eq!(stream.run().await, (vec![], None));
    let head = rig.daemon.head();
    rig.prune_through(head - 1).await;
    rig.say(11..14, 10).await;
    assert_eq!(
        stream.run().await,
        (vec![head + 1, head + 2, head + 3], None)
    );
    let everything = PruneLimits {
        max_logged_bytes: 0,
        ..KEEP
    };
    rig.prune(everything).await;
    rig.say(14..15, 10).await;
    assert_eq!(stream.run().await, (vec![head + 4], None));
}

/// A client that keeps rows by id and resumes from its cursor, reloading only when told of a gap.
#[derive(Default)]
struct Client {
    rows: BTreeMap<String, v1::TranscriptItem>,
    cursor: u64,
    gaps: usize,
}

impl Client {
    async fn reload(&mut self, rig: &Rig, service: &AkortService) {
        self.rows.clear();
        let (mut token, mut cut) = (String::new(), None);
        loop {
            let mut request = Request::new(v1::ListTranscriptRequest {
                window: Some(v1::Window {
                    target: Some(v1::Target {
                        thread_id: Some(THREAD.into()),
                        ..Default::default()
                    }),
                    page: Some(v1::PageRequest {
                        page_size: 50,
                        page_token: token,
                    }),
                    ..Default::default()
                }),
                bounds: None,
            });
            let owner = MetadataValue::try_from(rig.daemon.owner_session_token());
            let metadata = request.metadata_mut();
            metadata.insert(CREDENTIAL_HEADER, owner.expect("token"));
            let ctx = ConnCtx::from_peer_transport(PeerTransport::UnixSocket);
            request.extensions_mut().insert(ctx);
            let page = service.list_transcript(request).await.expect("page");
            let page = page.into_inner();
            cut.get_or_insert(page.at.expect("cut").cursor);
            let rows = page.rows.into_iter();
            self.rows.extend(rows.map(|row| (ref_id(&row.r#ref), row)));
            token = page.page.expect("page info").next_page_token;
            if token.is_empty() {
                break;
            }
        }
        self.cursor = cut.expect("a page");
    }

    /// Applies one stream until it is caught up; `false` when it ended in a gap.
    async fn follow(&mut self, rig: &Rig) -> bool {
        let mut stream = Subscription::open(rig, Some(self.cursor));
        loop {
            match stream.next().await {
                Frame::Ready(_) => {}
                Frame::Delta(delta) => {
                    match delta.event.and_then(|event| event.change) {
                        Some(Change::TranscriptItem(row)) => {
                            self.rows.insert(ref_id(&row.r#ref), row);
                        }
                        Some(Change::Deleted(gone)) => {
                            self.rows.remove(&gone.id);
                        }
                        other => panic!("not a transcript change: {other:?}"),
                    }
                    self.cursor = delta.cursor;
                }
                Frame::CaughtUp(at) => {
                    self.cursor = at.cursor;
                    return true;
                }
                Frame::Gap(_) => {
                    self.gaps += 1;
                    return false;
                }
                other => panic!("unexpected frame {other:?}"),
            }
        }
    }

    fn assert_holds_exactly_the_database(&self, rig: &Rig) {
        let stored = rig.daemon.transcript_rows(THREAD).expect("rows");
        let stored: BTreeMap<_, _> = stored
            .into_iter()
            .map(|row| (ref_id(&row.r#ref), row))
            .collect();
        assert_eq!(self.rows.len(), stored.len());
        assert!(self.rows == stored, "the client's rows are the stored rows");
    }
}

#[tokio::test]
async fn a_client_behind_the_watermark_reloads_and_misses_nothing() {
    let rig = Rig::open(false);
    let service = AkortService::new(rig.daemon.clone());
    let mut client = Client::default();
    rig.say(1..101, 10).await;
    assert!(client.follow(&rig).await);
    client.assert_holds_exactly_the_database(&rig);

    rig.say(101..801, 10).await;
    rig.host(|tx| {
        tx.put(row("row-000001", 1, "edited while away"));
        tx.remove::<v1::TranscriptItem>("row-000002");
        Ok(())
    })
    .await;
    rig.say(801..821, 10).await;
    rig.prune_through(rig.daemon.head() - 5).await;
    assert!(!client.follow(&rig).await, "behind the watermark");
    client.reload(&rig, &service).await;

    // The log moves past the reload before the client resubscribes, so its fresh cursor is stale again.
    rig.say(821..841, 10).await;
    rig.prune_through(rig.daemon.head() - 3).await;
    assert!(!client.follow(&rig).await, "behind it again");
    client.reload(&rig, &service).await;
    rig.say(841..851, 10).await;
    assert!(client.follow(&rig).await);
    assert_eq!(client.gaps, 2);
    client.assert_holds_exactly_the_database(&rig);
    assert_eq!(client.cursor, rig.daemon.head());
}
