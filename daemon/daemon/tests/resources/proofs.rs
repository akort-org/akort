//! Scopes that are ended to prove something: a lease's sessions, and a verify attempt after a crash.

use std::collections::BTreeSet;

use akort_daemon_containment::process::session_proof::ScopeEnd;
use akort_daemon_containment::resources::scopes::AttemptEnd;
use chrono::Utc;
use uuid::Uuid;

use super::rig::{LIMIT, Rig, gone};

/// T16 on a real kernel: a session from before the grant ends with a process that left its process group and session.
#[tokio::test(flavor = "multi_thread")]
async fn t16_a_session_from_before_the_grant_ends_with_everything_it_started() {
    let Some(mut rig) = Rig::start(&[]).await else {
        return;
    };
    let mut holder = rig.session("p-1").await;
    let left = holder.leave_behind().await;
    let mut other = rig.session("p-2").await;
    // The proof must not depend on what the akortd of the launch still knew.
    rig.restart().await;
    let granted = Utc::now();
    let sessions = rig.resources.sessions();
    let ended = tokio::time::timeout(LIMIT, sessions.end_all("p-1", granted)).await;
    assert_eq!(ended.expect("in time"), ScopeEnd::Empty);
    assert!(gone(left));
    holder.ended().await;
    assert_eq!(rig.store.open_units().len(), 1, "only p-2 is still running");
    assert_eq!(other.grow(1).await, Some(1));

    let again = tokio::time::timeout(LIMIT, sessions.end_all("p-1", Utc::now())).await;
    assert_eq!(again.expect("in time"), ScopeEnd::Empty, "nothing is left");
    rig.end(vec![other]).await;
}

/// T13 on a real kernel: after a crash, scopes of all generations are gone, with a row or without one. That recovery
/// asks for this before it touches the journal or the snapshot is tested in the verify worker.
#[tokio::test(flavor = "multi_thread")]
async fn t13_a_crashed_attempt_is_ended_in_all_generations() {
    let Some(mut rig) = Rig::start(&[]).await else {
        return;
    };
    let (attempt, other) = (Uuid::now_v7(), Uuid::now_v7());
    let mut first = rig.verify("p", attempt, 1).await;
    let left = first.leave_behind().await;
    let unit = rig.groups.0.names.verify(attempt, 2, 0);
    let unknown = rig.planted(rig.child("p"), unit).await;
    let mut bystander = rig.verify("p", other, 1).await;
    rig.restart().await;

    let id = attempt.to_string();
    let ended = tokio::time::timeout(LIMIT, rig.resources.end_attempt(&id)).await;
    assert_eq!(ended.expect("in time"), Ok(AttemptEnd::Proven));
    assert!(gone(left));
    first.ended().await;
    unknown.ended().await;
    let still = BTreeSet::from([rig.groups.0.names.verify(other, 1, 0)]);
    assert_eq!(rig.store.open_units(), still);
    assert_eq!(bystander.grow(1).await, Some(1));
    rig.end(vec![bystander]).await;
}
