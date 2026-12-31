use akort_proto::v1;
use prost::Message;
use rusqlite::params;

use super::*;
use crate::clock::ts;
use crate::process::ProcfsHost;
use crate::resources::Launch;
use crate::resources::keeper::tests::fakes::{FakeHost, Rig};

const ATTEMPT: &str = "0198c0de-0000-7000-8000-000000000001";

fn grant(rig: &Rig, id: &str, at: DateTime<Utc>) {
    let lease = v1::Lease {
        acquired_at: Some(ts(at)),
        ..Default::default()
    };
    rig.host
        .sql
        .lock()
        .execute(
            "INSERT INTO entities (kind, id, body, updated_cursor) VALUES ('leases', ?1, ?2, 1)",
            params![id, lease.encode_to_vec()],
        )
        .unwrap();
}

fn release(rig: &Rig, id: &str) {
    let sql = rig.host.sql.lock();
    sql.execute("DELETE FROM entities WHERE id = ?1", [id])
        .unwrap();
}

fn put(rig: &Rig, row: &ScopeRow) {
    rows::insert(&rig.host.sql.lock(), row).unwrap();
}

fn row(id: &str, kind: ScopeKind, started_at: DateTime<Utc>) -> ScopeRow {
    let placed = kind == ScopeKind::Session;
    ScopeRow {
        launch_id: id.to_owned(),
        kind,
        project_id: "p".to_owned(),
        agent_id: Some("p-1".to_owned()),
        attempt_id: None,
        generation: None,
        index: None,
        unit: placed.then(|| format!("{id}.scope")),
        boot_id: ProcfsHost::boot_id(),
        started_at,
        ended_at: None,
    }
}

async fn verify(rig: &Rig, generation: u64, index: u32) -> String {
    let permit = rig
        .resources
        .permit(Launch::Verify {
            project_id: "p".to_owned(),
            attempt_id: ATTEMPT.to_owned(),
            generation,
            index,
        })
        .await
        .unwrap();
    let attempt = Uuid::parse_str(ATTEMPT).unwrap();
    let unit = rig.names.verify(attempt, generation, index);
    if permit.prefix().is_some() {
        let slice = rig.names.shared_child("p");
        rig.slices.0.lock().scopes.insert(unit.clone(), slice);
    }
    permit.started();
    unit
}

#[tokio::test(start_paused = true)]
async fn t16_a_session_from_before_the_grant_is_ended_with_every_start_of_its_permit() {
    let rig = Rig::started(&[]).await;
    let permit = rig.permit("p-1").await.unwrap();
    let units = [rig.spawn("p-1").unwrap(), rig.spawn("p-1").unwrap()];
    assert_ne!(units[0], units[1]);
    let since = Utc::now() + chrono::Duration::hours(1);
    let sessions = rig.resources.sessions();
    assert!(
        matches!(sessions.end_all("p-1", since).await, ScopeEnd::Busy(_)),
        "the permit is out"
    );
    permit.started();
    let other = rig.launch("p-2").await;
    assert_eq!(sessions.end_all("p-1", since).await, ScopeEnd::Empty);
    let kernel = rig.slices.0.lock();
    assert_eq!(kernel.scopes.keys().collect::<Vec<_>>(), [&other]);
}

#[tokio::test(start_paused = true)]
async fn t16_ended_unplaced_and_in_process_rows() {
    let rig = Rig::started(&[]).await;
    let sessions = rig.resources.sessions();
    let now = Utc::now();
    let hour = chrono::Duration::hours(1);
    assert_eq!(
        sessions.end_all("p-1", now).await,
        ScopeEnd::Empty,
        "nothing ever ran"
    );
    put(
        &rig,
        &ScopeRow {
            ended_at: Some(now + hour),
            ..row("after", ScopeKind::Session, now - hour)
        },
    );
    put(
        &rig,
        &ScopeRow {
            ended_at: Some(now - hour),
            ..row("before", ScopeKind::Session, now - hour)
        },
    );
    put(&rig, &row("local", ScopeKind::InProcess, now));
    assert_eq!(sessions.end_all("p-1", now).await, ScopeEnd::Empty);
    assert_eq!(rig.slices.0.lock().ended, Vec::<String>::new());
    put(&rig, &row("outside", ScopeKind::Unplaced, now - hour));
    assert!(matches!(
        sessions.end_all("p-1", now).await,
        ScopeEnd::Unprovable(_)
    ));
}

#[tokio::test(start_paused = true)]
async fn a_scope_that_does_not_end_is_busy_and_stays_open() {
    let rig = Rig::started(&[]).await;
    let unit = rig.launch("p-1").await;
    rig.slices.0.lock().stuck.insert(unit.clone());
    let ended = rig.resources.sessions().end_all("p-1", Utc::now()).await;
    assert_eq!(ended, ScopeEnd::Busy(format!("{unit} is still running")));
    assert_eq!(rig.host.rows()[0].ended_at, None);
}

#[tokio::test(start_paused = true)]
async fn without_memory_groups_or_a_complete_record_nothing_is_proven() {
    let rig = Rig::unsupported(&[]).await;
    let ended = rig.resources.sessions().end_all("p-1", Utc::now()).await;
    assert!(matches!(ended, ScopeEnd::Unprovable(_)));

    let rig = Rig::over(Arc::default(), FakeHost::new());
    *rig.host.writes_fail.lock() = true;
    assert!(rig.start().await.is_err());
    *rig.host.writes_fail.lock() = false;
    let ended = rig.resources.sessions().end_all("p-1", Utc::now()).await;
    assert!(matches!(ended, ScopeEnd::Unprovable(_)));
}

#[tokio::test(start_paused = true)]
async fn an_attempt_ends_from_its_rows_and_from_its_folders() {
    let rig = Rig::started(&[]).await;
    assert_eq!(
        rig.resources.end_attempt(ATTEMPT).await,
        Ok(AttemptEnd::Proven),
        "nothing ran"
    );
    let first = verify(&rig, 3, 1).await;
    let tenth = verify(&rig, 3, 10).await;
    let attempt = Uuid::parse_str(ATTEMPT).unwrap();
    let planted = rig.names.verify(attempt, 1, 0);
    let slice = rig.names.own("p");
    rig.slices.0.lock().scopes.insert(planted.clone(), slice);
    let session = rig.launch("p-1").await;
    assert_eq!(
        rig.resources.end_attempt(ATTEMPT).await,
        Ok(AttemptEnd::Proven)
    );
    let ended: BTreeSet<String> = rig.slices.0.lock().ended.iter().cloned().collect();
    assert_eq!(ended, BTreeSet::from([first, tenth, planted]));
    assert!(rig.slices.0.lock().scopes.contains_key(&session));
    assert_eq!(
        rows::open_of_attempt(&rig.host.sql.lock(), ATTEMPT).unwrap(),
        []
    );
}

#[tokio::test(start_paused = true)]
async fn an_attempt_is_kept_while_a_permit_is_out_or_a_scope_stays() {
    let rig = Rig::started(&[]).await;
    let launch = Launch::Verify {
        project_id: "p".to_owned(),
        attempt_id: ATTEMPT.to_owned(),
        generation: 1,
        index: 0,
    };
    let permit = rig.resources.permit(launch).await.unwrap();
    assert!(rig.resources.end_attempt(ATTEMPT).await.is_err());
    drop(permit);
    let unit = verify(&rig, 1, 1).await;
    rig.slices.0.lock().stuck.insert(unit);
    assert!(rig.resources.end_attempt(ATTEMPT).await.is_err());
    let open = rows::open_of_attempt(&rig.host.sql.lock(), ATTEMPT).unwrap();
    assert!(open.iter().any(|row| row.index == Some(1)));
}

/// akortd restarted within one boot, and the probe came out differently.
#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn an_attempt_from_before_the_probe_changed() {
    let old = Rig::unsupported(&[]).await;
    verify(&old, 1, 0).await;
    let rig = Rig::over(Arc::default(), old.host.clone());
    rig.start().await.unwrap();
    let placed = verify(&rig, 2, 0).await;
    rig.slices.0.lock().stuck.insert(placed.clone());
    assert!(rig.resources.end_attempt(ATTEMPT).await.is_err());
    let open = || rows::open_of_attempt(&rig.host.sql.lock(), ATTEMPT).unwrap();
    assert_eq!(open().len(), 2, "the placed one decides first");
    rig.slices.0.lock().stuck.clear();
    assert_eq!(
        rig.resources.end_attempt(ATTEMPT).await,
        Ok(AttemptEnd::Unproven)
    );
    assert_eq!(open(), []);
    assert_eq!(
        rig.resources.end_attempt(ATTEMPT).await,
        Ok(AttemptEnd::Proven)
    );

    let old = Rig::started(&[]).await;
    verify(&old, 1, 0).await;
    let rig = Rig::unsupported_over(old.host.clone());
    rig.start().await.unwrap();
    verify(&rig, 2, 0).await;
    let refused = rig.resources.end_attempt(ATTEMPT).await.unwrap_err();
    assert!(refused.contains("systemd 252 is too old"), "{refused}");
    let open = rows::open_of_attempt(&rig.host.sql.lock(), ATTEMPT).unwrap();
    assert_eq!(open.len(), 2, "nothing is closed");
}

#[tokio::test(start_paused = true)]
async fn an_ended_session_is_seen_gone_and_kept_for_the_oldest_lease() {
    let rig = Rig::started(&[]).await;
    let hour = chrono::Duration::hours(1);
    grant(&rig, "old", Utc::now() - hour);
    grant(&rig, "new", Utc::now() + hour);
    let unit = rig.launch("p-1").await;
    rig.exit(&unit);
    tokio::time::sleep(Duration::from_secs(8)).await;
    rig.quiet().await;
    assert!(
        rig.host.rows()[0].ended_at.is_some(),
        "still needed for the older lease"
    );
    release(&rig, "old");
    rig.resources.ended();
    rig.quiet().await;
    assert_eq!(
        rig.host.rows(),
        [],
        "it ended before the grant of the lease that is left"
    );
}

#[tokio::test(start_paused = true)]
async fn a_lease_without_a_grant_time_keeps_every_row() {
    let rig = Rig::started(&[]).await;
    let now = Utc::now();
    put(
        &rig,
        &ScopeRow {
            ended_at: Some(now),
            ..row("a", ScopeKind::Session, now)
        },
    );
    let sql = rig.host.sql.lock();
    sql.execute(
        "INSERT INTO entities (kind, id, body, updated_cursor) VALUES ('leases', 'x', x'', 1)",
        [],
    )
    .unwrap();
    rows::prune(&sql).unwrap();
    assert_eq!(rows::of_agent(&sql, "p-1", now).unwrap().len(), 1);
}

#[test]
fn a_reboot_ends_every_row_whose_boot_is_known() {
    let host_ = FakeHost::new();
    let sql = host_.sql.lock();
    let now = Utc::now();
    for (id, boot) in [("old", Some("b1")), ("same", Some("b2")), ("unknown", None)] {
        let row = ScopeRow {
            boot_id: boot.map(str::to_owned),
            ..row(id, ScopeKind::Unplaced, now)
        };
        rows::insert(&sql, &row).unwrap();
    }
    let open = || -> BTreeSet<String> {
        let rows = rows::open(&sql).unwrap();
        rows.into_iter().map(|row| row.launch_id).collect()
    };
    rows::end_earlier_boots(&sql, None, now).unwrap();
    assert_eq!(open().len(), 3, "an unreadable boot id proves nothing");
    rows::end_earlier_boots(&sql, Some("b2"), now).unwrap();
    assert_eq!(
        open(),
        BTreeSet::from(["same".to_owned(), "unknown".to_owned()])
    );
}

#[test]
fn sessions_from_before_the_table_get_one_unplaced_row_once() {
    let host_ = FakeHost::new();
    let sql = host_.sql.lock();
    let handles = [
        ("warm", "codex", "warm", "running", None),
        ("held", "codex", "recovery_hold", "idle", None),
        (
            "shared-host",
            "opencode",
            "hibernated",
            "idle",
            Some("unix:/x"),
        ),
        ("asleep", "claude", "hibernated", "idle", None),
        ("closed", "claude", "closed", "idle", None),
        ("local", "local-v1", "warm", "running", None),
    ];
    for (agent, harness, state, marker, uri) in handles {
        sql.execute(
            "INSERT INTO session_handles (agent_id, harness_key, provider_key, account_key, state, launch_marker_state, \
             control_channel_uri) VALUES (?1, ?2, 'x', 'y', ?3, ?4, ?5)",
            params![agent, harness, state, marker, uri],
        )
        .unwrap();
    }
    rows::backfill(&sql, Some("b"), Utc::now()).unwrap();
    let agents = |rows: Vec<ScopeRow>| -> BTreeSet<String> {
        assert!(rows.iter().all(|row| row.kind == ScopeKind::Unplaced));
        rows.into_iter().filter_map(|row| row.agent_id).collect()
    };
    let wanted = ["warm", "held", "shared-host"].map(str::to_owned);
    assert_eq!(agents(rows::open(&sql).unwrap()), BTreeSet::from(wanted));
    sql.execute("DELETE FROM resource_scopes", []).unwrap();
    rows::backfill(&sql, Some("b"), Utc::now()).unwrap();
    assert_eq!(rows::open(&sql).unwrap(), [], "only once per database");
}
