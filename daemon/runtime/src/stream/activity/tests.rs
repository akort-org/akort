mod host;

use std::collections::BTreeSet;

use akort_daemon_authz::authz::ActorKind;
use akort_proto::v1::ActivityAudience::{HostReaders, Owner, Principal};
use akort_proto::v1::event::Change;
use prost::Message;

use super::*;
use crate::event_scope::{ACTIVITY_FLOOR_KEY, EventScope};
use crate::storage::{EventPage, read_events, set_meta};
use host::{AGENT, Host, PROJECT, Seen, THREAD, ids, row};

/// Commits `rows`, then deletes them, and asserts that each of [`Host::viewers`] sees exactly its `expected` in the list, live, in replay and as deletions.
async fn assert_seen_four_ways(rows: Vec<v1::ActivityEvent>, expected: [BTreeSet<String>; 5]) {
    let host = Host::open().await;
    let all = rows.iter().map(Entity::key).collect();
    let start = host.daemon.head();
    let mut open = Vec::new();
    for ((who, viewer), expected) in host.viewers().into_iter().zip(expected) {
        let (live, before) = host
            .subscribe(&viewer, "activity", host.target(), None)
            .await;
        assert_eq!(before, Seen::default(), "{who}");
        open.push((who, viewer, live, expected));
    }

    host.put(rows).await;
    let written = host.daemon.head();
    for (who, viewer, live, expected) in &mut open {
        let as_rows = Seen::rows(expected);
        assert_eq!(live.until(written).await, as_rows, "{who}: live");
        let listed = host.listed(viewer, host.target()).await;
        assert_eq!(&listed, expected, "{who}: list");
        let (_replay, replayed) = host
            .subscribe(viewer, "activity", host.target(), Some(start))
            .await;
        assert_eq!(replayed, as_rows, "{who}: replay");
    }

    host.remove(all).await;
    let removed = host.daemon.head();
    for (who, viewer, live, expected) in &mut open {
        let as_deletions = Seen::deleted(expected);
        assert_eq!(
            live.until(removed).await,
            as_deletions,
            "{who}: live deletion"
        );
        let (_replay, replayed) = host
            .subscribe(viewer, "activity", host.target(), Some(written))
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
            rows: expected.clone(),
            deleted: expected,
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
