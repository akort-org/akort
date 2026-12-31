//! Boot settlement tests for "Thread finished" after a crash.

use super::*;
use crate::hibernation::{Hibernator, Reconciled};
use crate::memory::FakeSampler;
use crate::pool::{FakeAdapter, RuntimeClass, SessionKey, SessionLaunch};
use crate::process::{Liveness, ProcessHost};
use crate::state::{ActiveAttempt, AttemptKey, AttemptKind, AttemptPhase};

pub(super) struct ExitedHost;
impl ProcessHost for ExitedHost {
    fn inspect(&self, _pid: u32, _start_identity: &str) -> Liveness {
        Liveness::Exited
    }
}

pub(super) fn open_attempt_seed(session_gen: i64, bind_token: String) -> ActiveAttempt {
    ActiveAttempt {
        intent_key: "seed:root:boot".into(),
        turn_id: "turn-boot".into(),
        turn_generation: 1,
        kind: AttemptKind::Seed,
        key: AttemptKey {
            harness_key: "claude".into(),
            provider_key: "anthropic".into(),
            account_key: "acct-1".into(),
        },
        session_gen,
        session_bind_token: bind_token,
        pin_generation: PIN_GEN,
        phase: AttemptPhase::Accepted {
            provider_turn_id: Some("pt-seed".into()),
        },
    }
}

#[tokio::test]
async fn turn_cut_off_by_crash_and_settled_at_boot_gives_none() {
    let rig = FinishedRig::new("fin-boot-settle").await;
    let key = SessionKey {
        agent_id: ROOT.into(),
        harness_key: "claude".into(),
        provider_key: "anthropic".into(),
        account_key: "acct-1".into(),
    };
    let adapter = Arc::new(FakeAdapter::new(
        "claude",
        RuntimeClass::PerSessionSubprocess,
    ));
    let launch = SessionLaunch {
        external_session_id: "ext-boot-1".into(),
        pid: Some(42_000),
        start_identity: Some("boot-proc".into()),
        control_channel_uri: None,
        process_group_token: None,
        session_bind_token: "bind-boot-1".into(),
    };
    let k = key.clone();
    crate::session_store::write(&rig.daemon, move |tx| {
        put_root_pin(tx, "claude", "claude-sonnet");
        let handle = crate::session_store::create_warm(tx, &k, &launch, 0)?;
        crate::session_store::put_session_process(tx, &k, &launch, handle.session_gen);
        let meta = tx.internal().agents.get_mut(ROOT).expect("root meta");
        *meta = agent_meta("turn-boot", 1, false);
        meta.active_attempt = Some(open_attempt_seed(
            handle.session_gen,
            launch.session_bind_token,
        ));
        crate::mission::set_agent_state(tx, ROOT, v1::AgentState::Running)
            .map_err(|rej| crate::session_store::StoreError::Corrupt(format!("{rej:?}")))
    })
    .await
    .expect("seed boot turn");
    let hibernator = Hibernator::new(
        rig.daemon.clone(),
        Arc::new(FakeSampler::new(10.0)),
        ts::clock(),
        Arc::new(ExitedHost),
    )
    .with_adapter("claude", adapter);
    assert_eq!(
        hibernator.reconcile_on_boot().await.expect("reconcile"),
        vec![(key, Reconciled::SeedSettledInterrupted)]
    );
    rig.assert_root_waiting_settled();
    assert_eq!(rig.finished(), 0);
}
