//! When the holder's sandboxes or the session scopes prove a lease free, and T54 (a), (b): when they must not.

use akort_daemon_containment::process::cgroup;
use akort_daemon_containment::process::session_proof::ScopeEnd;
use akort_daemon_kernel::session::LaunchMarker;
use akort_daemon_kernel::state::HeldSandboxes;

use super::lease_rig::{Rig, session};
use super::*;

const HOLDER: &str = "agent-holder";

async fn holder_rig(name: &str) -> Rig {
    let rig = Rig::open(name, false).await;
    rig.agent(HOLDER).await;
    rig
}

#[tokio::test]
async fn a_covered_session_releases_the_lease_once_its_sandbox_is_gone() {
    let rig = holder_rig("lease-proof-covered").await;
    rig.running(HOLDER, 100, Some(101)).await;
    let (lease_id, fence) = rig.grant(HOLDER).await;
    let HeldSandboxes::Known(inits) = rig.scope(&lease_id).sandboxes else {
        panic!("covered: {:?}", rig.scope(&lease_id));
    };
    assert_eq!(inits.iter().map(|init| init.pid).collect::<Vec<_>>(), [101]);
    rig.revoke(&lease_id, fence).await;
    rig.host.refuse_signals(101);
    rig.drain().await;
    rig.drain().await;
    assert!(rig.held(&lease_id), "the sandbox's init still runs");
    rig.host.exit(101);
    rig.drain().await;
    assert!(!rig.held(&lease_id));
    assert_promoted(&rig.daemon);
    assert!(rig.markers().is_empty(), "nobody is asked");
    assert!(rig.scopes.asked.lock().unwrap().is_empty());
    shutdown(rig.daemon.clone());
}

#[tokio::test]
async fn a_cli_that_crashed_still_leaves_its_sandbox_to_end() {
    let rig = holder_rig("lease-proof-crashed").await;
    rig.running(HOLDER, 100, Some(101)).await;
    let (lease_id, fence) = rig.grant(HOLDER).await;
    rig.host.exit(100);
    rig.revoke(&lease_id, fence).await;
    rig.drain().await;
    assert_eq!(rig.host.killed(), vec![101], "found at the grant");
    rig.drain().await;
    assert!(!rig.held(&lease_id));
    shutdown(rig.daemon.clone());
}

#[tokio::test]
async fn an_agent_that_never_ran_releases_without_a_person() {
    let rig = holder_rig("lease-proof-never-ran").await;
    let (lease_id, fence) = rig.grant(HOLDER).await;
    assert_eq!(
        rig.scope(&lease_id).sandboxes,
        HeldSandboxes::Known(Vec::new())
    );
    rig.revoke(&lease_id, fence).await;
    rig.drain().await;
    assert!(!rig.held(&lease_id));
    shutdown(rig.daemon.clone());
}

/// What runs behind the holder when it takes the lease, or happens while it holds it.
#[derive(Debug, Clone, Copy)]
enum Gap {
    LiveWithoutRow,
    HibernatedWithoutRow,
    BesideACoveredSession,
    LaunchInFlight,
    Uncontained,
    BackgroundCommand,
    RelaunchedOutside,
    RelaunchedIntoTheScope,
}

const GAPS: [Gap; 8] = [
    Gap::LiveWithoutRow,
    Gap::HibernatedWithoutRow,
    Gap::BesideACoveredSession,
    Gap::LaunchInFlight,
    Gap::Uncontained,
    Gap::BackgroundCommand,
    Gap::RelaunchedOutside,
    Gap::RelaunchedIntoTheScope,
];

/// The holder's lease with `gap`, and its fence.
async fn granted(rig: &Rig, gap: Gap) -> (String, u64) {
    let open_code = |state| session(HOLDER, "opencode", state);
    match gap {
        Gap::LiveWithoutRow => rig.session(open_code(HandleState::Warm)).await,
        Gap::HibernatedWithoutRow => rig.session(open_code(HandleState::Hibernated)).await,
        Gap::BesideACoveredSession => {
            rig.running(HOLDER, 100, Some(101)).await;
            rig.session(open_code(HandleState::Warm)).await;
        }
        Gap::LaunchInFlight => {
            let mut launching = open_code(HandleState::Resuming);
            launching.launch_marker = LaunchMarker::Spawning;
            rig.session(launching).await;
        }
        Gap::Uncontained => rig.running(HOLDER, 100, None).await,
        Gap::BackgroundCommand => {
            rig.running(HOLDER, 100, Some(101)).await;
            rig.host.spawn(300, None);
            register(&rig.daemon, "proc-bg", HOLDER, 300, 300, ids::ENV_LOCAL).await;
        }
        Gap::RelaunchedOutside | Gap::RelaunchedIntoTheScope => {
            rig.running(HOLDER, 100, Some(101)).await;
        }
    }
    let granted = rig.grant(HOLDER).await;
    match gap {
        Gap::RelaunchedOutside => rig.write(|tx| cgroup::uncover_agent(tx, HOLDER)).await,
        Gap::RelaunchedIntoTheScope => {
            rig.write(|tx| {
                cgroup::reserve(tx, HOLDER, "attempt-2", true);
            })
            .await;
        }
        _ => {}
    }
    assert_eq!(
        rig.scope(&granted.0).sandboxes,
        HeldSandboxes::Incomplete,
        "{gap:?}"
    );
    granted
}

/// Drains until nothing is left to retry.
async fn settle(rig: &Rig) {
    for _ in 0..4 {
        if rig.drain().await.retries_pending == 0 {
            return;
        }
    }
    panic!("the revocation never settled");
}

#[tokio::test]
async fn a_session_the_grant_could_not_cover_leaves_the_lease_to_a_person() {
    for gap in GAPS {
        let rig = holder_rig("lease-proof-gap").await;
        let (lease_id, fence) = granted(&rig, gap).await;
        let fence = rig.revoke(&lease_id, fence).await;
        settle(&rig).await;
        assert!(rig.held(&lease_id), "{gap:?}");
        assert!(
            holder_lease(&rig.daemon, RIG, "agent-rev-next").is_none(),
            "{gap:?}"
        );
        let markers = rig.markers();
        assert_eq!(markers.len(), 1, "{gap:?}: {markers:?}");
        assert!(
            markers[0].contains(&format!("session of {HOLDER}")),
            "{gap:?}: {markers:?}"
        );
        assert_accepted(&force(&rig.daemon, &lease_id, fence, false).await);
        settle(&rig).await;
        assert_eq!(
            rig.markers().len(),
            1,
            "a rearm does not tell again: {gap:?}"
        );
        rig.confirm(&lease_id, fence).await;
        shutdown(rig.daemon.clone());
    }
}

#[tokio::test]
async fn session_scopes_release_what_the_sandboxes_cannot() {
    for gap in GAPS {
        let rig = holder_rig("lease-proof-scopes").await;
        let (lease_id, fence) = granted(&rig, gap).await;
        let answers = [ScopeEnd::Busy("still ending".into()), ScopeEnd::Empty];
        rig.scopes.answers.lock().unwrap().extend(answers);
        rig.revoke(&lease_id, fence).await;
        settle(&rig).await;
        assert!(!rig.held(&lease_id), "{gap:?}");
        assert_promoted(&rig.daemon);
        assert_eq!(
            *rig.scopes.asked.lock().unwrap(),
            [HOLDER, HOLDER],
            "retried after Busy, and only the grant's agent: {gap:?}"
        );
        assert!(rig.markers().is_empty(), "{gap:?}");
        shutdown(rig.daemon.clone());
    }
}

#[tokio::test]
async fn an_unprovable_answer_keeps_the_lease_and_says_why() {
    let rig = holder_rig("lease-proof-unprovable").await;
    let (lease_id, fence) = granted(&rig, Gap::LiveWithoutRow).await;
    let why = ScopeEnd::Unprovable("a host ran outside".into());
    rig.scopes.answers.lock().unwrap().push_back(why);
    rig.revoke(&lease_id, fence).await;
    settle(&rig).await;
    assert!(rig.held(&lease_id));
    assert!(rig.markers()[0].contains("a host ran outside"));
    shutdown(rig.daemon.clone());
}
