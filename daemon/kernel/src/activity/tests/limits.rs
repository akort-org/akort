//! What a transaction and the journal hold at most, and what is said about the rest.

use std::sync::Mutex;

use akort_proto::{
    MAX_ACTIVITY_DRAFTS_PER_BUCKET, MAX_ACTIVITY_DRAFTS_PER_TX, MAX_ACTIVITY_ROW_BYTES,
};
use prost::Message;

use super::*;
use crate::activity::collector::Bucket;

#[tokio::test]
async fn one_bucket_that_overflows_keeps_an_exact_count() {
    let host = Host::open();
    host.write(|tx| {
        put_mission(tx, "mission", "project");
        for n in 0..500 {
            let id = format!("agent-{n:03}");
            put_agent(tx, &id, "mission", None, AgentState::Running);
        }
    })
    .await;
    host.write(|tx| {
        for n in 0..500 {
            set_state(tx, &format!("agent-{n:03}"), AgentState::Failed);
        }
    })
    .await;
    let counts: Vec<u32> = host.rows().iter().map(|row| row.count).collect();
    assert_eq!(counts.len(), MAX_ACTIVITY_DRAFTS_PER_BUCKET);
    assert_eq!(counts.iter().sum::<u32>(), 500);
}

#[tokio::test]
async fn buckets_never_mix() {
    let host = Host::open();
    host.write(|tx| {
        for n in 0..20 {
            let (import, creator) = [("import-a", "alice"), ("import-b", "bob")][n % 2];
            put_mission(tx, &format!("mission-{n:02}"), "project");
            let id = format!("mission-{n:02}");
            set_origin(tx, "missions", &id, &origin(import, creator));
        }
        for _ in 0..40 {
            for n in 0..20 {
                let failed = failed_in(&format!("mission-{n:02}"));
                tx.record_activity(ActivityDraft {
                    severity: ActivitySeverity::Warning,
                    ..failed.clone()
                });
                tx.record_activity(failed);
            }
        }
        for n in 0..20 {
            tx.record_activity(ActivityDraft {
                audience: DraftAudience::Import(origin(&format!("manifest-{n:02}"), "alice")),
                ..ActivityDraft::new(ActivityKind::ImportCommitted, ActivitySeverity::Success)
            });
        }
    })
    .await;
    let mut sums: BTreeMap<Bucket, u32> = BTreeMap::new();
    for row in host.rows() {
        let is_import = row.known() == ActivityKind::ImportCommitted;
        let events = if is_import { 1 } else { 40 };
        assert!(row.count <= events, "{row:?}");
        assert_eq!(row.audience, Some(ActivityAudience::Principal as i32));
        if let Some(mission) = &row.mission_id {
            let n: usize = mission["mission-".len()..].parse().expect("a number");
            let (owner, principal) = [("import-a", "alice"), ("import-b", "bob")][n % 2];
            assert_eq!(row.owning_manifest_id.as_deref(), Some(owner));
            assert_eq!(row.principal_id, principal);
        }
        *sums.entry(Bucket::of(&row)).or_default() += row.count;
    }
    let of = |events: u32| sums.values().filter(|sum| **sum == events).count();
    assert_eq!((sums.len(), of(40), of(1)), (60, 40, 20));
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn more_buckets_than_places_are_reported_to_the_owner_and_the_log() {
    let host = Host::open();
    let log = Log::default();
    let sink = log.clone();
    let done = host.store.run(move |writer| {
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || sink.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            writer.internal(|tx| {
                for n in 0..100 {
                    tx.record_activity(failed_in(&format!("mission-{n:03}")));
                }
                Ok(())
            })
        })
    });
    let decided = done.await.expect("run").expect("no storage error");
    decided.expect("accepted");
    let mut rows = host.rows();
    let marker = rows.pop().expect("the last row");
    assert_eq!(rows.len(), MAX_ACTIVITY_DRAFTS_PER_TX);
    assert!(rows.iter().all(|row| row.count == 1));
    assert_eq!(marker.known(), ActivityKind::EventsNotRecorded);
    assert_eq!(marker.audience, Some(ActivityAudience::Owner as i32));
    assert_eq!(
        (marker.count, marker.mission_id, marker.project_id),
        (0, None, None)
    );
    let log = String::from_utf8(log.0.lock().expect("log").clone()).expect("utf-8");
    assert!(log.contains("lost=37"), "{log}");
    assert!(log.contains("\"ACTIVITY_KIND_AGENT_FAILED\": 37"), "{log}");

    let host = Host::open();
    host.write(|tx| {
        for n in 0..63 {
            let mut draft = failed_in(&format!("mission-{n:03}"));
            draft.severity = ActivitySeverity::Success;
            tx.record_activity(draft);
        }
        tx.record_activity(failed_in("late"));
    })
    .await;
    let rows = host.rows();
    let late = rows
        .iter()
        .find(|row| row.mission_id.as_deref() == Some("late"));
    assert!(late.is_some(), "a failure still gets a place");
    assert_eq!(rows.len(), 64);
}

#[test]
fn the_collector_is_bounded_after_every_push() {
    let mut collector = Collector::default();
    for n in 0..10_000_u32 {
        let severity = n.wrapping_mul(2_654_435_761) >> 30;
        collector.push(v1::ActivityEvent {
            kind: Some(ActivityKind::AgentFailed as i32),
            severity: Some(severity as i32),
            mission_id: Some(format!("mission-{}", (n * n) % (1 + n / 20))),
            ..Default::default()
        });
        assert!(collector.stored() <= MAX_ACTIVITY_DRAFTS_PER_TX, "push {n}");
    }
    let (rows, lost) = collector.finish();
    let counted: u32 = rows.iter().map(|row| row.count).sum();
    assert_eq!(counted + lost.values().sum::<u32>(), 10_000);
}

/// 80 bytes, more than a row keeps.
const LONG_DETAIL: &str =
    "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";

#[tokio::test]
async fn a_row_always_fits_and_one_that_cannot_is_skipped() {
    let host = Host::open();
    let long = |id_bytes: usize| {
        move |tx: &mut Tx| {
            let id = "i".repeat(id_bytes);
            put_mission(tx, &id, "project");
            let mut mission = tx.get::<v1::Mission>(&id).cloned().expect("mission");
            mission.title = "ü".repeat(500);
            tx.put(mission);
            put_agent(tx, "agent", &id, None, AgentState::Running);
            let mut agent = tx.get::<v1::Agent>("agent").cloned().expect("agent");
            agent.title = "ü".repeat(500);
            tx.put(agent);
            tx.record_activity(ActivityDraft {
                agent_id: Some("agent".into()),
                subject: Some(tx.make_ref("prs", &"s".repeat(100), 1)),
                subject_title: "ü".repeat(500),
                detail: LONG_DETAIL,
                ..ActivityDraft::new(ActivityKind::PrMerged, ActivitySeverity::Success)
            });
        }
    };
    host.write(long(100)).await;
    host.write(long(700)).await;
    let rows = host.rows();
    let texts = |row: &v1::ActivityEvent| {
        let titles = [&row.mission_title, &row.agent_title, &row.subject_title];
        (titles.map(String::len), row.detail.len())
    };
    assert_eq!(texts(&rows[0]), ([96; 3], 64));
    let (titles, detail) = texts(&rows[1]);
    assert_eq!((titles[0], titles[0]), (titles[1], titles[2]), "cut evenly");
    assert!(
        titles[0] < 96 && titles[0].abs_diff(detail) <= 1,
        "{titles:?} {detail}"
    );
    assert!(
        rows.iter()
            .all(|row| row.encoded_len() <= MAX_ACTIVITY_ROW_BYTES)
    );
    assert_eq!(rows[1].mission_id.as_ref().map(String::len), Some(700));

    host.write(long(1_100)).await;
    let committed = host
        .store
        .state
        .read()
        .tables
        .missions
        .contains_key(&"i".repeat(1_100));
    assert!(committed, "the transaction commits");
    assert_eq!(host.kinds()[2..], [ActivityKind::EventsNotRecorded]);
}

#[tokio::test]
async fn a_host_whose_own_id_fills_a_row_records_nothing_and_still_commits() {
    let dir = TempDir::new("journal");
    let store = open_store(&dir, &"e".repeat(2_000));
    let host = Host { store, dir };
    host.write(seed_quiet).await;
    host.write(|tx| {
        set_state(tx, "root", AgentState::Failed);
        tx.record_activity(failed_in("mission"));
    })
    .await;
    assert_eq!(host.kinds(), []);
    let state = host.store.state.read();
    let failed = state.tables.agents.get("root").and_then(agent_state);
    assert_eq!(failed, Some(AgentState::Failed), "the transaction commits");
}

#[test]
fn two_events_share_a_count_only_if_every_field_of_the_bucket_is_equal() {
    type Change = fn(&mut v1::ActivityEvent);
    let fields: [(&str, Change); 7] = [
        ("audience", |row| row.audience = Some(1)),
        ("principal", |row| row.principal_id = "bob".into()),
        ("project", |row| row.project_id = Some("other".into())),
        ("thread", |row| row.mission_id = Some("other".into())),
        ("kind", |row| row.kind = Some(1)),
        ("severity", |row| row.severity = Some(1)),
        ("owner", |row| row.owning_manifest_id = Some("other".into())),
    ];
    let base = v1::ActivityEvent {
        kind: Some(3),
        severity: Some(3),
        audience: Some(2),
        ..Default::default()
    };
    for (field, change) in fields {
        let mut other = base.clone();
        change(&mut other);
        let mut collector = Collector::default();
        for _ in 0..20 {
            collector.push(base.clone());
            collector.push(other.clone());
        }
        let (rows, lost) = collector.finish();
        assert!(lost.is_empty(), "{field}");
        let mut sums: BTreeMap<Bucket, u32> = BTreeMap::new();
        for row in &rows {
            *sums.entry(Bucket::of(row)).or_default() += row.count;
        }
        assert_eq!(sums.into_values().collect::<Vec<_>>(), [20, 20], "{field}");
    }
}
