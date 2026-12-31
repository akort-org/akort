//! Fakes for leases that are released by proof or move to another owner: sandboxes, lease scopes and session scopes.

use std::collections::{BTreeSet, VecDeque};

use akort_daemon_containment::process::cgroup::{
    Created, ProcsFd, Removal, RemovalFuture, ScopeFs,
};
use akort_daemon_containment::process::lane_adopted;
use akort_daemon_containment::process::revocation::Effects;
use akort_daemon_containment::process::session_proof::{ScopeEnd, ScopeEndFuture, SessionScopes};
use akort_daemon_kernel::session::{LaunchMarker, SessionHandle, SessionKey, SessionLaunch};
use akort_daemon_kernel::state::{LeaseScope, ScopeParent};
use akort_daemon_kernel::storage::Tx;
use akort_daemon_supervisor::process_effects::drain_effects;
use chrono::{DateTime, Utc};

use super::*;

pub fn agent(tx: &Tx, id: &str) -> v1::Agent {
    v1::Agent {
        r#ref: Some(tx.make_ref("agents", id, 1)),
        thread_id: format!("thread-{id}"),
        title: id.to_owned(),
        state: Some(v1::AgentState::Running as i32),
        execution_environment_id: ids::ENV_LOCAL.to_owned(),
        ..Default::default()
    }
}

pub fn session(agent: &str, harness: &str, state: HandleState) -> SessionHandle {
    let launch_marker = match state {
        HandleState::Warm => LaunchMarker::Running,
        _ => LaunchMarker::Idle,
    };
    SessionHandle {
        key: SessionKey {
            agent_id: agent.into(),
            harness_key: harness.into(),
            provider_key: "provider".into(),
            account_key: format!("{harness}-acct"),
        },
        external_session_id: Some("ext".into()),
        state,
        process_gen: 1,
        session_gen: 1,
        resume_attempt_id: None,
        launch_marker,
        control_channel_uri: None,
        process_group_token: None,
        session_bind_token: None,
        last_delivered_ordinal: 0,
        last_activity_ms: 0,
        checkpoint_ref: None,
    }
}

/// Processes by pid with the sandbox init each one started; a signal ends exactly the one it names.
#[derive(Default)]
pub struct Host {
    procs: Mutex<BTreeSet<u32>>,
    inits: Mutex<BTreeMap<u32, u32>>,
    stubborn: Mutex<BTreeSet<u32>>,
    pub killed: Mutex<Vec<u32>>,
}

/// Every fake process's start is its own pid.
fn start(pid: u32) -> String {
    format!("procfs:{pid}")
}

impl Host {
    pub fn spawn(&self, pid: u32, init: Option<u32>) {
        self.procs.lock().unwrap().insert(pid);
        if let Some(init) = init {
            self.procs.lock().unwrap().insert(init);
            self.inits.lock().unwrap().insert(pid, init);
        }
    }

    pub fn exit(&self, pid: u32) {
        self.procs.lock().unwrap().remove(&pid);
    }

    /// Signals to `pid` fail from now on.
    pub fn refuse_signals(&self, pid: u32) {
        self.stubborn.lock().unwrap().insert(pid);
    }

    pub fn runs(&self, pid: u32) -> bool {
        self.procs.lock().unwrap().contains(&pid)
    }

    pub fn killed(&self) -> Vec<u32> {
        self.killed.lock().unwrap().clone()
    }
}

impl ProcessHost for Host {
    fn inspect(&self, pid: u32, start_identity: &str) -> Liveness {
        assert_eq!(start_identity, start(pid));
        if self.runs(pid) {
            Liveness::Alive
        } else {
            Liveness::Exited
        }
    }

    fn sandbox_init(&self, pid: u32, start_identity: &str) -> Option<(u32, String)> {
        assert_eq!(start_identity, start(pid));
        let init = self.inits.lock().unwrap().get(&pid).copied()?;
        self.runs(init).then(|| (init, start(init)))
    }
}

impl ProcessSignaler for Host {
    fn kill(&self, pid: u32, _start_identity: &str) -> SignalOutcome {
        if self.stubborn.lock().unwrap().contains(&pid) {
            return SignalOutcome::Failed("EPERM".into());
        }
        self.killed.lock().unwrap().push(pid);
        self.exit(pid);
        SignalOutcome::Signaled
    }
}

/// Lease scopes in memory, and the answers the session scopes give in turn.
#[derive(Default)]
pub struct Scopes {
    present: Mutex<BTreeSet<String>>,
    populated: Mutex<BTreeSet<String>>,
    /// Scopes ended with `cgroup.kill`.
    pub ended: Mutex<Vec<String>>,
    pub answers: Mutex<VecDeque<ScopeEnd>>,
    /// The agents `end_all` was asked about.
    pub asked: Mutex<Vec<String>>,
    undelegated: bool,
}

const PARENT: ScopeParent = ScopeParent { dev: 7, ino: 42 };

impl Scopes {
    pub fn present(&self, scope_id: &str) -> bool {
        self.present.lock().unwrap().contains(scope_id)
    }

    pub fn populate(&self, scope_id: &str, populated: bool) {
        let mut scopes = self.populated.lock().unwrap();
        if populated {
            scopes.insert(scope_id.to_owned());
        } else {
            scopes.remove(scope_id);
        }
    }

    pub fn nothing_ended(&self) -> bool {
        self.ended.lock().unwrap().is_empty() && self.asked.lock().unwrap().is_empty()
    }
}

impl ScopeFs for Scopes {
    fn create(&self, scope_id: &str) -> Result<Created, String> {
        if self.undelegated {
            return Err("undelegated".into());
        }
        let preexisting = !self.present.lock().unwrap().insert(scope_id.to_owned());
        Ok(Created {
            parent: PARENT,
            preexisting,
        })
    }

    fn remove<'a>(&'a self, _parent: &'a ScopeParent, scope_id: &'a str) -> RemovalFuture<'a> {
        Box::pin(async move {
            self.ended.lock().unwrap().push(scope_id.to_owned());
            self.present.lock().unwrap().remove(scope_id);
            Removal::Gone
        })
    }

    fn remove_if_empty(&self, _parent: &ScopeParent, scope_id: &str) -> Removal {
        if self.populated.lock().unwrap().contains(scope_id) {
            return Removal::Busy;
        }
        self.present.lock().unwrap().remove(scope_id);
        Removal::Gone
    }

    fn sessions(&self) -> &dyn SessionScopes {
        self
    }

    fn open_procs(&self, _parent: &ScopeParent, _scope_id: &str) -> std::io::Result<ProcsFd> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

impl SessionScopes for Scopes {
    fn end_all<'a>(&'a self, agent_id: &'a str, _since: DateTime<Utc>) -> ScopeEndFuture<'a> {
        Box::pin(async move {
            self.asked.lock().unwrap().push(agent_id.to_owned());
            let next = self.answers.lock().unwrap().pop_front();
            next.unwrap_or_else(|| ScopeEnd::Unprovable("no session scopes".into()))
        })
    }
}

pub struct Rig {
    pub daemon: Arc<AkortDaemon>,
    pub host: Host,
    pub scopes: Arc<Scopes>,
    authority: Arc<dyn ScopeFs>,
    _dir: TestDir,
}

impl Rig {
    /// A daemon with a delegated scope subtree, or without one as every shipped setup runs.
    pub async fn open(name: &str, delegated: bool) -> Self {
        let dir = TestDir::new(name);
        let daemon = open_seeded(&dir, clock());
        assert_accepted(&declare(&daemon, RIG, 1).await);
        let scopes = Arc::new(Scopes {
            undelegated: !delegated,
            ..Default::default()
        });
        Self {
            daemon,
            host: Host::default(),
            authority: scopes.clone(),
            scopes,
            _dir: dir,
        }
    }

    pub async fn write(&self, write: impl FnOnce(&mut Tx) + Send + 'static) {
        self.daemon
            .host(move |tx| {
                write(tx);
                Ok(())
            })
            .await
            .expect("host tx")
            .expect("accepted");
    }

    /// An agent without any session.
    pub async fn agent(&self, id: &str) {
        let id = id.to_owned();
        self.write(move |tx| {
            let agent = agent(tx, &id);
            tx.put(agent);
        })
        .await;
    }

    pub async fn session(&self, handle: SessionHandle) {
        self.write(move |tx| session_store::put_handle(tx, &handle).expect("put session"))
            .await;
    }

    /// A warm session with a process row, as Claude has; `init` is the sandbox it runs in.
    pub async fn running(&self, agent: &str, pid: u32, init: Option<u32>) {
        self.host.spawn(pid, init);
        let handle = session(agent, "claude", HandleState::Warm);
        self.write(move |tx| {
            session_store::put_handle(tx, &handle).expect("put session");
            let launch = SessionLaunch {
                pid: Some(pid),
                start_identity: Some(start(pid)),
                external_session_id: "ext".into(),
                control_channel_uri: None,
                session_bind_token: String::new(),
                process_group_token: None,
            };
            session_store::put_session_process(tx, &handle.key, &launch, 1);
        })
        .await;
    }

    /// `holder` takes the rig and the worker handles the grant.
    pub async fn grant(&self, holder: &str) -> (String, u64) {
        let granted = lease_ref(&acquire(&self.daemon, RIG, holder, None, "").await);
        self.drain().await;
        granted
    }

    /// Queues a waiter, then takes the lease back; returns the new fence.
    pub async fn revoke(&self, lease_id: &str, fence: u64) -> u64 {
        let phase = Some(v1::LeasePhase::Verify);
        let node = ids::NODE_MOBILE_BUNDLE;
        acquire(&self.daemon, RIG, "agent-rev-next", phase, node).await;
        let forced = force(&self.daemon, lease_id, fence, false).await;
        assert_accepted(&forced);
        forced.revision
    }

    pub async fn drain(&self) -> DrainReport {
        let effects = Effects {
            host: &self.host,
            signaler: &self.host,
            scopes: &self.authority,
        };
        let drained = drain_effects(&self.daemon, effects, true).await;
        drained.expect("drain process effects")
    }

    /// The writes of `AdoptAgent`: the owner changes, the revision does not.
    pub async fn adopt(&self, lane: &str, owner: &str) {
        let (lane, owner) = (lane.to_owned(), owner.to_owned());
        self.write(move |tx| {
            let mut node = tx.get::<v1::PlanNode>(&lane).cloned().expect("lane");
            if node.owner != owner {
                node.owner = owner;
                tx.put(node);
                lane_adopted(tx, &lane);
            }
        })
        .await;
    }

    pub fn scope(&self, lease_id: &str) -> LeaseScope {
        let scope = |s: &akort_daemon_kernel::state::DaemonState| {
            s.internal.lease_scopes.get(lease_id).cloned()
        };
        self.daemon.read(scope).expect("lease scope")
    }

    pub fn held(&self, lease_id: &str) -> bool {
        lease(&self.daemon, lease_id).is_some()
    }

    /// The markers that ask a person to release a lease.
    pub fn markers(&self) -> Vec<String> {
        agent_transcripts(&self.daemon)
            .into_iter()
            .filter_map(|item| match item.body {
                Some(v1::transcript_item::Body::Marker(marker)) => Some(marker.label),
                _ => None,
            })
            .filter(|label| label.starts_with("The lease on "))
            .collect()
    }

    pub async fn confirm(&self, lease_id: &str, fence: u64) {
        assert_accepted(&force(&self.daemon, lease_id, fence, true).await);
        assert!(!self.held(lease_id));
        assert_promoted(&self.daemon);
    }
}
