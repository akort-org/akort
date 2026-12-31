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

mod reservation;

pub use reservation::Retired;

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
pub trait HostLauncher: Send + Sync + 'static {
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

    /// Whether the process recorded for `control_channel_uri` is proven gone, for a host `connect` cannot reach; false when that cannot be told.
    fn proven_gone<'a>(&'a self, _control_channel_uri: &'a str) -> Io<'a, Result<bool, PoolError>> {
        Box::pin(async { Ok(false) })
    }

    fn is_alive(&self, handle: &Self::Handle) -> bool;

    /// `Ok(())` only once the host process is proven exited; an error leaves it possibly running.
    fn stop<'a>(&'a self, handle: &'a Self::Handle) -> Io<'a, Result<(), PoolError>>;

    /// Durably records `binding` host-side; called before the session RPC, which must tag the session with its token. Writing the same binding again keeps the session recorded for it.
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

    /// Every binding the host's durable records hold as not unbound; records that cannot be read are an error, never an empty list.
    fn open_bindings<'a>(
        &'a self,
        handle: &'a Self::Handle,
    ) -> Io<'a, Result<Vec<SessionBinding>, PoolError>>;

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
    shared: Arc<Shared<L>>,
}

/// The supervisor's state; grace timers hold it weakly, so they never keep a dropped supervisor alive.
struct Shared<L: HostLauncher> {
    launcher: L,
    slots: Mutex<BTreeMap<String, Arc<Slot<L::Handle>>>>,
    restarts: Mutex<BTreeMap<String, u32>>,
    reservations: Mutex<reservation::Reservations>,
    release_grace: Mutex<Duration>,
}

impl<L: HostLauncher> Shared<L> {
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

    /// The live host in `current`, starting or replacing it if needed; the caller holds the slot lock.
    async fn ensure_current(
        &self,
        account_key: &str,
        current: &mut Option<Arc<HostInstance<L::Handle>>>,
    ) -> Result<Arc<HostInstance<L::Handle>>, PoolError> {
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
}

impl<L: HostLauncher> SharedHostSupervisor<L> {
    pub fn new(launcher: L) -> Self {
        Self {
            shared: Arc::new(Shared {
                launcher,
                slots: Mutex::new(BTreeMap::new()),
                restarts: Mutex::new(BTreeMap::new()),
                reservations: Mutex::default(),
                release_grace: Mutex::new(reservation::RELEASE_GRACE),
            }),
        }
    }

    pub fn launcher(&self) -> &L {
        &self.shared.launcher
    }

    /// The account's live host, starting one (or replacing a crashed one) if needed.
    pub async fn ensure(
        &self,
        account_key: &str,
    ) -> Result<Arc<HostInstance<L::Handle>>, PoolError> {
        let slot = self.shared.slot(account_key);
        let mut current = slot.lock.lock().await;
        self.shared.ensure_current(account_key, &mut current).await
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
        let slot = self.shared.slot(account_key);
        let mut current = slot.lock.lock().await;
        let live = current
            .as_ref()
            .filter(|instance| self.shared.launcher.is_alive(&instance.handle))
            .cloned();
        let (instance, connected) = match live {
            Some(instance) if instance.control_channel_uri == uri => (instance, false),
            Some(_) => return Err(ReattachRefused::Mismatch),
            None => {
                let handle = self
                    .shared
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
            .shared
            .durably_unbound(&instance.handle, binding)
            .await
            .map_err(|_| ReattachRefused::Mismatch)?
        {
            return Err(ReattachRefused::Absent);
        }
        let answer = self
            .shared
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
                && let Err(error) = self.shared.launcher.stop(&old.handle).await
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
        if self.shared.durably_unbound(handle, binding).await? {
            return Ok(true);
        }
        match self.shared.launcher.lookup(handle, binding).await? {
            HostLookup::Held(held)
                if held.binding == *binding
                    && held.external_session_id.as_deref() == Some(external_session_id) =>
            {
                self.shared
                    .launcher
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
        let slot = self.shared.slot(account_key);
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
        let handle = self.shared.launcher.connect(uri).await?;
        let Some(stored) = self
            .shared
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
        let Some(slot) = self.shared.slots.lock().get(account_key).cloned() else {
            return Ok(false);
        };
        let mut current = slot.lock.lock().await;
        let Some(instance) = current.as_ref().filter(|instance| {
            control_channel_uri.is_none_or(|uri| instance.control_channel_uri == uri)
        }) else {
            return Ok(false);
        };
        self.shared.launcher.stop(&instance.handle).await?;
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
        self.shared
            .restarts
            .lock()
            .get(account_key)
            .copied()
            .unwrap_or(0)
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
#[path = "shared_host_tests.rs"]
mod tests;
