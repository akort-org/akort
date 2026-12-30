use std::path::PathBuf;
use std::sync::Arc;

use akort_daemon_authz::authz::ReadScope;
use akort_proto::v1;
use tonic::{Code, Status};

use crate::daemon::{Actor, AkortDaemon, DaemonConfig};
use crate::fixture::ids;

struct Scratch {
    dir: PathBuf,
    daemon: Arc<AkortDaemon>,
}

impl Drop for Scratch {
    fn drop(&mut self) {
        self.daemon.shutdown();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn open() -> Scratch {
    let dir = std::env::temp_dir().join(format!("akort-pinned-{}", uuid::Uuid::now_v7()));
    let daemon = AkortDaemon::open(DaemonConfig::new(&dir).with_atlas_seed()).expect("open daemon");
    Scratch { dir, daemon }
}

fn browser() -> ReadScope {
    ReadScope::Browser {
        mission_id: None,
        node_id: None,
    }
}

/// What a projection-only read, a ledger-only read and a projection-and-ledger read each answer.
async fn every(daemon: &AkortDaemon, actor: &Actor, scope: ReadScope) -> [Result<(), Status>; 3] {
    [
        daemon.read_visible(actor, scope.clone(), |_, _| ()).await,
        daemon
            .read_sql_authorized(actor, scope.clone(), |_| Ok(()))
            .await,
        daemon
            .read_state_and_sql_authorized(actor, scope, |_, _| Ok(()))
            .await,
    ]
}

fn refused(results: [Result<(), Status>; 3]) -> [(Code, String); 3] {
    results.map(|result| {
        let status = result.expect_err("refused");
        (status.code(), status.message().to_owned())
    })
}

#[tokio::test]
async fn inactive_actors_are_refused_before_their_scope_is_judged() {
    let scratch = open();
    let daemon = &scratch.daemon;

    let unknown = Actor::bridge("no-such-token", "default");
    for scope in [browser(), ReadScope::OwnerOnly] {
        assert_eq!(
            refused(every(daemon, &unknown, scope).await),
            [
                (Code::Unauthenticated, "unknown bridge token".into()),
                (Code::Unauthenticated, "unknown bridge token".into()),
                (
                    Code::PermissionDenied,
                    "bridge token revoked or unknown".into()
                ),
            ]
        );
    }

    let agent = Actor::agent("no-token", "agent-x", "lead", ids::MISSION_LIVE, 1, 1);
    let inactive = (
        Code::PermissionDenied,
        "agent token revoked or inactive".to_owned(),
    );
    assert_eq!(
        refused(every(daemon, &agent, ReadScope::HostAdmin).await),
        [inactive.clone(), inactive.clone(), inactive]
    );

    daemon
        .host(|tx| {
            tx.put(v1::Device {
                r#ref: Some(tx.make_ref("devices", "lost", 1)),
                revoked: true,
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("accepted");
    let lost = Actor::device("owner", "lost");
    let revoked = (Code::PermissionDenied, "device revoked".to_owned());
    assert_eq!(
        refused(every(daemon, &lost, ReadScope::OwnerOnly).await),
        [revoked.clone(), revoked.clone(), revoked]
    );
    let live = Actor::device("owner", "live");
    let scope = (
        Code::PermissionDenied,
        "owner-only read denied for paired device".to_owned(),
    );
    assert_eq!(
        refused(every(daemon, &live, ReadScope::OwnerOnly).await),
        [scope.clone(), scope.clone(), scope]
    );
}

#[tokio::test]
async fn a_pinned_ledger_equals_the_projection_and_stays_put_after_it_is_released() {
    let scratch = open();
    let daemon = &scratch.daemon;
    let (pinned, release) = (
        std::sync::mpsc::channel::<u64>(),
        std::sync::mpsc::channel::<()>(),
    );
    let head = |sql: &rusqlite::Connection| {
        sql.query_row("SELECT MAX(cursor) FROM event_log", [], |row| {
            row.get::<_, i64>(0)
        })
        .map(|head| head as u64)
        .map_err(crate::DaemonError::from)
    };
    let reader = {
        let daemon = daemon.clone();
        tokio::spawn(async move {
            daemon
                .read_snapshot(
                    |state, _| state.tables.projects.contains_key("late"),
                    move |known, sql| {
                        pinned.0.send(head(sql)?).expect("report the pin");
                        let timeout = std::time::Duration::from_secs(20);
                        release.1.recv_timeout(timeout).expect("released");
                        Ok((known, head(sql)?))
                    },
                )
                .await
        })
    };
    let before = tokio::task::spawn_blocking(move || {
        let timeout = std::time::Duration::from_secs(20);
        pinned.1.recv_timeout(timeout).expect("pinned")
    })
    .await
    .expect("join");
    daemon
        .host(|tx| {
            tx.put(v1::Project {
                r#ref: Some(tx.make_ref("projects", "late", 1)),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("a commit is not blocked by the released projection");
    assert!(daemon.head() > before);
    release.0.send(()).expect("release");
    let (known, after) = reader.await.expect("join").expect("snapshot");
    assert!(!known);
    assert_eq!(after, before);
}

#[tokio::test]
async fn transcript_rows_are_owned_and_in_thread_order() {
    let scratch = open();
    let daemon = &scratch.daemon;
    daemon
        .host(|tx| {
            for (id, ordinal) in [("b", 2), ("z", 1), ("a", 2)] {
                tx.put(v1::TranscriptItem {
                    r#ref: Some(tx.make_ref("transcript", id, 1)),
                    thread_id: "thread-new".into(),
                    ordinal,
                    ..Default::default()
                });
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("accepted");
    let rows = daemon.transcript_rows("thread-new").expect("rows");
    let ids: Vec<_> = rows
        .iter()
        .map(|row| crate::state::ref_id(&row.r#ref))
        .collect();
    assert_eq!(ids, ["z", "a", "b"]);
    assert!(daemon.transcript_rows("missing").expect("rows").is_empty());
}
