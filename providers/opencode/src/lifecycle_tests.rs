use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::json;

use super::*;
use crate::home_tests::{LiveMockBackend, TestEnv, launch_session, session_key, write_auth};
use akort_providers::launch_env::ENV_CHECKOUT_FENCE;

const BOUND: Duration = Duration::from_secs(20);
const STAMP: AccountStamp = AccountStamp {
    generation: 4,
    credential_epoch: 2,
};

struct Rig {
    env: TestEnv,
    backend: Arc<LiveMockBackend>,
    app: OpenCodeServe,
    key: SessionKey,
}

impl Rig {
    async fn new(name: &str) -> Self {
        let env = TestEnv::new(name);
        env.register_auth("acct", br#"{"openai":{"type":"api","key":"sk"}}"#)
            .await;
        let backend = Arc::new(LiveMockBackend::new());
        let app = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend.clone());
        let key = session_key("agent-1", "acct");
        Self {
            env,
            backend,
            app,
            key,
        }
    }

    /// Another daemon on the same state, with nothing in memory.
    fn restarted(&self) -> OpenCodeServe {
        OpenCodeServe::with_backend(self.env.cfg(BTreeMap::new()), self.backend.clone())
    }

    fn spec(&self, fence: Option<&str>) -> LaunchSpec {
        let mut spec = self.env.spec();
        spec.account = Some(STAMP);
        if let Some(fence) = fence {
            spec.env.insert(ENV_CHECKOUT_FENCE.into(), fence.into());
        }
        spec
    }

    async fn open(&self) -> (SessionBinding, SessionLaunch) {
        let spec = self.spec(None);
        let prepared = self.app.prepare(&self.key, &spec).await.unwrap();
        let binding = SessionBinding::fresh(prepared);
        let launch = self.app.spawn(&self.key, &spec, &binding).await.unwrap();
        (binding, launch)
    }

    async fn pid(&self, uri: &str) -> HostPid {
        self.app.launcher().connect(uri).await.unwrap().pid.clone()
    }
}

#[tokio::test]
async fn t20_terminate_ends_the_host_with_its_last_session_and_the_unbind_stays_proven() {
    let rig = Rig::new("opencode-t20").await;
    let (first, first_launch) = rig.open().await;
    let (second, second_launch) = rig.open().await;
    let uri = first.control_channel_uri.as_deref().unwrap();
    assert_eq!(second.control_channel_uri.as_deref(), Some(uri));
    let pid = rig.pid(uri).await;

    let ended = rig.app.terminate(&first_launch).await;
    assert_eq!(ended, Ok(TerminateOutcome::NotRunning));
    assert!(rig.backend.is_alive(&pid), "a session is still open");
    let ended = rig.app.terminate(&second_launch).await;
    assert_eq!(ended, Ok(TerminateOutcome::NotRunning));
    assert!(!rig.backend.is_alive(&pid));

    for app in [&rig.app, &rig.restarted()] {
        for (binding, launch) in [(&first, &first_launch), (&second, &second_launch)] {
            let refused = app.reattach(&rig.key, binding).await;
            assert_eq!(refused, Err(ReattachRefused::Absent));
            let again = app.terminate(launch).await;
            assert_eq!(again, Ok(TerminateOutcome::NotRunning));
        }
    }
    let other = SessionBinding {
        session_gen: first.session_gen + 1,
        ..first
    };
    let refused = rig.app.reattach(&rig.key, &other).await;
    assert_eq!(refused, Err(ReattachRefused::Mismatch));
}

#[tokio::test]
async fn t20_a_detached_terminate_ends_the_host_and_only_a_dead_one_is_proven_gone() {
    let rig = Rig::new("opencode-t20-detached").await;
    let (binding, launch) = rig.open().await;
    let uri = binding.control_channel_uri.as_deref().unwrap();
    let pid = rig.pid(uri).await;
    let fresh = rig.restarted();
    assert_eq!(fresh.launcher().proven_gone(uri).await, Ok(false));
    rig.backend.mark_unknown(pid.pid);
    assert_eq!(fresh.launcher().proven_gone(uri).await, Ok(false));
    let ended = fresh.terminate(&launch).await;
    assert!(ended.is_err(), "nothing proves the unbind: {ended:?}");

    let rig = Rig::new("opencode-t20-detached-live").await;
    let (binding, launch) = rig.open().await;
    let uri = binding.control_channel_uri.as_deref().unwrap();
    let pid = rig.pid(uri).await;
    let fresh = rig.restarted();
    let ended = fresh.terminate(&launch).await;
    assert_eq!(ended, Ok(TerminateOutcome::NotRunning));
    assert!(!rig.backend.is_alive(&pid));
    assert_eq!(fresh.launcher().proven_gone(uri).await, Ok(true));
    let unknown = fresh.launcher().proven_gone("http://127.0.0.1:1#nobody");
    assert!(unknown.await.is_err());
}

#[tokio::test]
async fn a_failed_stop_keeps_the_unbind_and_the_accounts_next_launch_tries_again() {
    let rig = Rig::new("opencode-leftover").await;
    let (binding, launch) = rig.open().await;
    let pid = rig
        .pid(binding.control_channel_uri.as_deref().unwrap())
        .await;
    rig.backend.fail_next_stops(1);
    let ended = rig.app.terminate(&launch).await;
    assert_eq!(ended, Ok(TerminateOutcome::Unbound));
    assert!(rig.backend.is_alive(&pid));
    let refused = rig.app.reattach(&rig.key, &binding).await;
    assert_eq!(refused, Err(ReattachRefused::Absent));

    let other = session_key("agent-2", "acct");
    launch_session(&rig.restarted(), &other, &rig.spec(None))
        .await
        .unwrap();
    assert!(!rig.backend.is_alive(&pid));
}

#[tokio::test]
async fn t66_a_launch_given_up_after_prepare_ends_the_host_after_the_grace_period() {
    let rig = Rig::new("opencode-t66-grace").await;
    rig.app
        .supervisor()
        .set_release_grace(Duration::from_millis(50));
    let spec = rig.spec(None);
    let prepared = rig.app.prepare(&rig.key, &spec).await.unwrap();
    let pid = rig
        .pid(prepared.control_channel_uri.as_deref().unwrap())
        .await;
    drop(spec);
    let ended = async {
        while rig.backend.is_alive(&pid) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(BOUND, ended)
        .await
        .expect("the host ends with its grace period");
}

#[tokio::test]
async fn t66_a_spawn_within_the_grace_period_works_and_a_second_launch_keeps_the_host() {
    let rig = Rig::new("opencode-t66-spawn").await;
    let prepared = rig.app.prepare(&rig.key, &rig.spec(None)).await.unwrap();
    let binding = SessionBinding::fresh(prepared);
    let launch = rig
        .app
        .spawn(&rig.key, &rig.spec(None), &binding)
        .await
        .unwrap();
    let (second, second_launch) = rig.open().await;
    assert_eq!(second.control_channel_uri, binding.control_channel_uri);
    let pid = rig
        .pid(binding.control_channel_uri.as_deref().unwrap())
        .await;
    rig.app.terminate(&launch).await.unwrap();
    assert!(rig.backend.is_alive(&pid));
    rig.app.terminate(&second_launch).await.unwrap();
    assert!(!rig.backend.is_alive(&pid));
}

#[tokio::test]
async fn a_refused_launch_does_not_keep_the_host_busy() {
    let rig = Rig::new("opencode-refused").await;
    let spec = rig.spec(None);
    let prepared = rig.app.prepare(&rig.key, &spec).await.unwrap();
    let binding = SessionBinding::fresh(prepared);
    let pid = rig
        .pid(binding.control_channel_uri.as_deref().unwrap())
        .await;
    let refused = rig.app.resume(&rig.key, &spec, "ses_other", &binding).await;
    assert!(
        matches!(refused, Err(PoolError::LaunchRefused(_))),
        "{refused:?}"
    );
    assert!(!rig.backend.is_alive(&pid));
    let refused = rig.app.reattach(&rig.key, &binding).await;
    assert_eq!(refused, Err(ReattachRefused::Absent));
}

#[tokio::test]
async fn t38_a_host_on_other_folders_is_replaced_when_idle_and_refused_when_busy() {
    let rig = Rig::new("opencode-t38").await;
    let slot = rig.app.host_slot(&rig.key);
    let idle = async |spec: &LaunchSpec| {
        rig.app.stage(&slot, &rig.key, spec).unwrap();
        let host = rig.app.supervisor().ensure(&slot).await.unwrap();
        host.control_channel_uri.clone()
    };
    let launched = async |spec: &LaunchSpec| {
        let host = rig.app.host_for_launch(&rig.key, spec).await;
        host.map(|host| host.control_channel_uri.clone())
    };
    let first = idle(&rig.spec(Some("agent-1:1"))).await;
    let first_pid = rig.pid(&first).await;
    let same = rig.spec(Some("agent-1:1"));
    assert_eq!(launched(&same).await, Ok(first.clone()));

    // The first launch still holds its reservation.
    let next = rig.spec(Some("agent-1:2"));
    let refused = launched(&next).await;
    assert!(
        matches!(&refused, Err(PoolError::LaunchRefused(reason)) if reason.contains("agent-1:2")),
        "{refused:?}"
    );
    assert!(rig.backend.is_alive(&first_pid));

    assert_eq!(rig.app.supervisor().remove(&slot).await, Ok(true));
    let old = idle(&rig.spec(Some("agent-1:1"))).await;
    let old_pid = rig.pid(&old).await;
    let new = launched(&next).await.unwrap();
    assert_ne!(new, old);
    assert!(!rig.backend.is_alive(&old_pid));

    // Without a fence, the same path with another folder behind it.
    assert_eq!(rig.app.supervisor().remove(&slot).await, Ok(true));
    let unfenced = idle(&rig.spec(None)).await;
    std::fs::rename(&rig.env.wt, rig.env.root.join("moved")).unwrap();
    std::fs::create_dir(&rig.env.wt).unwrap();
    let spec = rig.spec(None);
    assert_ne!(launched(&spec).await, Ok(unfenced));
}

#[tokio::test]
async fn attachments_and_account_come_from_the_host_record_after_a_restart() {
    let rig = Rig::new("opencode-record").await;
    let (_, hidden) = rig.open().await;
    assert!(rig.app.attachments_readable(&hidden).is_err());
    rig.app.terminate(&hidden).await.unwrap();

    rig.backend.set_unsandboxed();
    let (_, launch) = rig.open().await;
    for app in [&rig.app, &rig.restarted()] {
        assert_eq!(app.attachments_readable(&launch), Ok(()));
        assert_eq!(app.launched_account(&launch), Some(STAMP));
    }
    let unknown = SessionLaunch {
        control_channel_uri: Some("http://127.0.0.1:1#nobody".into()),
        ..launch
    };
    assert_eq!(
        rig.app.attachments_readable(&unknown),
        Err("restart this agent to open attachments".into())
    );
    assert_eq!(rig.app.launched_account(&unknown), None);
}

#[tokio::test]
async fn t19_a_free_launch_is_refused_once_somebody_signed_in_to_its_home() {
    let rig = Rig::new("opencode-t19-launch").await;
    let home = rig.env.register_auth("opencode-free", b"{}").await;
    let key = session_key("agent-1", "opencode-free");
    let spec = rig.spec(None);
    let launch = launch_session(&rig.app, &key, &spec).await.unwrap();
    rig.app.terminate(&launch).await.unwrap();
    write_auth(&home, br#"{"openai":{"type":"api","key":"sk"}}"#);
    let refused = rig.app.prepare(&key, &rig.spec(None)).await;
    assert!(
        matches!(&refused, Err(PoolError::LaunchRefused(reason)) if reason.contains("free models")),
        "{refused:?}"
    );
}

/// Shared hosts that never start; only what is decided before the start counts.
struct SharedBackend(AtomicBool);

impl ServeBackend for SharedBackend {
    fn start<'a>(
        &'a self,
        _: &'a Path,
        _: u16,
        _: &'a str,
        _: &'a BTreeMap<String, String>,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async { Err(PoolError::Launch("reached the start".into())) })
    }

    fn unsandboxed(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    fn identify(&self, _: u32) -> Option<HostPid> {
        None
    }

    fn is_alive(&self, _: &HostPid) -> bool {
        false
    }

    fn liveness(&self, _: &HostPid) -> Liveness {
        Liveness::Exited
    }

    fn stop<'a>(&'a self, _: &'a HostPid) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn t37_a_sandboxed_shared_host_refuses_one_agents_folders_and_the_free_account_its_login() {
    let env = TestEnv::new("opencode-t37-shared");
    for account in ["acct", "opencode-free"] {
        env.register_auth(account, br#"{"openai":{"type":"api","key":"sk"}}"#)
            .await;
    }
    let backend = Arc::new(SharedBackend(AtomicBool::new(false)));
    let app = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend.clone());
    let mut spec = env.spec();
    let plain = app.prepare(&session_key("agent-1", "acct"), &spec).await;
    assert_eq!(plain, Err(PoolError::Launch("reached the start".into())));
    let key = session_key("agent-1", "opencode-free");
    let free = app.prepare(&key, &spec).await;
    assert!(
        matches!(&free, Err(PoolError::LaunchRefused(reason)) if reason.contains("free models")),
        "{free:?}"
    );

    spec.env
        .insert(ENV_CHECKOUT_RW_DIRS.into(), json!([env.user]).to_string());
    let refused = app.prepare(&session_key("agent-1", "acct"), &spec).await;
    assert!(
        matches!(&refused, Err(PoolError::LaunchRefused(reason)) if reason.contains("shared by several agents")),
        "{refused:?}"
    );
    backend.0.store(true, Ordering::SeqCst);
    let open = app.prepare(&session_key("agent-1", "acct"), &spec).await;
    assert_eq!(open, Err(PoolError::Launch("reached the start".into())));
}
