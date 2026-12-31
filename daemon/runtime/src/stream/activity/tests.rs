mod host;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use akort_daemon_authz::authz::ActorKind;
use akort_daemon_kernel::activity::{ActivityDraft, DraftAudience};
use akort_daemon_kernel::import_scope::{ImportOrigin, encode_import_origin, import_origin_key};
use akort_proto::v1::ActivityAudience::{HostReaders, Owner, Principal};
use akort_proto::v1::event::Change;
use prost::Message;

use super::*;
use crate::event_scope::{ACTIVITY_FLOOR_KEY, EventScope};
use crate::storage::Tx;
use crate::storage::{EventPage, read_events, set_meta};
use host::{AGENT, Counts, Host, PROJECT, Seen, THREAD, counts, ids, row};

/// [`assert_written_seen_four_ways`] for given `rows` and a target of the whole host.
async fn assert_seen_four_ways(rows: Vec<v1::ActivityEvent>, expected: [Counts; 5]) {
    let write = |tx: &mut Tx| rows.into_iter().for_each(|row| tx.put(row));
    assert_written_seen_four_ways(None, write, |_| expected).await;
}

/// Commits `write`, then deletes its rows, and asserts that each of [`Host::viewers`] sees within `thread` exactly what `expected` makes of them, in the list, live, in replay and as deletions.
async fn assert_written_seen_four_ways(
    thread: Option<&str>,
    write: impl FnOnce(&mut Tx) + Send + 'static,
    expected: impl FnOnce(&[v1::ActivityEvent]) -> [Counts; 5],
) {
    let host = Host::open().await;
    let mut target = host.target();
    target.mission_id = thread.map(str::to_owned);
    let start = host.daemon.head();
    let mut open = Vec::new();
    for (who, viewer) in host.viewers() {
        let (live, before) = host
            .subscribe(&viewer, "activity", target.clone(), None)
            .await;
        assert_eq!(before, Seen::default(), "{who}");
        open.push((who, viewer, live));
    }

    host.write(write).await;
    let written = host.daemon.head();
    let rows = host.rows();
    let all = rows.iter().map(Entity::key).collect();
    let mut open: Vec<_> = open.into_iter().zip(expected(&rows)).collect();
    for ((who, viewer, live), expected) in &mut open {
        let as_rows = Seen::rows(expected);
        assert_eq!(live.until(written).await, as_rows, "{who}: live");
        let listed = host.listed(viewer, target.clone()).await;
        assert_eq!(&listed, expected, "{who}: list");
        let (_replay, replayed) = host
            .subscribe(viewer, "activity", target.clone(), Some(start))
            .await;
        assert_eq!(replayed, as_rows, "{who}: replay");
    }

    host.remove(all).await;
    let removed = host.daemon.head();
    for ((who, viewer, live), expected) in &mut open {
        let as_deletions = Seen::deleted(expected);
        assert_eq!(
            live.until(removed).await,
            as_deletions,
            "{who}: live deletion"
        );
        let (_replay, replayed) = host
            .subscribe(viewer, "activity", target.clone(), Some(written))
            .await;
        assert_eq!(replayed, as_deletions, "{who}: replayed deletion");
    }
}

#[tokio::test]
async fn list_live_replay_and_deletion_agree_for_every_viewer_and_audience() {
    let rows = vec![
        row("owner", Some(Owner)),
        row("principal", Some(Principal)),
        row("host", Some(HostReaders)),
    ];
    let expected = [
        ids(&["host", "owner", "principal"]),
        ids(&["host", "principal"]),
        ids(&["host"]),
        ids(&[]),
        ids(&[]),
    ];
    assert_seen_four_ways(rows, expected).await;
}

#[tokio::test]
async fn a_row_without_an_audience_reaches_only_the_owner() {
    let expected = [ids(&["bare"]), ids(&[]), ids(&[]), ids(&[]), ids(&[])];
    assert_seen_four_ways(vec![row("bare", None)], expected).await;
}

#[tokio::test]
async fn a_stored_scope_without_an_audience_reaches_only_the_owner_whatever_the_row_says() {
    let host = Host::open().await;
    let start = host.daemon.head();
    host.put(vec![row("row", Some(HostReaders))]).await;
    host.remove(vec!["row".into()]).await;
    let (env, epoch) = (
        host.daemon.environment_id().to_owned(),
        host.daemon.stream_epoch().to_owned(),
    );
    host.write(move |tx| {
        let logged = || match read_events(tx.sql(), &env, &epoch, start, u64::MAX >> 1, 16) {
            Ok(EventPage::Events(events)) => events,
            other => panic!("unreadable log: {other:?}"),
        };
        for (cursor, _, mut scope) in logged() {
            assert_eq!(scope.audience.take(), Some(HostReaders as i32));
            let update = "UPDATE event_log SET scope = ?1 WHERE cursor = ?2";
            let changed = tx
                .sql()
                .execute(update, (scope.encode_to_vec(), cursor as i64));
            assert_eq!(changed.expect("clear the stored audience"), 1);
        }
        let events = logged();
        assert_eq!(events.len(), 2, "the row and its deletion");
        assert!(events.iter().all(|(_, _, scope)| scope.audience.is_none()));
        let Some(Change::Activity(row)) = &events[0].1.change else {
            panic!("the row comes first: {events:?}");
        };
        assert_eq!(row.audience, Some(HostReaders as i32), "the body keeps it");
    })
    .await;
    for (who, viewer) in host.viewers() {
        let expected = if who == "owner" {
            ids(&["row"])
        } else {
            ids(&[])
        };
        let (_replay, replayed) = host
            .subscribe(&viewer, "activity", host.target(), Some(start))
            .await;
        let both = Seen {
            deleted: expected.keys().cloned().collect(),
            rows: expected,
        };
        assert_eq!(replayed, both, "{who}");
    }
}

#[tokio::test]
async fn an_unreadable_audience_or_principal_fails_closed() {
    let host = Host::open().await;
    let scope = |audience: Option<i32>, principal: Option<&str>| EventScope {
        audience,
        principal_id: principal.map(str::to_owned),
        ..Default::default()
    };
    for closed in [
        scope(None, Some("alice")),
        scope(Some(99), Some("alice")),
        scope(Some(Principal as i32), None),
        scope(Some(Principal as i32), Some("")),
    ] {
        for (who, viewer) in host.viewers() {
            let visible = row_visible_to(&viewer, "row", &closed);
            assert_eq!(visible, who == "owner", "{who}: {closed:?}");
        }
        assert!(!row_visible_to(
            &Actor::device("", "nameless"),
            "row",
            &closed
        ));
    }
}

#[tokio::test]
async fn an_interest_that_names_an_agent_thread_id_or_node_or_everything_gets_no_rows() {
    let host = Host::open().await;
    let owner = Actor::owner();
    let start = host.daemon.head();
    let target = |set: fn(&mut v1::Target)| {
        let mut target = host.target();
        set(&mut target);
        target
    };
    let hidden = [
        ("agent", target(|t| t.entity_id = Some(AGENT.into()))),
        ("row id", target(|t| t.entity_id = Some("row".into()))),
        (
            "thread id",
            target(|t| t.thread_id = Some("thread-agent-1".into())),
        ),
        ("node", target(|t| t.node_id = Some("node-1".into()))),
        (
            "another thread",
            target(|t| t.mission_id = Some("mission-2".into())),
        ),
        (
            "another project",
            target(|t| t.project_id = Some("project-2".into())),
        ),
    ];
    let shown = [
        ("thread", target(|t| t.mission_id = Some(THREAD.into()))),
        ("project", target(|t| t.project_id = Some(PROJECT.into()))),
    ];
    let hidden = hidden.into_iter().map(|case| (case, ids(&[])));
    let shown = shown.into_iter().map(|case| (case, ids(&["row"])));
    let mut targeted = Vec::new();
    for ((what, target), expected) in hidden.chain(shown) {
        let (live, _) = host
            .subscribe(&owner, "activity", target.clone(), None)
            .await;
        targeted.push((what, target, live, expected));
    }

    host.put(vec![row("row", Some(HostReaders))]).await;
    let written = host.daemon.head();
    for (what, target, live, expected) in &mut targeted {
        let as_rows = Seen::rows(expected);
        assert_eq!(live.until(written).await, as_rows, "{what}: live");
        let listed = host.listed(&owner, target.clone()).await;
        assert_eq!(&listed, expected, "{what}: list");
        let (_replay, replayed) = host
            .subscribe(&owner, "activity", target.clone(), Some(start))
            .await;
        assert_eq!(replayed, as_rows, "{what}: replay");
    }

    let mut open = Vec::new();
    for collection in ["*", "", "agents"] {
        let (live, seen) = host
            .subscribe(&owner, collection, host.target(), Some(start))
            .await;
        assert_eq!(seen, Seen::default(), "{collection:?}: replay");
        open.push((collection, live));
    }
    host.remove(vec!["row".into()]).await;
    let removed = host.daemon.head();
    for (what, target, live, expected) in &mut targeted {
        let as_deletions = Seen::deleted(expected);
        assert_eq!(
            live.until(removed).await,
            as_deletions,
            "{what}: live deletion"
        );
        let (_replay, replayed) = host
            .subscribe(&owner, "activity", target.clone(), Some(written))
            .await;
        assert_eq!(replayed, as_deletions, "{what}: replayed deletion");
    }
    host.put(vec![row("later", Some(HostReaders))]).await;
    for (collection, mut live) in open {
        let seen = live.until(host.daemon.head()).await;
        assert_eq!(seen, Seen::default(), "{collection:?}: live");
    }
}

#[tokio::test]
async fn the_response_carries_the_head_and_the_floor_and_refuses_an_unreadable_one() {
    let host = Host::open().await;
    let owner = Actor::owner();
    host.put(vec![row("row", Some(Owner))]).await;
    let read = || journal(&host.daemon, &owner, Some(host.target()));
    let first = read().await.expect("journal");
    assert_eq!(first.evicted_through, 0, "nothing was ever evicted");
    let at = first.at.expect("cursor");
    assert_eq!(at.cursor, host.daemon.head());
    assert_eq!(at.stream_epoch, host.daemon.stream_epoch());

    for (stored, floor) in [("41", Some(41)), ("forty", None), ("-1", None), ("", None)] {
        host.write(move |tx| set_meta(tx.sql(), ACTIVITY_FLOOR_KEY, stored).expect("meta"))
            .await;
        let read = read().await.map(|journal| journal.evicted_through);
        assert_eq!(read.ok(), floor, "{stored:?}");
    }
}

#[tokio::test]
async fn only_a_caller_with_host_access_learns_that_a_target_is_elsewhere() {
    let host = Host::open().await;
    let elsewhere = v1::Target {
        environment_id: "elsewhere".into(),
        ..Default::default()
    };
    for (who, viewer) in host.viewers() {
        let answer = journal(&host.daemon, &viewer, Some(elsewhere.clone())).await;
        let refused = answer.expect_err("refused");
        if matches!(viewer.kind, ActorKind::Owner | ActorKind::Device) {
            assert_eq!(refused.code(), tonic::Code::NotFound, "{who}");
            continue;
        }
        let here = journal(&host.daemon, &viewer, Some(host.target())).await;
        let here = here.expect_err("refused");
        assert_eq!(refused.code(), tonic::Code::PermissionDenied, "{who}");
        assert_eq!(
            (refused.code(), refused.message()),
            (here.code(), here.message()),
            "{who}"
        );
    }
}

fn draft(
    kind: v1::ActivityKind,
    severity: v1::ActivitySeverity,
    mission_id: Option<String>,
) -> ActivityDraft {
    ActivityDraft {
        mission_id,
        ..ActivityDraft::new(kind, severity)
    }
}

/// What each viewer gets of `rows` within `thread`, whose counts must add up to exactly its own `events`.
fn visible_with_events(
    rows: &[v1::ActivityEvent],
    thread: Option<&str>,
    events: [u32; 5],
) -> [Counts; 5] {
    let principals = [None, Some("alice"), Some("bob")];
    let mut visible: [Counts; 5] = Default::default();
    for (at, principal) in principals.into_iter().enumerate() {
        let of_viewer = rows.iter().filter(|row| {
            let is_in_target = thread.is_none() || row.mission_id.as_deref() == thread;
            is_in_target
                && principal.is_none_or(|principal| {
                    row.audience == Some(HostReaders as i32)
                        || row.audience == Some(Principal as i32) && row.principal_id == principal
                })
        });
        let of_viewer: Vec<_> = of_viewer.collect();
        let counted: u32 = of_viewer.iter().map(|row| row.count).sum();
        assert_eq!(counted, events[at], "viewer {at} in {thread:?}");
        visible[at] = counts(of_viewer);
    }
    assert_eq!(events[3..], [0, 0], "an agent and a bridge see nothing");
    visible
}

/// 40 events in each of two severities in 20 threads, half of them alice's and half bob's, and 20 imports of alice.
fn record_sixty_buckets(tx: &mut Tx) {
    use v1::{ActivityKind as Kind, ActivitySeverity as Severity};
    let origin = |import_id: String, creator: &str| ImportOrigin {
        import_id,
        creator: creator.into(),
    };
    let thread = |n: usize| format!("thread-{n:02}");
    for n in 0..20 {
        let creator = ["alice", "bob"][n % 2];
        let value = encode_import_origin(&origin(format!("import-{creator}"), creator));
        let key = import_origin_key("missions", &thread(n));
        set_meta(tx.sql(), &key, &value.expect("encode")).expect("meta");
    }
    for _ in 0..40 {
        for n in 0..20 {
            for severity in [Severity::Error, Severity::Warning] {
                tx.record_activity(draft(Kind::AgentFailed, severity, Some(thread(n))));
            }
        }
    }
    for n in 0..20 {
        tx.record_activity(ActivityDraft {
            audience: DraftAudience::Import(origin(format!("manifest-{n:02}"), "alice")),
            ..draft(Kind::ImportCommitted, Severity::Success, None)
        });
    }
}

#[tokio::test]
async fn no_viewer_gets_a_count_that_covers_an_event_of_another() {
    for (thread, events) in [
        (None, [1_620, 820, 800, 0, 0]),
        (Some("thread-00"), [80, 80, 0, 0, 0]),
        (Some("thread-01"), [80, 0, 80, 0, 0]),
    ] {
        let expected = |rows: &[_]| visible_with_events(rows, thread, events);
        assert_written_seen_four_ways(thread, record_sixty_buckets, expected).await;
    }
}

#[tokio::test]
async fn lost_events_are_told_to_the_owner_alone() {
    let write = |tx: &mut Tx| {
        for n in 0..100 {
            let thread = Some(format!("thread-{n:03}"));
            let (kind, severity) = (v1::ActivityKind::AgentFailed, v1::ActivitySeverity::Error);
            tx.record_activity(draft(kind, severity, thread));
        }
    };
    for (thread, events, seen) in [
        (None, [63, 63, 63, 0, 0], [64, 63, 63, 0, 0]),
        (Some("thread-000"), [1, 1, 1, 0, 0], [1, 1, 1, 0, 0]),
    ] {
        let expected = |rows: &[_]| {
            let visible = visible_with_events(rows, thread, events);
            assert_eq!(visible.each_ref().map(Counts::len), seen, "{thread:?}");
            visible
        };
        assert_written_seen_four_ways(thread, write, expected).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_response_is_one_cut_while_rows_are_written_and_evicted() {
    let host = Arc::new(Host::open().await);
    let stop = Arc::new(AtomicBool::new(false));
    let writer = tokio::spawn({
        let (host, stop) = (host.clone(), stop.clone());
        async move {
            while !stop.load(Ordering::Relaxed) {
                host.write(|tx| {
                    for n in 0..50 {
                        let (kind, severity) =
                            (v1::ActivityKind::AgentFailed, v1::ActivitySeverity::Error);
                        tx.record_activity(draft(kind, severity, Some(format!("thread-{n}"))));
                    }
                })
                .await;
            }
        }
    });
    let read = async {
        let (mut full, mut floors) = (0, BTreeSet::new());
        let mut calls = 0;
        while calls < 1_000 || floors.len() < 10 {
            let answer = journal(&host.daemon, &Actor::owner(), Some(host.target())).await;
            let answer = answer.expect("journal");
            let at = answer.at.expect("cursor").cursor;
            for row in &answer.rows {
                let id = row.key();
                let cursor: u64 = id[..20].parse().expect("a cursor");
                assert!(cursor > answer.evicted_through && cursor <= at, "{id}");
            }
            assert!(answer.rows.len() <= MAX_ACTIVITY_ROWS);
            if full > 0 {
                assert_eq!(
                    answer.rows.len(),
                    MAX_ACTIVITY_ROWS,
                    "once full, always full"
                );
            }
            full += usize::from(answer.rows.len() == MAX_ACTIVITY_ROWS);
            floors.insert(answer.evicted_through);
            calls += 1;
        }
        full
    };
    let done = tokio::time::timeout(Duration::from_secs(50), read).await;
    stop.store(true, Ordering::Relaxed);
    let joined = tokio::time::timeout(Duration::from_secs(10), writer).await;
    joined
        .expect("the writer stops in time")
        .expect("the writer");
    let full = done.expect("1,000 responses, over several evictions, in time");
    assert!(full > 0, "a response held a full journal");
}

#[tokio::test]
async fn a_full_journal_of_the_largest_rows_fits_in_one_response() {
    let host = Host::open().await;
    let rows = (0..MAX_ACTIVITY_ROWS).map(|n| {
        let mut row = row(&format!("{n:020}-{}", "u".repeat(32)), Some(Owner));
        while row.encoded_len() < MAX_ACTIVITY_ROW_BYTES {
            row.detail.push('d');
        }
        assert_eq!(row.encoded_len(), MAX_ACTIVITY_ROW_BYTES);
        row
    });
    host.put(rows.collect()).await;
    let answer = journal(&host.daemon, &Actor::owner(), Some(host.target())).await;
    let answer = answer.expect("journal");
    assert_eq!(answer.rows.len(), MAX_ACTIVITY_ROWS);
    assert!(answer.encoded_len() < 1 << 20, "{}", answer.encoded_len());
}
