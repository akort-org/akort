//! Who may see an event, and what happens when that cannot be told.

use super::*;

#[tokio::test]
async fn an_import_origin_decides_the_audience_and_an_unreadable_one_hides_the_event() {
    let host = Host::open();
    host.write(|tx| {
        for (mission, project) in [("native", "imported"), ("migrated", "imported")] {
            put_mission(tx, mission, project);
        }
        set_origin(tx, "projects", "imported", &origin("import-p", "bob"));
        set_origin(tx, "missions", "migrated", &origin("import-t", "alice"));
        tx.record_activity(failed_in("native"));
        tx.record_activity(failed_in("migrated"));
    })
    .await;
    let seen: Vec<_> = host
        .rows()
        .into_iter()
        .map(|row| {
            (
                row.audience,
                row.principal_id,
                row.owning_manifest_id.expect("an owner"),
            )
        })
        .collect();
    let readers = Some(ActivityAudience::HostReaders as i32);
    let principal = Some(ActivityAudience::Principal as i32);
    assert_eq!(
        seen,
        [
            (readers, String::new(), "import-p".to_owned()),
            (principal, "alice".to_owned(), "import-t".to_owned()),
        ]
    );

    for unreadable in ["", "{}", r#"{"import_id":"i","creator":""}"#] {
        let host = Host::open();
        host.write(move |tx| {
            put_mission(tx, "migrated", "project");
            let key = import_origin_key("missions", "migrated");
            set_meta(tx.sql(), &key, unreadable).expect("meta");
            tx.record_activity(failed_in("migrated"));
        })
        .await;
        assert_eq!(
            host.kinds(),
            [ActivityKind::EventsNotRecorded],
            "{unreadable:?}"
        );
        let stored = host.store.state.read().tables.missions.len();
        assert_eq!(stored, 1, "the transaction commits");
    }
}

fn archive_lane(tx: &mut Tx, mission_id: &str, lane_id: &str) {
    tx.internal().nodes.remove(lane_id);
    let insert = "INSERT INTO archived_plan_nodes (mission_id, node_id, milestone_id, range_ordinal, final_revision, body, archived_cursor)
         VALUES (?1, ?2, ?1, 0, 1, x'', 1)";
    let inserted = tx.sql().execute(insert, (mission_id, lane_id));
    assert_eq!(inserted.expect("archive"), 1);
}

#[tokio::test]
async fn a_pull_request_of_a_compacted_lane_stays_with_the_importer() {
    let host = Host::open();
    host.write(|tx| {
        seed_quiet(tx);
        set_origin(tx, "missions", "mission", &origin("import-t", "alice"));
    })
    .await;
    host.write(|tx| {
        archive_lane(tx, "mission", "lane");
        put_pr(tx, "good", MergeQueueState::Merged);
    })
    .await;
    let row = host.rows().pop().expect("a row");
    assert_eq!(row.known(), ActivityKind::PrMerged);
    assert_eq!(row.audience, Some(ActivityAudience::Principal as i32));
    assert_eq!(row.principal_id, "alice");
    assert_eq!(row.mission_id.as_deref(), Some("mission"));
    assert_eq!(row.owning_manifest_id.as_deref(), Some("import-t"));
}

#[tokio::test]
async fn an_event_whose_thread_cannot_be_told_is_lost_not_shown() {
    type Change = fn(&mut Tx);
    let unknown: [(&str, Change); 7] = [
        ("a lane nobody knows", |tx| {
            tx.internal().nodes.remove("lane");
            put_pr(tx, "good", MergeQueueState::Merged);
        }),
        ("a lane of two threads", |tx| {
            archive_lane(tx, "mission", "lane");
            archive_lane(tx, "other", "lane");
            put_pr(tx, "good", MergeQueueState::Merged);
        }),
        ("a lane without a thread", |tx| {
            tx.internal()
                .nodes
                .insert("lane".into(), NodeMeta::default());
            put_pr(tx, "good", MergeQueueState::Merged);
        }),
        ("a failed agent", |tx| {
            tx.internal().agents.remove("root");
            set_state(tx, "root", AgentState::Failed);
        }),
        ("a route event", |tx| {
            tx.internal().agents.remove("root");
            put_route(tx, "route", RouteEventKind::Stopped);
        }),
        ("a route event that names no agent", |tx| {
            tx.put(v1::RouteEvent {
                r#ref: Some(tx.make_ref("route_events", "route", 1)),
                kind: Some(RouteEventKind::Stopped as i32),
                ..Default::default()
            });
        }),
        ("a wave of an unknown lead", |tx| {
            tx.record_activity(ActivityDraft {
                agent_id: Some("nobody".into()),
                ..ActivityDraft::new(ActivityKind::WaveFinished, ActivitySeverity::Success)
            });
        }),
    ];
    for (what, change) in unknown {
        let host = Host::open();
        host.write(seed_quiet).await;
        host.write(change).await;
        assert_eq!(host.kinds(), [ActivityKind::EventsNotRecorded], "{what}");
    }

    let host = Host::open();
    host.write(seed_quiet).await;
    host.write(|tx| {
        let mut pr = tx.get::<v1::PullRequest>("good").cloned().expect("pr");
        pr.lane_id.clear();
        pr.queue_state = Some(MergeQueueState::Merged as i32);
        tx.put(pr);
    })
    .await;
    let row = host.rows().pop().expect("a row");
    let seen = (row.known(), row.audience, row.mission_id);
    let readers = Some(ActivityAudience::HostReaders as i32);
    assert_eq!(
        seen,
        (ActivityKind::PrMerged, readers, None),
        "no lane at all"
    );
}
