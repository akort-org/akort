use std::sync::Arc;

use akort_daemon_updater::updater::control::PersistedUpdateState;
use akort_daemon_updater::updater::outcome::store_update_state;
use akort_proto::v1::event::Change;
use akort_proto::v1::server_frame::Frame;
use tokio::sync::mpsc;

use super::super::{OUTBOUND_DEPTH, Sink, serve_interest};
use super::*;
use crate::daemon::{AkortDaemon, DaemonConfig};

#[test]
fn repeated_warnings_are_counted_and_reported_with_the_next_one() {
    let (limit, start) = (WarnLimit::new(), Instant::now());
    assert_eq!(limit.admit(start), Some(0), "the first is logged");
    for _ in 0..1_000 {
        assert_eq!(limit.admit(start + WARN_EVERY / 2), None);
    }
    assert_eq!(limit.admit(start + WARN_EVERY), Some(1_000));
    assert_eq!(limit.admit(start + WARN_EVERY * 2), Some(0));
}

/// The kinds invalidated after cursor 0 that an interest of `viewer` in everything gets.
async fn invalidated_kinds(daemon: &Arc<AkortDaemon>, viewer: Actor) -> Vec<String> {
    let (tx, mut frames) = mpsc::channel(OUTBOUND_DEPTH);
    let head = daemon.head();
    let request = v1::SubscribeRequest {
        interest_id: "all".into(),
        generation: 1,
        target: Some(v1::Target {
            environment_id: daemon.environment_id().into(),
            ..Default::default()
        }),
        collection: "*".into(),
        after_cursor: Some(0),
        ..Default::default()
    };
    let serving = tokio::spawn(serve_interest(
        daemon.clone(),
        viewer.device.clone(),
        viewer,
        request,
        Sink { tx, gate: None },
    ));
    let mut kinds = Vec::new();
    let drained = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let queued = frames.recv().await.expect("interest open");
            match queued.frame.expect("no error").frame {
                Some(Frame::Delta(delta)) => {
                    if let Some(Change::Invalidated(changed)) = delta.event.and_then(|e| e.change) {
                        kinds.push(changed.kind);
                    }
                }
                Some(Frame::CaughtUp(at)) if at.cursor >= head => return,
                _ => {}
            }
        }
    });
    drained.await.expect("caught up within the deadline");
    serving.abort();
    kinds
}

#[tokio::test]
async fn a_device_that_follows_everything_gets_no_update_status_signal_but_the_other_kinds() {
    let dir = std::env::temp_dir().join(format!("akort-audience-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let daemon =
        crate::daemon::test_support::template::open(DaemonConfig::new(&dir)).expect("open daemon");
    let written = daemon.host(|tx| {
        store_update_state(tx, &PersistedUpdateState::default())?;
        for kind in ["guides", "mcp_servers"] {
            let changed = tx.make_ref(kind, "any", 0);
            tx.emit(Change::Invalidated(changed));
        }
        Ok(())
    });
    written.await.expect("host").expect("accepted");
    let ours = |kinds: Vec<String>| -> Vec<String> {
        let known = ["update_status", "guides", "mcp_servers"];
        let ours = kinds.into_iter();
        ours.filter(|kind| known.contains(&kind.as_str())).collect()
    };
    let owner = ours(invalidated_kinds(&daemon, Actor::owner()).await);
    assert_eq!(owner, ["update_status", "guides", "mcp_servers"]);
    let phone = Actor::device("owner", "phone");
    let device = ours(invalidated_kinds(&daemon, phone).await);
    assert_eq!(device, ["guides", "mcp_servers"]);
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
