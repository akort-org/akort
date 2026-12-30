//! Transcript work per operation at 1k and 100k stored rows, asserted exactly.
//!
//! Base table, transcript rows in RAM (1k rows / 100k rows):
//!
//! | operation | decoded at boot | visited | decoded |
//! |---|---|---|---|
//! | boot | 1,000 / 100,000 | 0 | 0 |
//! | list newest page (already bounded) | 0 | 51 / 51 | 0 |
//! | list older page (already bounded) | 0 | 51 / 51 | 0 |
//! | markers of one thread (its rows only) | 0 | 500 / 50,000 | 0 |
//! | cross-read tail | 0 | 1,000 / 100,000 | 164 / 164 |
//! | import scope of one thread (its rows only) | 0 | 5 / 505 | 0 |
//! | artifact link | 0 | 1,000 / 100,000 | 0 |
//! | staged gc references | 0 | 1,000 / 100,000 | 0 |
//! | append one row (already bounded) | 0 | 0 / 0 | 0 |
//!
//! With the indexed columns, rows in `transcript_items`; `counted` is the index entries a `COUNT(*)` stepped over:
//!
//! | operation | visited | counted | decoded |
//! |---|---|---|---|
//! | boot | 0 / 0 | 0 | 0 |
//! | list newest page | 51 / 51 | 0 | 51 / 51 |
//! | list older page | 51 / 51 | 0 | 51 / 51 |
//! | markers of one thread | 5 / 5 | 5 / 5 | 5 / 5 |
//! | cross-read tail | 52 / 52 | 0 | 51 / 51 |
//! | cross-read tail behind 1,000 empty rows of its speaker | 1,052 / 1,052 | 0 | 1,051 / 1,051 |
//! | import scope of one thread | 2 / 2 | 0 | 0 |
//! | artifact link | 1 / 1 | 0 | 1 / 1 |
//! | staged gc references | 1 / 1 | 0 | 0 |
//! | append one row | 1 / 1 | 0 | 0 |

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::Duration;

use akort_daemon_authz::authz::cross_read::TranscriptTarget;
use akort_daemon_authz::authz::{Viewer, agent_can_see_thread, artifact_readable_by_mission};
use akort_daemon_kernel::staging::STAGED_BATCH_KIND;
use akort_daemon_runtime::bound::transcripts::read_transcript_page;
use akort_daemon_runtime::mesh::ConnCtx;
use akort_proto::v1::transcript_item::Body;
use akort_rpc::v1::mission_service_server::MissionService;
use rusqlite::{Connection, params};
use tonic::Request;
use tonic::metadata::MetadataValue;

use crate::clock::ManualClock;
use crate::daemon::{Actor, AkortDaemon, DaemonConfig, PeerTransport};
use crate::fixture::at;
use crate::import::{IMPORT_THREAD_PREFIX, ImportedThreadScope, encode_imported_author};
use crate::maintenance::gc_staged;
use crate::server::{AkortService, CREDENTIAL_HEADER};
use crate::state::AgentMeta;
use crate::storage::{DATABASE_FILE, Store};
use crate::transcript::Transcripts;
use crate::transcript::test_support::seed;
use crate::transcript_work::{self, Work};
use crate::v1;

const SMALL: u64 = 1_000;
const LARGE: u64 = 100_000;
const AGENTS: u64 = 200;
/// Threads that hold rows: one hot, one imported, the rest cold.
const THREADS: u64 = 100;
const MISSION: &str = "mission-scale";
const IMPORT_ID: &str = "scale";
const ARTIFACT: &str = "artifact-linked";
const LIVE_BATCH: &str = "batch-live";
const DEAD_BATCH: &str = "batch-dead";
const PAGE: u32 = 50;
const MARKERS: u64 = 5;
/// Markers sit at hot-thread ordinals 40, 80, .. so both sizes hold the same ones outside the tail.
const MARKER_STEP: u64 = 40;
/// Empty rows of one speaker between two of its texts; the one lookaround whose cost is the run itself.
const SILENT_RUN: u64 = 1_000;
const SILENT_THREAD: &str = "thread-empty-150";
const DEADLINE: Duration = Duration::from_secs(600);

fn thread_name(index: u64) -> String {
    if index == THREADS - 1 {
        format!("{IMPORT_THREAD_PREFIX}{IMPORT_ID}")
    } else {
        format!("thread-{index:03}")
    }
}

fn reference(kind: &str, id: &str) -> v1::Ref {
    v1::Ref {
        kind: kind.into(),
        id: id.into(),
        revision: 1,
        ..Default::default()
    }
}

/// Row `n` of the fixture: even rows go to the hot thread, odd rows round-robin over the others.
fn item(n: u64) -> v1::TranscriptItem {
    let (thread, ordinal) = if n.is_multiple_of(2) {
        (0, n / 2 + 1)
    } else {
        ((n / 2) % (THREADS - 1) + 1, (n / 2) / (THREADS - 1) + 1)
    };
    let hot = thread == 0;
    let body = if hot && ordinal.is_multiple_of(MARKER_STEP) && ordinal <= MARKERS * MARKER_STEP {
        Body::Marker(v1::MarkerNotice {
            marker_id: format!("marker-{ordinal}"),
            label: "checkpoint".into(),
        })
    } else {
        let author_id = if thread == THREADS - 1 {
            encode_imported_author(&ImportedThreadScope {
                import_id: IMPORT_ID.into(),
                creator: "owner".into(),
                mission_id: None,
                scrubbed: true,
            })
        } else {
            format!("agent-{thread:03}")
        };
        Body::Text(v1::TextSegment {
            author_id,
            text: format!("row {n} {}", "lorem ipsum ".repeat(12)),
            continuation_ref: match ordinal {
                10 if hot => Some(reference("artifact", ARTIFACT)),
                20 if hot => Some(reference(STAGED_BATCH_KIND, LIVE_BATCH)),
                _ => None,
            },
            ..Default::default()
        })
    };
    v1::TranscriptItem {
        r#ref: Some(reference("transcript", &format!("item-{n:06}"))),
        thread_id: thread_name(thread),
        turn_id: "turn-1".into(),
        ordinal,
        body: Some(body),
        ..Default::default()
    }
}

/// Row `ordinal` of the silent thread: a text, [`SILENT_RUN`] empty rows, then one page of texts.
fn silent_item(ordinal: u64) -> v1::TranscriptItem {
    let silent = (2..=SILENT_RUN + 1).contains(&ordinal);
    v1::TranscriptItem {
        r#ref: Some(reference("transcript", &format!("silent-{ordinal:06}"))),
        thread_id: SILENT_THREAD.into(),
        turn_id: "turn-1".into(),
        ordinal,
        body: Some(Body::Text(v1::TextSegment {
            author_id: "agent-150".into(),
            text: if silent { "" } else { "some words" }.into(),
            ..Default::default()
        })),
        ..Default::default()
    }
}

fn open(dir: &Path) -> Arc<AkortDaemon> {
    crate::domain_tests::open(
        DaemonConfig::new(dir).with_clock(Arc::new(ManualClock::new(at(10, 0)))),
    )
    .expect("open daemon")
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A closed state directory with 200 agents, `rows` transcript rows and two expired staged batches.
async fn build(rows: u64) -> Scratch {
    let dir =
        Scratch(std::env::temp_dir().join(format!("akort-scale-{rows}-{}", uuid::Uuid::now_v7())));
    let daemon = open(&dir.0);
    daemon
        .host(|tx| {
            for index in 0..AGENTS {
                let id = format!("agent-{index:03}");
                let owns_rows = index < THREADS - 1;
                tx.put(v1::Agent {
                    r#ref: Some(reference("agents", &id)),
                    thread_id: if owns_rows {
                        thread_name(index)
                    } else {
                        format!("thread-empty-{index:03}")
                    },
                    ..Default::default()
                });
                tx.internal().agents.insert(
                    id,
                    AgentMeta {
                        mission_id: MISSION.into(),
                        ..Default::default()
                    },
                );
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("agents");
    daemon.shutdown();
    drop(daemon);

    let mut sql = Connection::open(dir.0.join(DATABASE_FILE)).expect("open ledger");
    let tx = sql.transaction().expect("begin");
    let silent = (1..=1 + SILENT_RUN + u64::from(PAGE)).map(silent_item);
    (0..rows)
        .map(item)
        .chain(silent)
        .for_each(|item| seed(&tx, item));
    for batch in [LIVE_BATCH, DEAD_BATCH] {
        tx.execute(
            "INSERT INTO staged_batches (batch_id, purpose, digest, body, sealed_cursor, sealed_at_ms)
             VALUES (?1, 1, '', x'', 0, 0)",
            params![batch],
        )
        .expect("insert staged batch");
    }
    tx.commit().expect("commit");
    dir
}

fn window(token: String) -> Option<v1::Window> {
    Some(v1::Window {
        target: Some(v1::Target {
            thread_id: Some(thread_name(0)),
            ..Default::default()
        }),
        direction: Some(v1::Direction::Backward as i32),
        page: Some(v1::PageRequest {
            page_size: PAGE,
            page_token: token,
        }),
        ..Default::default()
    })
}

fn as_owner<T>(daemon: &AkortDaemon, message: T) -> Request<T> {
    let mut request = Request::new(message);
    request
        .extensions_mut()
        .insert(ConnCtx::from_peer_transport(PeerTransport::UnixSocket));
    request.metadata_mut().insert(
        CREDENTIAL_HEADER,
        MetadataValue::try_from(daemon.owner_session_token()).expect("metadata"),
    );
    request
}

/// Runs `op` on the writer thread's counters: `op` must do its transcript work in writer jobs only.
async fn on_writer<R>(daemon: &AkortDaemon, op: impl Future<Output = R>) -> (R, Work) {
    let run = |job: fn() -> Work| crate::internal::store(daemon).run(move |_| job());
    run(transcript_work::take).await.expect("reset");
    let result = op.await;
    (result, run(transcript_work::take).await.expect("take"))
}

/// Same for the blocking pool, which the test runtime caps at one long-lived thread.
async fn on_reader<R>(op: impl Future<Output = R>) -> (R, Work) {
    let run = || tokio::task::spawn_blocking(transcript_work::take);
    run().await.expect("reset");
    let result = op.await;
    (result, run().await.expect("take"))
}

type Row = (&'static str, Work);

async fn measure(rows: u64) -> Vec<Row> {
    let dir = build(rows).await;
    let mut table = Vec::new();

    transcript_work::reset();
    let preflight = Store::open_preflight(&dir.0, None).expect("preflight");
    table.push(("boot", transcript_work::take()));
    drop(preflight);

    let daemon = open(&dir.0);
    let service = AkortService::new(daemon.clone());
    let owner = Actor::owner();
    let hot_rows = rows / 2;

    let mut token = String::new();
    for (name, newest) in [
        ("list newest page", hot_rows),
        ("list older page", hot_rows - u64::from(PAGE)),
    ] {
        let request = as_owner(
            &daemon,
            v1::ListTranscriptRequest {
                window: window(token),
                bounds: None,
            },
        );
        let (page, work) = on_reader(service.list_transcript(request)).await;
        table.push((name, work));
        let page = page.expect("page").into_inner();
        assert_eq!(page.rows.len(), PAGE as usize);
        assert_eq!(page.rows.iter().map(|row| row.ordinal).max(), Some(newest));
        token = page.page.expect("page info").next_page_token;
    }

    let request = as_owner(
        &daemon,
        v1::ListMarkersRequest {
            window: window(String::new()),
        },
    );
    let (markers, work) = on_reader(service.list_markers(request)).await;
    table.push(("markers of one thread", work));
    assert_eq!(
        markers.expect("markers").into_inner().rows.len() as u64,
        MARKERS
    );

    let bounds = v1::TranscriptReadBounds {
        start: Some(v1::transcript_read_bounds::Start::Tail(PAGE)),
        ..Default::default()
    };
    for (name, thread_id, oldest) in [
        (
            "cross-read tail",
            thread_name(0),
            hot_rows - u64::from(PAGE) + 1,
        ),
        (
            "cross-read tail behind empty rows",
            SILENT_THREAD.to_owned(),
            SILENT_RUN + 2,
        ),
    ] {
        let target = TranscriptTarget::Thread(thread_id);
        let (page, work) = on_reader(read_transcript_page(&daemon, &owner, target, bounds)).await;
        table.push((name, work));
        assert_eq!(page.expect("tail").rows[0].ordinal, oldest);
    }

    let decided = crate::internal::read_snapshot(
        &daemon,
        |state, sql| {
            let owner = Actor::owner();
            let viewer = Viewer::resolve(sql, &owner);
            agent_can_see_thread(state, &viewer, &thread_name(THREADS - 1))
        },
        |visible, _| Ok(visible),
    );
    let (visible, work) = on_reader(decided).await;
    table.push(("import scope of one thread", work));
    assert!(visible.expect("scope"));

    let artifact = v1::Artifact {
        r#ref: Some(reference("artifact", ARTIFACT)),
        author_id: "owner".into(),
        ..Default::default()
    };
    let decided = crate::internal::read_snapshot(
        &daemon,
        move |state, sql| {
            let transcripts = Some(Transcripts::new(sql));
            artifact_readable_by_mission(state, transcripts, MISSION, "", &artifact)
        },
        |linked, _| Ok(linked),
    );
    let (linked, work) = on_reader(decided).await;
    table.push(("artifact link", work));
    assert!(linked.expect("link"));

    let (removed, work) = on_writer(&daemon, gc_staged(&daemon, at(10, 0))).await;
    table.push(("staged gc references", work));
    assert_eq!(removed.expect("gc"), 1, "only the unreferenced batch goes");

    let appended = crate::internal::store(&daemon).run(|writer| {
        transcript_work::reset();
        let ordinal = writer.internal(|tx| {
            let thread_id = thread_name(0);
            let ordinal = tx.transcripts().max_ordinal(&thread_id).expect("newest") + 1;
            tx.put(v1::TranscriptItem {
                r#ref: Some(reference("transcript", "item-appended")),
                thread_id,
                ordinal,
                ..Default::default()
            });
            Ok(ordinal)
        });
        (ordinal, transcript_work::take())
    });
    let (ordinal, work) = appended.await.expect("writer job");
    table.push(("append one row", work));
    assert_eq!(ordinal.expect("append").expect("accepted"), hot_rows + 1);

    daemon.shutdown();
    table
}

/// Runs [`measure`] on its own thread, so a hang fails the test instead of stalling the suite.
fn measured(rows: u64) -> Vec<Row> {
    let (done, result) = channel();
    let worker = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .thread_keep_alive(DEADLINE)
            .build()
            .expect("runtime");
        let _ = done.send(runtime.block_on(measure(rows)));
    });
    match result.recv_timeout(DEADLINE) {
        Ok(table) => table,
        Err(RecvTimeoutError::Timeout) => panic!("{rows} rows did not finish in {DEADLINE:?}"),
        Err(RecvTimeoutError::Disconnected) => {
            std::panic::resume_unwind(worker.join().expect_err("the worker panicked"))
        }
    }
}

const fn work(rows_visited: u64, rows_counted: u64, rows_decoded: u64) -> Work {
    Work {
        rows_visited,
        rows_counted,
        rows_decoded,
    }
}

/// The exact work of every operation, whatever the number of rows stored.
fn expected() -> Vec<Row> {
    let page = u64::from(PAGE);
    vec![
        ("boot", work(0, 0, 0)),
        ("list newest page", work(page + 1, 0, page + 1)),
        ("list older page", work(page + 1, 0, page + 1)),
        ("markers of one thread", work(MARKERS, MARKERS, MARKERS)),
        ("cross-read tail", work(page + 2, 0, page + 1)),
        (
            "cross-read tail behind empty rows",
            work(page + 2 + SILENT_RUN, 0, page + 1 + SILENT_RUN),
        ),
        ("import scope of one thread", work(2, 0, 0)),
        ("artifact link", work(1, 0, 1)),
        ("staged gc references", work(1, 0, 0)),
        ("append one row", work(1, 0, 0)),
    ]
}

#[test]
fn transcript_work_at_1k_and_100k_rows() {
    println!("| operation | rows stored | visited | counted | decoded |");
    let tables = [SMALL, LARGE].map(|rows| (rows, measured(rows)));
    for (rows, table) in &tables {
        for (name, work) in table {
            println!(
                "| {name} | {rows} | {} | {} | {} |",
                work.rows_visited, work.rows_counted, work.rows_decoded
            );
        }
    }
    for (rows, table) in tables {
        assert_eq!(table, expected(), "{rows} rows stored");
    }
}
