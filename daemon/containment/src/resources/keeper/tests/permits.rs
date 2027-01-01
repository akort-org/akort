//! What a permit leaves behind: started, unused, failed half way, or with its caller gone.

use super::fakes::FakeHost;
use super::*;
use crate::resources::scopes::ScopeKind;

fn verify(index: u32) -> Launch {
    Launch::Verify {
        project_id: "p".to_owned(),
        attempt_id: "0198c0de-0000-7000-8000-000000000001".to_owned(),
        generation: 1,
        index,
    }
}

fn verify_rows(rig: &Rig) -> usize {
    let sql = rig.host.sql.lock();
    rows::open_of_attempt(&sql, "0198c0de-0000-7000-8000-000000000001")
        .unwrap()
        .len()
}

/// No permit, no row, no placement entry.
async fn assert_nothing_left(rig: &Rig, agent: &str) {
    rig.quiet().await;
    assert_eq!(rig.host.rows(), []);
    assert!(rig.resources.placements().take(agent).is_err());
    assert_eq!(rig.resources.keeper.ledger.undecided(), BTreeSet::new());
}

#[tokio::test(start_paused = true)]
async fn the_row_is_committed_before_the_launch_and_stays_after_it() {
    let rig = Rig::started(&[]).await;
    assert!(
        rig.resources.placements().take("p-1").is_err(),
        "no permit is out"
    );
    let permit = rig.permit("p-1").await.unwrap();
    let row = rig.host.rows().remove(0);
    let unit = rig.spawn("p-1").unwrap();
    permit.started();
    rig.quiet().await;
    assert_eq!(rig.host.rows(), std::slice::from_ref(&row));
    assert_eq!(
        (row.kind, row.unit.as_deref()),
        (ScopeKind::Session, Some(unit.as_str()))
    );
    assert_eq!(row.boot_id, ProcfsHost::boot_id());
    assert!(rig.resources.placements().take("p-1").is_err());
}

#[tokio::test(start_paused = true)]
async fn a_started_step_that_took_nothing_leaves_no_row() {
    let rig = Rig::started(&[]).await;
    rig.permit("p-1").await.unwrap().started();
    assert_nothing_left(&rig, "p-1").await;
}

#[tokio::test(start_paused = true)]
async fn an_unused_permit_leaves_no_row() {
    let rig = Rig::started(&[]).await;
    drop(rig.permit("p-1").await.unwrap());
    assert_nothing_left(&rig, "p-1").await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_step_that_took_a_prefix_keeps_its_row_until_no_scope_can_appear() {
    let rig = Rig::started(&[]).await;
    let permit = rig.permit("p-1").await.unwrap();
    let _prefix = rig.resources.placements().take("p-1").unwrap();
    drop(permit);
    rig.resources.ended();
    rig.quiet().await;
    assert_eq!(rig.host.rows().len(), 1);
    assert_eq!(rig.host.rows()[0].ended_at, None);
    tokio::time::sleep(SETTLE + Duration::from_secs(2)).await;
    rig.quiet().await;
    assert_eq!(rig.host.rows(), [], "gone, and no lease asks for it");
}

#[tokio::test(start_paused = true)]
async fn verify_and_in_process_rows_depend_on_started_alone() {
    let rig = Rig::started(&[]).await;
    drop(rig.resources.permit(verify(0)).await.unwrap());
    rig.quiet().await;
    assert_eq!(verify_rows(&rig), 0);
    let permit = rig.resources.permit(verify(1)).await.unwrap();
    assert!(permit.prefix().is_some());
    permit.started();
    rig.quiet().await;
    assert_eq!(verify_rows(&rig), 1);

    let local = || Launch::InProcess {
        agent_id: "p-1".to_owned(),
    };
    drop(rig.resources.permit(local()).await.unwrap());
    rig.quiet().await;
    assert_eq!(rig.host.rows(), []);
    let permit = rig.resources.permit(local()).await.unwrap();
    assert!(permit.prefix().is_none());
    permit.started();
    rig.quiet().await;
    let row = rig.host.rows().remove(0);
    assert_eq!(row.kind, ScopeKind::InProcess);
    assert!(row.ended_at.is_some(), "it left no process");
}

#[tokio::test(start_paused = true)]
async fn a_caller_that_goes_away_while_its_row_is_written_leaks_nothing() {
    let rig = Rig::started(&[]).await;
    rig.host.hold_writes();
    let gone = tokio::time::timeout(Duration::from_secs(1), rig.permit("p-1")).await;
    assert!(gone.is_err());
    rig.host.release_writes();
    assert_nothing_left(&rig, "p-1").await;
    rig.launch("p-1").await;
}

#[tokio::test(start_paused = true)]
async fn a_caller_that_goes_away_at_any_poll_leaks_nothing() {
    for polls in 0..12 {
        let rig = Rig::started(&[]).await;
        {
            let mut permit = Box::pin(rig.permit("p-1"));
            for _ in 0..polls {
                let step = std::future::poll_fn(|cx| {
                    std::task::Poll::Ready(permit.as_mut().poll(cx).is_ready())
                });
                if step.await {
                    break;
                }
                tokio::task::yield_now().await;
            }
        }
        assert_nothing_left(&rig, "p-1").await;
    }
}

#[tokio::test(start_paused = true)]
async fn launches_of_one_agent_queue_and_a_queued_caller_may_go_away() {
    let rig = Rig::started(&[]).await;
    let first = rig.permit("p-1").await.unwrap();
    let gone = tokio::time::timeout(Duration::from_secs(1), rig.permit("p-1")).await;
    assert!(gone.is_err(), "one at a time");
    let (second, ()) = tokio::join!(rig.permit("p-1"), async {
        rig.quiet().await;
        drop(first);
    });
    drop(second.unwrap());
    assert_nothing_left(&rig, "p-1").await;
}

#[tokio::test(start_paused = true)]
async fn a_row_that_cannot_be_written_refuses_the_launch() {
    let rig = Rig::started(&[]).await;
    *rig.host.writes_fail.lock() = true;
    let refused = rig.permit("p-1").await.unwrap_err().to_string();
    assert!(refused.contains("the disk is full"), "{refused}");
    *rig.host.writes_fail.lock() = false;
    assert_nothing_left(&rig, "p-1").await;
}

#[tokio::test(start_paused = true)]
async fn unknown_projects_and_a_keeper_that_did_not_start_refuse() {
    let rig = Rig::started(&[]).await;
    rig.host.without_project.lock().insert("p-1".to_owned());
    assert_eq!(
        rig.permit("p-1").await.unwrap_err(),
        PermitError::ProjectUnknown
    );
    let early = Rig::over(Arc::default(), FakeHost::new());
    assert!(matches!(
        early.permit("p-1").await,
        Err(PermitError::Refused(_))
    ));
}

#[tokio::test(start_paused = true)]
async fn without_memory_groups_a_limit_refuses_and_the_rest_is_recorded_once() {
    let rig = Rig::unsupported(&[("p", 26)]).await;
    let refused = rig.permit("p-1").await.unwrap_err().to_string();
    assert!(refused.contains("systemd 252 is too old"), "{refused}");
    for _ in 0..3 {
        let permit = rig.permit("q-1").await.unwrap();
        assert_eq!(rig.spawn("q-1"), None);
        permit.started();
        rig.quiet().await;
    }
    // A step that launched nothing leaves the one row alone.
    rig.permit("q-1").await.unwrap().started();
    rig.quiet().await;
    let rows = rig.host.rows();
    if ProcfsHost::boot_id().is_some() {
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].kind, ScopeKind::Unplaced);
    } else {
        assert_eq!(rows, []);
    }
}

#[tokio::test(start_paused = true)]
async fn a_bad_attempt_id_is_refused() {
    let rig = Rig::started(&[]).await;
    let bad = Launch::Verify {
        project_id: "p".to_owned(),
        attempt_id: "nine".to_owned(),
        generation: 1,
        index: 0,
    };
    let refused = rig.resources.permit(bad).await.unwrap_err().to_string();
    assert!(refused.contains("nine"), "{refused}");
}
