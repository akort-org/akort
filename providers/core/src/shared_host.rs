//! Protocol-agnostic supervisor for one shared runtime daemon per `(adapter_key, account_key)`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;

use crate::pool::{
    PoolError, ReattachRefused, SessionBinding, SessionLaunch, StrayProcess, TerminateOutcome,
};
use akort_daemon_containment::process::{Liveness, ProcessHost};
use akort_daemon_kernel::Io;

/// A freshly started host process and the reconnectable endpoint that names it.
pub struct StartedHost<H> {
    pub handle: H,
    pub control_channel_uri: String,
}

/// A session binding as the live host stores it beside the provider session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostBinding {
    pub binding: SessionBinding,
    /// Set once the host created a session tagged with the binding's token, even if the daemon never learned the id.
    pub external_session_id: Option<String>,
}

/// Protocol half of a shared host; hosts are detached UDS/TCP endpoints that outlive akortd, never die-with-parent stdio.
pub trait HostLauncher: Send + Sync {
    type Handle: Send + Sync + 'static;

    /// Starts a host for `account_key`; the returned URI must be unique to `instance_id` and reachable by `connect`.
    fn start<'a>(
        &'a self,
        account_key: &'a str,
        instance_id: &'a str,
    ) -> Io<'a, Result<StartedHost<Self::Handle>, PoolError>>;

    /// Attaches to a host already running at `control_channel_uri`; fails when none answers there.
    fn connect<'a>(
        &'a self,
        control_channel_uri: &'a str,
    ) -> Io<'a, Result<Self::Handle, PoolError>>;

    fn is_alive(&self, handle: &Self::Handle) -> bool;

    /// `Ok(())` only once the host process is proven exited; an error leaves it possibly running.
    fn stop<'a>(&'a self, handle: &'a Self::Handle) -> Io<'a, Result<(), PoolError>>;

    /// Durably records `binding` host-side; called before the session RPC, which must tag the session with its token.
    fn write_binding<'a>(
        &'a self,
        handle: &'a Self::Handle,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<(), PoolError>>;

    /// What the live host answers for `binding`'s token alone; never proves absence, which only `stored_binding` can.
    fn lookup<'a>(
        &'a self,
        handle: &'a Self::Handle,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<HostLookup, PoolError>>;

    /// The binding the host durably stores under `session_bind_token`, unbound or not; `None` when it keeps none or cannot prove its records.
    fn stored_binding<'a>(
        &'a self,
        _handle: &'a Self::Handle,
        _session_bind_token: &'a str,
    ) -> Io<'a, Result<Option<DurableBinding>, PoolError>> {
        Box::pin(async { Ok(None) })
    }

    /// Drops `binding` once `prove_unbound` confirmed it; a launcher with `stored_binding` keeps a durable record of this exact unbind.
    fn remove_binding<'a>(
        &'a self,
        handle: &'a Self::Handle,
        binding: &'a SessionBinding,
        proof: &'a UnbindProof,
    ) -> Io<'a, Result<(), PoolError>>;
}

/// Minted only by `prove_unbound`, so no other path can write a durable unbind.
pub struct UnbindProof(());

/// A binding record kept host-side; `unbound` is the only proof that a session is gone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DurableBinding {
    pub binding: SessionBinding,
    pub unbound: bool,
}

/// A host's answer about one bind token; host listings never prove absence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostLookup {
    /// A live binding under this token, with the session tagged by it once the host created one.
    Held(HostBinding),
    /// Nothing proves a live binding: no record, an unbound record, or akortd-side records only.
    Unknown,
}

/// One live host instance; its bindings live on the host, not here.
pub struct HostInstance<H> {
    pub control_channel_uri: String,
    pub handle: H,
}

/// The live host and session a reattach handshake proved.
pub struct ReattachTarget<H> {
    pub instance: Arc<HostInstance<H>>,
    pub external_session_id: String,
}

/// `lock` serialises start, connect, replace, remove and binding changes for one account.
struct Slot<H> {
    lock: tokio::sync::Mutex<Option<Arc<HostInstance<H>>>>,
}

impl<H> Default for Slot<H> {
    fn default() -> Self {
        Self {
            lock: tokio::sync::Mutex::new(None),
        }
    }
}

/// Lazily starts or reconnects one host per account and replaces it when the launcher reports it dead.
pub struct SharedHostSupervisor<L: HostLauncher> {
    launcher: L,
    slots: Mutex<BTreeMap<String, Arc<Slot<L::Handle>>>>,
    restarts: Mutex<BTreeMap<String, u32>>,
}

impl<L: HostLauncher> SharedHostSupervisor<L> {
    pub fn new(launcher: L) -> Self {
        Self {
            launcher,
            slots: Mutex::new(BTreeMap::new()),
            restarts: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn launcher(&self) -> &L {
        &self.launcher
    }

    /// True only on the host's durable record that this exact binding was unbound.
    async fn durably_unbound(
        &self,
        handle: &L::Handle,
        binding: &SessionBinding,
    ) -> Result<bool, PoolError> {
        Ok(self
            .launcher
            .stored_binding(handle, &binding.session_bind_token)
            .await?
            .is_some_and(|stored| stored.unbound && stored.binding == *binding))
    }

    fn slot(&self, account_key: &str) -> Arc<Slot<L::Handle>> {
        self.slots
            .lock()
            .entry(account_key.to_owned())
            .or_default()
            .clone()
    }

    /// The account's live host, starting one (or replacing a crashed one) if needed.
    pub async fn ensure(
        &self,
        account_key: &str,
    ) -> Result<Arc<HostInstance<L::Handle>>, PoolError> {
        let slot = self.slot(account_key);
        let mut current = slot.lock.lock().await;
        if let Some(instance) = current.as_ref() {
            if self.launcher.is_alive(&instance.handle) {
                return Ok(instance.clone());
            }
            if let Err(error) = self.launcher.stop(&instance.handle).await {
                return Err(PoolError::Launch(format!(
                    "shared host replacement waits for the old host to exit: {error}"
                )));
            }
            *current = None;
            *self
                .restarts
                .lock()
                .entry(account_key.to_owned())
                .or_default() += 1;
        }
        let instance_id = uuid::Uuid::now_v7().to_string();
        let started = self.launcher.start(account_key, &instance_id).await?;
        if started.control_channel_uri.is_empty() {
            if let Err(error) = self.launcher.stop(&started.handle).await {
                tracing::warn!(account_key, %error, "could not stop an unpublishable shared host");
            }
            return Err(PoolError::Launch(
                "shared host returned no control channel".into(),
            ));
        }
        let instance = Arc::new(HostInstance {
            control_channel_uri: started.control_channel_uri,
            handle: started.handle,
        });
        *current = Some(instance.clone());
        Ok(instance)
    }

    /// Records `binding` on the account's current host before the session RPC; refuses a binding for another host.
    pub async fn reserve_binding(
        &self,
        account_key: &str,
        binding: &SessionBinding,
    ) -> Result<(), PoolError> {
        let slot = self.slot(account_key);
        let current = slot.lock.lock().await;
        let instance = current
            .as_ref()
            .filter(|instance| self.launcher.is_alive(&instance.handle))
            .filter(|instance| {
                binding.control_channel_uri.as_deref() == Some(&instance.control_channel_uri)
            })
            .ok_or_else(|| {
                PoolError::BindingMismatch("binding names a host that is not current".into())
            })?;
        self.launcher.write_binding(&instance.handle, binding).await
    }

    /// Attempt-bound reattach verified against the live host; a fresh supervisor connects to `binding`'s URI and publishes it only once the binding verifies.
    pub async fn reattach(
        &self,
        account_key: &str,
        binding: &SessionBinding,
    ) -> Result<ReattachTarget<L::Handle>, ReattachRefused> {
        let uri = binding
            .control_channel_uri
            .as_deref()
            .ok_or(ReattachRefused::NotReconnectable)?;
        let slot = self.slot(account_key);
        let mut current = slot.lock.lock().await;
        let live = current
            .as_ref()
            .filter(|instance| self.launcher.is_alive(&instance.handle))
            .cloned();
        let (instance, connected) = match live {
            Some(instance) if instance.control_channel_uri == uri => (instance, false),
            Some(_) => return Err(ReattachRefused::Mismatch),
            None => {
                let handle = self
                    .launcher
                    .connect(uri)
                    .await
                    .map_err(|_| ReattachRefused::Mismatch)?;
                let instance = Arc::new(HostInstance {
                    control_channel_uri: uri.to_owned(),
                    handle,
                });
                (instance, true)
            }
        };
        if self
            .durably_unbound(&instance.handle, binding)
            .await
            .map_err(|_| ReattachRefused::Mismatch)?
        {
            return Err(ReattachRefused::Absent);
        }
        let answer = self
            .launcher
            .lookup(&instance.handle, binding)
            .await
            .map_err(|_| ReattachRefused::Mismatch)?;
        let external_session_id = match answer {
            HostLookup::Held(held) if held.binding == *binding => {
                held.external_session_id.ok_or(ReattachRefused::Mismatch)?
            }
            HostLookup::Held(_) | HostLookup::Unknown => return Err(ReattachRefused::Mismatch),
        };
        if connected {
            // A dead host leaves the slot only once its stop proves exit; a dropped link to the same live host is just replaced.
            if let Some(old) = current.as_ref()
                && old.control_channel_uri != instance.control_channel_uri
                && let Err(error) = self.launcher.stop(&old.handle).await
            {
                tracing::warn!(account_key, %error, "reattach waits for the slot's old host to exit");
                return Err(ReattachRefused::Mismatch);
            }
            *current = Some(instance.clone());
        }
        Ok(ReattachTarget {
            instance,
            external_session_id,
        })
    }

    /// The only path to a durable unbind: true on an exact prior unbind record, or once the host confirms this exact binding and session and the unbind is written.
    async fn prove_unbound(
        &self,
        handle: &L::Handle,
        binding: &SessionBinding,
        external_session_id: &str,
    ) -> Result<bool, PoolError> {
        if self.durably_unbound(handle, binding).await? {
            return Ok(true);
        }
        match self.launcher.lookup(handle, binding).await? {
            HostLookup::Held(held)
                if held.binding == *binding
                    && held.external_session_id.as_deref() == Some(external_session_id) =>
            {
                self.launcher
                    .remove_binding(handle, binding, &UnbindProof(()))
                    .await?;
                Ok(true)
            }
            HostLookup::Held(_) | HostLookup::Unknown => Ok(false),
        }
    }

    /// Unbinds an attached session from the host its binding names; true only via `prove_unbound`.
    pub async fn unbind(
        &self,
        account_key: &str,
        binding: &SessionBinding,
        external_session_id: &str,
    ) -> Result<bool, PoolError> {
        let slot = self.slot(account_key);
        let current = slot.lock.lock().await;
        let Some(instance) = current.as_ref().filter(|instance| {
            binding.control_channel_uri.as_deref() == Some(&instance.control_channel_uri)
        }) else {
            return Ok(false);
        };
        self.prove_unbound(&instance.handle, binding, external_session_id)
            .await
    }

    /// Unbinds a session this daemon never attached; true only via `prove_unbound` on the host's record for exactly this token and URI.
    pub async fn unbind_detached(
        &self,
        uri: &str,
        session_bind_token: &str,
        external_session_id: &str,
    ) -> Result<bool, PoolError> {
        let handle = self.launcher.connect(uri).await?;
        let Some(stored) = self
            .launcher
            .stored_binding(&handle, session_bind_token)
            .await?
            .filter(|stored| {
                stored.binding.session_bind_token == session_bind_token
                    && stored.binding.control_channel_uri.as_deref() == Some(uri)
            })
        else {
            return Ok(false);
        };
        self.prove_unbound(&handle, &stored.binding, external_session_id)
            .await
    }

    async fn remove_matching(
        &self,
        account_key: &str,
        control_channel_uri: Option<&str>,
    ) -> Result<bool, PoolError> {
        let Some(slot) = self.slots.lock().get(account_key).cloned() else {
            return Ok(false);
        };
        let mut current = slot.lock.lock().await;
        let Some(instance) = current.as_ref().filter(|instance| {
            control_channel_uri.is_none_or(|uri| instance.control_channel_uri == uri)
        }) else {
            return Ok(false);
        };
        self.launcher.stop(&instance.handle).await?;
        *current = None;
        Ok(true)
    }

    /// Stops and detaches the account's host while holding its slot, so no `ensure` or reattach interleaves.
    pub async fn remove(&self, account_key: &str) -> Result<bool, PoolError> {
        self.remove_matching(account_key, None).await
    }

    /// Stops and detaches the account's host only if its control channel matches `control_channel_uri`.
    pub async fn remove_if_uri(
        &self,
        account_key: &str,
        control_channel_uri: &str,
    ) -> Result<bool, PoolError> {
        self.remove_matching(account_key, Some(control_channel_uri))
            .await
    }

    pub fn restarts(&self, account_key: &str) -> u32 {
        self.restarts.lock().get(account_key).copied().unwrap_or(0)
    }
}

/// Terminate for a session this daemon holds no live object for: `NotRunning` only on its host's durable unbind, else an error that holds it.
pub async fn terminate_detached<L: HostLauncher>(
    supervisor: &SharedHostSupervisor<L>,
    launch: &SessionLaunch,
    adapter: &str,
) -> Result<TerminateOutcome, PoolError> {
    let unproven = || {
        PoolError::BindingMismatch(format!(
            "{adapter}: no host proof that binding {} is gone",
            launch.session_bind_token
        ))
    };
    let uri = launch.control_channel_uri.as_deref().ok_or_else(unproven)?;
    let unbound = supervisor
        .unbind_detached(uri, &launch.session_bind_token, &launch.external_session_id)
        .await
        .map_err(|_| unproven())?;
    match unbound {
        true => Ok(TerminateOutcome::NotRunning),
        false => Err(unproven()),
    }
}

/// A host process identity that can be watched for exit.
pub struct HostProof {
    pub host: Arc<dyn ProcessHost>,
    pub pid: u32,
    pub start_identity: String,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub grace: Duration,
}

impl HostProof {
    /// What a failed launch leaves behind when this process cannot be proven gone.
    pub fn stray(&self) -> StrayProcess {
        StrayProcess {
            pid: self.pid,
            start_identity: self.start_identity.clone(),
        }
    }

    /// Whether the host process was seen exiting. Identity evidence (exited or pid reused) counts everywhere; on Linux a still-alive host is also watched through its pidfd for the grace period.
    pub async fn exited(&self) -> bool {
        match self.host.inspect(self.pid, &self.start_identity) {
            Liveness::Exited | Liveness::Reused => true,
            Liveness::Alive => self.watch_exit().await,
            Liveness::Unknown => false,
        }
    }

    #[cfg(target_os = "linux")]
    async fn watch_exit(&self) -> bool {
        use rustix::io::Errno;
        use rustix::process::{Pid, PidfdFlags, pidfd_open};
        use tokio::io::Interest;
        use tokio::io::unix::AsyncFd;

        let Some(pid) = i32::try_from(self.pid).ok().and_then(Pid::from_raw) else {
            return false;
        };
        let pidfd = match pidfd_open(pid, PidfdFlags::empty()) {
            Ok(pidfd) => pidfd,
            Err(Errno::SRCH) => return true,
            Err(_) => return false,
        };
        // The pidfd must name the recorded process, not a pid reused before it was opened.
        match self.host.inspect(self.pid, &self.start_identity) {
            Liveness::Alive => {}
            Liveness::Exited | Liveness::Reused => return true,
            Liveness::Unknown => return false,
        }
        // The pidfd is owned outright here, which is what the replacement `unsafe` constructor asks callers to promise.
        #[allow(deprecated)]
        let watch = AsyncFd::with_interest(pidfd, Interest::READABLE);
        let Ok(watch) = watch else {
            return false;
        };
        matches!(
            tokio::time::timeout(self.grace, watch.readable()).await,
            Ok(Ok(_))
        )
    }

    /// Without pidfds an alive host is never assumed gone; its turns stay open for reattach.
    #[cfg(not(target_os = "linux"))]
    async fn watch_exit(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    use tokio::sync::Notify;

    use super::*;
    use crate::pool::{Prepared, new_bind_token};

    /// Hosts that outlive any one supervisor, as detached UDS hosts outlive akortd.
    #[derive(Default)]
    struct World {
        hosts: Mutex<BTreeMap<String, Arc<FakeHost>>>,
    }

    #[derive(Default)]
    struct FakeHost {
        alive: AtomicBool,
        bindings: Mutex<Vec<HostBinding>>,
        unbound: Mutex<Vec<SessionBinding>>,
    }

    impl World {
        /// The provider accepting a session RPC that carried `token`.
        fn accept_session(&self, uri: &str, token: &str, external_session_id: &str) {
            let host = self.hosts.lock().get(uri).cloned().unwrap();
            for held in host.bindings.lock().iter_mut() {
                if held.binding.session_bind_token == token {
                    held.external_session_id = Some(external_session_id.into());
                }
            }
        }

        fn crash(&self, uri: &str) {
            self.hosts.lock()[uri].alive.store(false, Ordering::SeqCst);
        }
    }

    #[derive(Default)]
    struct FakeLauncher {
        world: Arc<World>,
        starts: AtomicU32,
        stops: AtomicU32,
        fail_next: AtomicBool,
        fail_stop: AtomicBool,
        empty_uri: AtomicBool,
        fail_bindings: AtomicBool,
        /// Bindings come from akortd-side records, like ACP's, with no durable host records.
        local_records: bool,
        stop_gate: Option<Arc<Notify>>,
    }

    impl FakeLauncher {
        fn on(world: &Arc<World>) -> Self {
            Self {
                world: world.clone(),
                ..Self::default()
            }
        }
    }

    impl HostLauncher for FakeLauncher {
        type Handle = Arc<FakeHost>;

        fn start<'a>(
            &'a self,
            account_key: &'a str,
            instance_id: &'a str,
        ) -> Io<'a, Result<StartedHost<Arc<FakeHost>>, PoolError>> {
            Box::pin(async move {
                if self.fail_next.swap(false, Ordering::SeqCst) {
                    return Err(PoolError::Launch("boom".into()));
                }
                self.starts.fetch_add(1, Ordering::SeqCst);
                let uri = match self.empty_uri.swap(false, Ordering::SeqCst) {
                    true => String::new(),
                    false => format!("uds:///run/{account_key}/{instance_id}.sock"),
                };
                let host = Arc::new(FakeHost {
                    alive: AtomicBool::new(true),
                    ..FakeHost::default()
                });
                self.world.hosts.lock().insert(uri.clone(), host.clone());
                Ok(StartedHost {
                    handle: host,
                    control_channel_uri: uri,
                })
            })
        }

        fn connect<'a>(&'a self, uri: &'a str) -> Io<'a, Result<Arc<FakeHost>, PoolError>> {
            Box::pin(async move {
                self.world
                    .hosts
                    .lock()
                    .get(uri)
                    .filter(|host| host.alive.load(Ordering::SeqCst))
                    .cloned()
                    .ok_or_else(|| PoolError::Launch(format!("no host at {uri}")))
            })
        }

        fn is_alive(&self, handle: &Arc<FakeHost>) -> bool {
            handle.alive.load(Ordering::SeqCst)
        }

        fn stop<'a>(&'a self, handle: &'a Arc<FakeHost>) -> Io<'a, Result<(), PoolError>> {
            Box::pin(async move {
                if let Some(gate) = &self.stop_gate {
                    gate.notified().await;
                }
                if self.fail_stop.load(Ordering::SeqCst) {
                    return Err(PoolError::Unverified("host did not exit".into()));
                }
                handle.alive.store(false, Ordering::SeqCst);
                self.stops.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        }

        fn write_binding<'a>(
            &'a self,
            handle: &'a Arc<FakeHost>,
            binding: &'a SessionBinding,
        ) -> Io<'a, Result<(), PoolError>> {
            Box::pin(async move {
                handle.bindings.lock().push(HostBinding {
                    binding: binding.clone(),
                    external_session_id: None,
                });
                Ok(())
            })
        }

        fn lookup<'a>(
            &'a self,
            handle: &'a Arc<FakeHost>,
            binding: &'a SessionBinding,
        ) -> Io<'a, Result<HostLookup, PoolError>> {
            Box::pin(async move {
                if self.fail_bindings.load(Ordering::SeqCst) {
                    return Err(PoolError::Launch("host did not answer".into()));
                }
                let held = handle
                    .bindings
                    .lock()
                    .iter()
                    .find(|held| held.binding.session_bind_token == binding.session_bind_token)
                    .cloned();
                Ok(held.map_or(HostLookup::Unknown, HostLookup::Held))
            })
        }

        fn stored_binding<'a>(
            &'a self,
            handle: &'a Arc<FakeHost>,
            session_bind_token: &'a str,
        ) -> Io<'a, Result<Option<DurableBinding>, PoolError>> {
            Box::pin(async move {
                if self.local_records {
                    return Ok(None);
                }
                if self.fail_bindings.load(Ordering::SeqCst) {
                    return Err(PoolError::Launch("host did not answer".into()));
                }
                let held = handle
                    .bindings
                    .lock()
                    .iter()
                    .find(|held| held.binding.session_bind_token == session_bind_token)
                    .map(|held| DurableBinding {
                        binding: held.binding.clone(),
                        unbound: false,
                    });
                Ok(held.or_else(|| {
                    handle
                        .unbound
                        .lock()
                        .iter()
                        .find(|binding| binding.session_bind_token == session_bind_token)
                        .map(|binding| DurableBinding {
                            binding: binding.clone(),
                            unbound: true,
                        })
                }))
            })
        }

        fn remove_binding<'a>(
            &'a self,
            handle: &'a Arc<FakeHost>,
            binding: &'a SessionBinding,
            _proof: &'a UnbindProof,
        ) -> Io<'a, Result<(), PoolError>> {
            Box::pin(async move {
                handle
                    .bindings
                    .lock()
                    .retain(|held| held.binding.session_bind_token != binding.session_bind_token);
                handle.unbound.lock().push(binding.clone());
                Ok(())
            })
        }
    }

    fn supervisor(world: &Arc<World>) -> SharedHostSupervisor<FakeLauncher> {
        SharedHostSupervisor::new(FakeLauncher::on(world))
    }

    fn binding_on(host: &HostInstance<Arc<FakeHost>>, session_gen: i64) -> SessionBinding {
        SessionBinding {
            resume_attempt_id: format!("attempt-{session_gen}"),
            session_gen,
            ..SessionBinding::fresh(Prepared {
                control_channel_uri: Some(host.control_channel_uri.clone()),
            })
        }
    }

    #[tokio::test]
    async fn starts_lazily_once_per_account() {
        let supervisor = supervisor(&Arc::default());
        assert_eq!(supervisor.launcher().starts.load(Ordering::SeqCst), 0);
        let a1 = supervisor.ensure("acct-a").await.unwrap();
        let a2 = supervisor.ensure("acct-a").await.unwrap();
        let b = supervisor.ensure("acct-b").await.unwrap();
        assert!(Arc::ptr_eq(&a1, &a2));
        assert_ne!(a1.control_channel_uri, b.control_channel_uri);
        assert_eq!(supervisor.launcher().starts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn concurrent_ensure_starts_one_host() {
        let supervisor = supervisor(&Arc::default());
        let (a, b) = tokio::join!(supervisor.ensure("acct"), supervisor.ensure("acct"));
        assert!(Arc::ptr_eq(&a.unwrap(), &b.unwrap()));
        assert_eq!(supervisor.launcher().starts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn crashed_host_restarts_with_a_new_uri_and_old_bindings_never_reattach() {
        let world = Arc::default();
        let supervisor = supervisor(&world);
        let old = supervisor.ensure("acct").await.unwrap();
        let binding = binding_on(&old, 1);
        supervisor.reserve_binding("acct", &binding).await.unwrap();
        world.accept_session(&old.control_channel_uri, &binding.session_bind_token, "s1");
        world.crash(&old.control_channel_uri);
        let new = supervisor.ensure("acct").await.unwrap();
        assert_ne!(old.control_channel_uri, new.control_channel_uri);
        assert_eq!(supervisor.restarts("acct"), 1);
        assert_eq!(supervisor.launcher().stops.load(Ordering::SeqCst), 1);
        assert!(matches!(
            supervisor.reattach("acct", &binding).await,
            Err(ReattachRefused::Mismatch)
        ));
    }

    #[tokio::test]
    async fn a_dead_host_is_not_replaced_until_its_stop_proves_exit() {
        let world = Arc::default();
        let supervisor = supervisor(&world);
        let old = supervisor.ensure("acct").await.unwrap();
        world.crash(&old.control_channel_uri);
        supervisor
            .launcher()
            .fail_stop
            .store(true, Ordering::SeqCst);
        assert!(matches!(
            supervisor.ensure("acct").await,
            Err(PoolError::Launch(message)) if message.contains("exit")
        ));
        assert_eq!(supervisor.launcher().starts.load(Ordering::SeqCst), 1);
        assert_eq!(supervisor.restarts("acct"), 0);
        supervisor
            .launcher()
            .fail_stop
            .store(false, Ordering::SeqCst);
        let new = supervisor.ensure("acct").await.unwrap();
        assert_ne!(old.control_channel_uri, new.control_channel_uri);
        assert_eq!(supervisor.launcher().starts.load(Ordering::SeqCst), 2);
        assert_eq!(supervisor.restarts("acct"), 1);
        assert_eq!(supervisor.launcher().stops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn reattach_replaces_a_dead_slot_host_only_once_its_stop_proves_exit() {
        let world: Arc<World> = Arc::default();
        let other = supervisor(&world);
        let live = other.ensure("acct").await.unwrap();
        let binding = binding_on(&live, 2);
        other.reserve_binding("acct", &binding).await.unwrap();
        world.accept_session(&live.control_channel_uri, &binding.session_bind_token, "s1");

        let supervisor = supervisor(&world);
        let dead = supervisor.ensure("acct").await.unwrap();
        world.crash(&dead.control_channel_uri);
        supervisor
            .launcher()
            .fail_stop
            .store(true, Ordering::SeqCst);
        assert!(matches!(
            supervisor.reattach("acct", &binding).await,
            Err(ReattachRefused::Mismatch)
        ));
        let slot = supervisor.slot("acct");
        assert!(Arc::ptr_eq(slot.lock.lock().await.as_ref().unwrap(), &dead));
        assert_eq!(supervisor.launcher().stops.load(Ordering::SeqCst), 0);

        supervisor
            .launcher()
            .fail_stop
            .store(false, Ordering::SeqCst);
        let target = supervisor.reattach("acct", &binding).await.unwrap();
        assert_eq!(target.external_session_id, "s1");
        assert_eq!(
            target.instance.control_channel_uri,
            live.control_channel_uri
        );
        assert_eq!(supervisor.launcher().stops.load(Ordering::SeqCst), 1);
        let ensured = supervisor.ensure("acct").await.unwrap();
        assert!(Arc::ptr_eq(&ensured, &target.instance));
    }

    #[tokio::test]
    async fn reattach_over_a_dropped_link_to_the_same_live_host_never_stops_it() {
        let world: Arc<World> = Arc::default();
        let supervisor = supervisor(&world);
        let host = supervisor.ensure("acct").await.unwrap();
        let binding = binding_on(&host, 3);
        supervisor.reserve_binding("acct", &binding).await.unwrap();
        world.accept_session(&host.control_channel_uri, &binding.session_bind_token, "s1");
        let dropped = Arc::new(HostInstance {
            control_channel_uri: host.control_channel_uri.clone(),
            handle: Arc::new(FakeHost::default()),
        });
        *supervisor.slot("acct").lock.lock().await = Some(dropped);

        let target = supervisor.reattach("acct", &binding).await.unwrap();
        assert_eq!(target.external_session_id, "s1");
        assert!(Arc::ptr_eq(&target.instance.handle, &host.handle));
        assert_eq!(supervisor.launcher().stops.load(Ordering::SeqCst), 0);
        assert!(host.handle.alive.load(Ordering::SeqCst));
        let ensured = supervisor.ensure("acct").await.unwrap();
        assert!(Arc::ptr_eq(&ensured, &target.instance));
        assert_eq!(supervisor.launcher().starts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn failed_start_leaves_no_host_and_retries() {
        let supervisor = supervisor(&Arc::default());
        supervisor
            .launcher()
            .fail_next
            .store(true, Ordering::SeqCst);
        assert!(matches!(
            supervisor.ensure("acct").await,
            Err(PoolError::Launch(_))
        ));
        assert!(supervisor.ensure("acct").await.is_ok());
        assert_eq!(supervisor.launcher().starts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn fresh_supervisor_reattaches_a_session_accepted_before_the_daemon_recorded_it() {
        let world = Arc::default();
        let first = supervisor(&world);
        let host = first.ensure("acct").await.unwrap();
        let binding = binding_on(&host, 2);
        first.reserve_binding("acct", &binding).await.unwrap();
        world.accept_session(&host.control_channel_uri, &binding.session_bind_token, "s1");
        drop(first);

        let fresh = supervisor(&world);
        let target = fresh.reattach("acct", &binding).await.unwrap();
        assert_eq!(target.external_session_id, "s1");
        assert_eq!(
            target.instance.control_channel_uri,
            host.control_channel_uri
        );
        let ensured = fresh.ensure("acct").await.unwrap();
        assert!(Arc::ptr_eq(&ensured, &target.instance));
        assert_eq!(fresh.launcher().starts.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn reattach_refuses_any_binding_mismatch_or_unaccepted_session() {
        let world = Arc::default();
        let first = supervisor(&world);
        let host = first.ensure("acct").await.unwrap();
        let accepted = binding_on(&host, 2);
        let reserved_only = binding_on(&host, 3);
        first.reserve_binding("acct", &accepted).await.unwrap();
        first.reserve_binding("acct", &reserved_only).await.unwrap();
        world.accept_session(
            &host.control_channel_uri,
            &accepted.session_bind_token,
            "s1",
        );

        let fresh = supervisor(&world);
        assert!(matches!(
            fresh
                .reattach(
                    "acct",
                    &SessionBinding {
                        session_bind_token: new_bind_token(),
                        ..accepted.clone()
                    }
                )
                .await,
            Err(ReattachRefused::Mismatch)
        ));
        let refused = [
            SessionBinding {
                session_gen: 3,
                ..accepted.clone()
            },
            SessionBinding {
                resume_attempt_id: "other".into(),
                ..accepted.clone()
            },
            SessionBinding {
                control_channel_uri: Some("uds:///run/acct/gone.sock".into()),
                ..accepted.clone()
            },
            reserved_only,
        ];
        for binding in refused {
            assert!(
                matches!(
                    fresh.reattach("acct", &binding).await,
                    Err(ReattachRefused::Mismatch)
                ),
                "{binding:?}"
            );
        }
        assert!(matches!(
            fresh
                .reattach(
                    "acct",
                    &SessionBinding {
                        control_channel_uri: None,
                        ..accepted.clone()
                    }
                )
                .await,
            Err(ReattachRefused::NotReconnectable)
        ));
        assert!(fresh.reattach("acct", &accepted).await.is_ok());
    }

    #[tokio::test]
    async fn absent_only_after_a_durably_recorded_exact_unbind() {
        let world = Arc::default();
        let first = supervisor(&world);
        let host = first.ensure("acct").await.unwrap();
        let accepted = binding_on(&host, 2);
        first.reserve_binding("acct", &accepted).await.unwrap();
        world.accept_session(
            &host.control_channel_uri,
            &accepted.session_bind_token,
            "s1",
        );

        let fresh = supervisor(&world);
        fresh.launcher().fail_bindings.store(true, Ordering::SeqCst);
        assert!(matches!(
            fresh.reattach("acct", &accepted).await,
            Err(ReattachRefused::Mismatch)
        ));
        fresh
            .launcher()
            .fail_bindings
            .store(false, Ordering::SeqCst);
        assert!(fresh.reattach("acct", &accepted).await.is_ok());
        assert!(fresh.unbind("acct", &accepted, "s1").await.unwrap());
        assert!(matches!(
            fresh.reattach("acct", &accepted).await,
            Err(ReattachRefused::Absent)
        ));
        assert!(matches!(
            fresh
                .reattach(
                    "acct",
                    &SessionBinding {
                        resume_attempt_id: "other".into(),
                        ..accepted.clone()
                    }
                )
                .await,
            Err(ReattachRefused::Mismatch)
        ));
        let never_bound = SessionBinding {
            session_bind_token: new_bind_token(),
            ..accepted.clone()
        };
        assert!(matches!(
            fresh.reattach("acct", &never_bound).await,
            Err(ReattachRefused::Mismatch)
        ));
        assert_eq!(
            fresh
                .unbind_detached(
                    &host.control_channel_uri,
                    &accepted.session_bind_token,
                    "s1"
                )
                .await,
            Ok(true)
        );
        assert_eq!(
            fresh
                .unbind_detached(
                    &host.control_channel_uri,
                    &never_bound.session_bind_token,
                    "s1"
                )
                .await,
            Ok(false)
        );

        world.crash(&host.control_channel_uri);
        assert!(matches!(
            supervisor(&world).reattach("acct", &accepted).await,
            Err(ReattachRefused::Mismatch)
        ));
    }

    #[tokio::test]
    async fn local_only_binding_records_never_prove_absence() {
        let world = Arc::default();
        let first = supervisor(&world);
        let host = first.ensure("acct").await.unwrap();
        let accepted = binding_on(&host, 2);
        first.reserve_binding("acct", &accepted).await.unwrap();
        world.accept_session(
            &host.control_channel_uri,
            &accepted.session_bind_token,
            "s1",
        );
        let fresh = SharedHostSupervisor::new(FakeLauncher {
            local_records: true,
            ..FakeLauncher::on(&world)
        });
        let unknown = SessionBinding {
            session_bind_token: new_bind_token(),
            ..accepted.clone()
        };
        assert!(matches!(
            fresh.reattach("acct", &unknown).await,
            Err(ReattachRefused::Mismatch)
        ));
        assert!(fresh.reattach("acct", &accepted).await.is_ok());
        assert!(fresh.unbind("acct", &accepted, "s1").await.unwrap());
        assert!(matches!(
            fresh.reattach("acct", &accepted).await,
            Err(ReattachRefused::Mismatch)
        ));
    }

    #[tokio::test]
    async fn reserve_binding_refuses_a_host_that_is_not_current() {
        let world = Arc::default();
        let supervisor = supervisor(&world);
        let host = supervisor.ensure("acct").await.unwrap();
        let stale = SessionBinding {
            control_channel_uri: Some("uds:///run/acct/replaced.sock".into()),
            ..binding_on(&host, 1)
        };
        assert!(matches!(
            supervisor.reserve_binding("acct", &stale).await,
            Err(PoolError::BindingMismatch(_))
        ));
        assert!(host.handle.bindings.lock().is_empty());
    }

    #[tokio::test]
    async fn unbind_requires_the_exact_binding_and_a_host_confirmed_session() {
        let world: Arc<World> = Arc::default();
        let supervisor = supervisor(&world);
        let host = supervisor.ensure("acct").await.unwrap();
        let binding = binding_on(&host, 2);
        supervisor.reserve_binding("acct", &binding).await.unwrap();
        let older = SessionBinding {
            session_gen: 1,
            ..binding.clone()
        };
        let other = SessionBinding {
            session_bind_token: new_bind_token(),
            ..binding.clone()
        };
        assert_eq!(
            supervisor.unbind("acct", &binding, "s1").await,
            Ok(false),
            "a held binding with no confirmed session is never proof of absence"
        );
        world.accept_session(&host.control_channel_uri, &binding.session_bind_token, "s1");
        assert_eq!(supervisor.unbind("acct", &older, "s1").await, Ok(false));
        assert_eq!(
            supervisor.unbind("acct", &other, "s1").await,
            Ok(false),
            "an unknown token is never proof of absence"
        );
        assert_eq!(supervisor.unbind("acct", &binding, "s2").await, Ok(false));
        assert_eq!(host.handle.bindings.lock().len(), 1);
        assert!(host.handle.unbound.lock().is_empty());
        assert_eq!(supervisor.unbind("acct", &binding, "s1").await, Ok(true));
        assert!(host.handle.bindings.lock().is_empty());
    }

    #[tokio::test]
    async fn removed_host_is_stopped_not_reattachable_and_restarts_fresh() {
        let world = Arc::default();
        let supervisor = supervisor(&world);
        let host = supervisor.ensure("acct").await.unwrap();
        let binding = binding_on(&host, 1);
        supervisor.reserve_binding("acct", &binding).await.unwrap();
        world.accept_session(&host.control_channel_uri, &binding.session_bind_token, "s1");
        assert_eq!(supervisor.remove("acct").await, Ok(true));
        assert!(!host.handle.alive.load(Ordering::SeqCst));
        assert!(matches!(
            supervisor.reattach("acct", &binding).await,
            Err(ReattachRefused::Mismatch)
        ));
        let fresh = supervisor.ensure("acct").await.unwrap();
        assert_ne!(fresh.control_channel_uri, host.control_channel_uri);
        assert_eq!(supervisor.restarts("acct"), 0);
        assert_eq!(supervisor.remove("nobody").await, Ok(false));
    }

    #[tokio::test]
    async fn remove_if_uri_stops_matching_host_and_preserves_newer_host() {
        let world = Arc::default();
        let supervisor = supervisor(&world);
        let old = supervisor.ensure("acct").await.unwrap();
        assert_eq!(
            supervisor
                .remove_if_uri("acct", "uds:///run/acct/other.sock")
                .await,
            Ok(false)
        );
        assert_eq!(
            supervisor
                .remove_if_uri("nobody", &old.control_channel_uri)
                .await,
            Ok(false)
        );
        assert!(old.handle.alive.load(Ordering::SeqCst));
        assert_eq!(supervisor.launcher().stops.load(Ordering::SeqCst), 0);

        assert_eq!(
            supervisor
                .remove_if_uri("acct", &old.control_channel_uri)
                .await,
            Ok(true)
        );
        assert!(!old.handle.alive.load(Ordering::SeqCst));
        assert_eq!(supervisor.launcher().stops.load(Ordering::SeqCst), 1);

        let newer = supervisor.ensure("acct").await.unwrap();
        assert_ne!(newer.control_channel_uri, old.control_channel_uri);
        assert_eq!(
            supervisor
                .remove_if_uri("acct", &old.control_channel_uri)
                .await,
            Ok(false)
        );
        assert!(newer.handle.alive.load(Ordering::SeqCst));
        assert_eq!(supervisor.launcher().stops.load(Ordering::SeqCst), 1);
        assert!(Arc::ptr_eq(
            &supervisor.ensure("acct").await.unwrap(),
            &newer
        ));
        assert_eq!(
            supervisor
                .remove_if_uri("acct", &newer.control_channel_uri)
                .await,
            Ok(true)
        );
        assert!(!newer.handle.alive.load(Ordering::SeqCst));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ensure_waits_for_an_in_flight_remove_to_finish_stopping() {
        let gate = Arc::new(Notify::new());
        let world = Arc::default();
        let supervisor = Arc::new(SharedHostSupervisor::new(FakeLauncher {
            stop_gate: Some(gate.clone()),
            ..FakeLauncher::on(&world)
        }));
        let old = supervisor.ensure("acct").await.unwrap();
        let removing = tokio::spawn({
            let supervisor = supervisor.clone();
            async move { supervisor.remove("acct").await }
        });
        tokio::task::yield_now().await;
        let ensuring = tokio::spawn({
            let supervisor = supervisor.clone();
            async move {
                supervisor
                    .ensure("acct")
                    .await
                    .map(|host| host.control_channel_uri.clone())
            }
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(
            !ensuring.is_finished(),
            "ensure interleaved with a stopping remove"
        );
        assert_eq!(supervisor.launcher().starts.load(Ordering::SeqCst), 1);
        gate.notify_one();
        assert_eq!(removing.await.unwrap(), Ok(true));
        let replacement = ensuring.await.unwrap().unwrap();
        assert_ne!(replacement, old.control_channel_uri);
        assert_eq!(supervisor.launcher().starts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_connected_host_is_published_only_after_the_binding_verifies() {
        let world = Arc::default();
        let first = supervisor(&world);
        let host = first.ensure("acct").await.unwrap();
        let accepted = binding_on(&host, 2);
        first.reserve_binding("acct", &accepted).await.unwrap();
        world.accept_session(
            &host.control_channel_uri,
            &accepted.session_bind_token,
            "s1",
        );

        let other = first.ensure("acct-b").await.unwrap();

        let fresh = supervisor(&world);
        let unverified = SessionBinding {
            session_bind_token: new_bind_token(),
            control_channel_uri: Some(other.control_channel_uri.clone()),
            ..accepted.clone()
        };
        assert!(matches!(
            fresh.reattach("acct", &unverified).await,
            Err(ReattachRefused::Mismatch)
        ));
        let target = fresh.reattach("acct", &accepted).await.unwrap();
        assert_eq!(
            target.instance.control_channel_uri,
            host.control_channel_uri
        );
    }

    #[tokio::test]
    async fn a_started_host_without_a_uri_is_stopped_not_leaked() {
        let supervisor = supervisor(&Arc::default());
        supervisor
            .launcher()
            .empty_uri
            .store(true, Ordering::SeqCst);
        assert!(matches!(
            supervisor.ensure("acct").await,
            Err(PoolError::Launch(_))
        ));
        assert_eq!(supervisor.launcher().stops.load(Ordering::SeqCst), 1);
        assert!(supervisor.ensure("acct").await.is_ok());
    }
}
