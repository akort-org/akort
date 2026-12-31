//! Launch attempts' claims on a host, and stopping a host nothing claims or uses.

use std::collections::BTreeMap;
use std::sync::{Arc, Weak};
use std::time::Duration;

use tokio::runtime::Handle;

use super::{HostInstance, HostLauncher, Shared, SharedHostSupervisor};
use crate::pool::{LaunchTicket, PoolError, SessionBinding, TicketHold};

/// Callers may drop a launch's spec between `prepare` and `spawn`, so its claim outlives the ticket by this much.
pub(super) const RELEASE_GRACE: Duration = Duration::from_secs(30);

/// What a request to stop an idle host did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retired {
    /// The host process is proven gone.
    Stopped,
    /// A reservation or an open binding still needs the host.
    Busy,
    /// The slot has another host, or none.
    NotCurrent,
}

struct Reservation {
    uri: String,
    /// Its ticket is gone and its grace period runs.
    released: bool,
}

/// Reservations by id; host URIs are unique per instance, so no slot is kept. Added only under the host's slot lock.
#[derive(Default)]
pub(super) struct Reservations {
    next: u64,
    held: BTreeMap<u64, Reservation>,
}

impl Reservations {
    fn add(&mut self, uri: &str) -> u64 {
        let id = self.next;
        self.next += 1;
        let reservation = Reservation {
            uri: uri.to_owned(),
            released: false,
        };
        self.held.insert(id, reservation);
        id
    }

    fn holds(&self, uri: &str) -> bool {
        self.held.values().any(|held| held.uri == uri)
    }

    /// Uses up the oldest reservation of `uri` that is in its grace period.
    fn use_released(&mut self, uri: &str) {
        let released = self
            .held
            .iter()
            .find(|(_, held)| held.released && held.uri == uri)
            .map(|(id, _)| *id);
        if let Some(id) = released {
            self.held.remove(&id);
        }
    }
}

/// One reservation, owned by its ticket's release callback and then by its timer; dropping it gives the reservation up.
struct Claim<L: HostLauncher> {
    shared: Weak<Shared<L>>,
    slot: String,
    uri: String,
    id: u64,
    runtime: Handle,
    waiting: bool,
}

impl<L: HostLauncher> Claim<L> {
    /// Starts the grace period; runs wherever the last ticket reference is dropped, so it enters the runtime by its handle.
    fn release(mut self) {
        let Some(shared) = self.shared.upgrade() else {
            tracing::warn!(code = "launch_reservation_abandoned", slot = %self.slot, uri = %self.uri, "a launch was given up after its host supervisor ended; the host keeps running");
            return;
        };
        if let Some(held) = shared.reservations.lock().held.get_mut(&self.id) {
            held.released = true;
        }
        let grace = *shared.release_grace.lock();
        drop(shared);
        self.waiting = true;
        let runtime = self.runtime.clone();
        // On a runtime that is shutting down this drops the claim at once, which logs it.
        runtime.spawn(self.expire(grace));
    }

    async fn expire(mut self, grace: Duration) {
        tokio::time::sleep(grace).await;
        let Some(shared) = self.shared.upgrade() else {
            return;
        };
        let slot = shared.slot(&self.slot);
        let mut current = slot.lock.lock().await;
        let mine = shared.reservations.lock().held.remove(&self.id).is_some();
        if mine {
            match shared.retire_current(&mut current, &self.uri).await {
                Ok(retired) => {
                    tracing::info!(slot = %self.slot, uri = %self.uri, ?retired, "a launch gave its host up");
                }
                Err(error) => {
                    tracing::warn!(code = "idle_host_not_stopped", slot = %self.slot, uri = %self.uri, %error, "could not stop the host of a launch that was given up");
                }
            }
        }
        self.waiting = false;
    }
}

impl<L: HostLauncher> Drop for Claim<L> {
    fn drop(&mut self) {
        if self.waiting {
            tracing::warn!(code = "launch_reservation_abandoned", slot = %self.slot, uri = %self.uri, "shutdown ended a given-up launch's grace period; its host may keep running");
        }
        if let Some(shared) = self.shared.upgrade() {
            shared.reservations.lock().held.remove(&self.id);
        }
    }
}

impl<L: HostLauncher> Shared<L> {
    /// Stops the slot's host if it is `uri` and idle; the caller holds the slot lock. A failed stop keeps it in the slot.
    async fn retire_current(
        &self,
        current: &mut Option<Arc<HostInstance<L::Handle>>>,
        uri: &str,
    ) -> Result<Retired, PoolError> {
        let Some(instance) = current
            .as_ref()
            .filter(|instance| instance.control_channel_uri == uri)
        else {
            return Ok(Retired::NotCurrent);
        };
        let retired = self.stop_if_idle(uri, &instance.handle).await?;
        if retired == Retired::Stopped {
            *current = None;
        }
        Ok(retired)
    }

    async fn stop_if_idle(&self, uri: &str, handle: &L::Handle) -> Result<Retired, PoolError> {
        let reserved = self.reservations.lock().holds(uri);
        if reserved || !self.launcher.open_bindings(handle).await?.is_empty() {
            return Ok(Retired::Busy);
        }
        self.launcher.stop(handle).await?;
        Ok(Retired::Stopped)
    }
}

impl<L: HostLauncher> SharedHostSupervisor<L> {
    /// How long a given-up launch keeps its host; for tests, and only for tickets dropped from now on.
    #[doc(hidden)]
    pub fn set_release_grace(&self, grace: Duration) {
        *self.shared.release_grace.lock() = grace;
    }

    /// `ensure`, plus a reservation for this launch attempt, both under the slot lock. Only `prepare` calls it.
    pub async fn ensure_for_launch(
        &self,
        slot: &str,
        ticket: &Arc<LaunchTicket>,
    ) -> Result<Arc<HostInstance<L::Handle>>, PoolError> {
        let runtime = Handle::try_current()
            .map_err(|error| PoolError::Launch(format!("no runtime to launch on: {error}")))?;
        let entry = self.shared.slot(slot);
        let mut current = entry.lock.lock().await;
        let instance = self.shared.ensure_current(slot, &mut current).await?;
        let uri = &instance.control_channel_uri;
        if ticket.hold(uri).is_none() {
            let id = self.shared.reservations.lock().add(uri);
            let claim = Claim {
                shared: Arc::downgrade(&self.shared),
                slot: slot.to_owned(),
                uri: uri.clone(),
                id,
                runtime,
                waiting: false,
            };
            if !ticket.reserve(uri, move || claim.release()) {
                return Err(PoolError::BindingMismatch(
                    "this launch reserved its host twice at once".into(),
                ));
            }
        }
        Ok(instance)
    }

    /// Writes the binding and turns the ticket's reservation into it, under the slot lock. Repeating it with the same binding succeeds.
    pub async fn reserve_binding(
        &self,
        slot: &str,
        binding: &SessionBinding,
        ticket: &LaunchTicket,
    ) -> Result<(), PoolError> {
        let shared = &self.shared;
        let entry = shared.slot(slot);
        let current = entry.lock.lock().await;
        let instance = current
            .as_ref()
            .filter(|instance| shared.launcher.is_alive(&instance.handle))
            .filter(|instance| {
                binding.control_channel_uri.as_deref() == Some(&instance.control_channel_uri)
            })
            .ok_or_else(|| {
                PoolError::BindingMismatch("binding names a host that is not current".into())
            })?;
        let uri = &instance.control_channel_uri;
        let hold = ticket.hold(uri);
        if matches!(&hold, Some(TicketHold::Bound(bound)) if bound != binding) {
            return Err(PoolError::BindingMismatch(
                "this launch already bound another session on its host".into(),
            ));
        }
        // Writing over the record would erase the proof that the session is gone.
        if shared
            .launcher
            .stored_binding(&instance.handle, &binding.session_bind_token)
            .await?
            .is_some_and(|stored| stored.unbound)
        {
            return Err(PoolError::BindingMismatch(
                "the host already unbound this binding".into(),
            ));
        }
        shared
            .launcher
            .write_binding(&instance.handle, binding)
            .await?;
        if hold.is_none() {
            shared.reservations.lock().use_released(uri);
        }
        ticket.bind(uri, binding)
    }

    /// Stops the slot's host only if `uri` is still its host and it has no reservation and no open binding. Holds the slot lock throughout.
    pub async fn retire_if_idle(&self, slot: &str, uri: &str) -> Result<Retired, PoolError> {
        let Some(entry) = self.shared.slots.lock().get(slot).cloned() else {
            return Ok(Retired::NotCurrent);
        };
        let mut current = entry.lock.lock().await;
        self.shared.retire_current(&mut current, uri).await
    }

    /// The same for a host this daemon holds no slot entry for; verified by its own record.
    pub async fn retire_detached_if_idle(
        &self,
        slot: &str,
        uri: &str,
    ) -> Result<Retired, PoolError> {
        let shared = &self.shared;
        let entry = shared.slot(slot);
        let mut current = entry.lock.lock().await;
        let retired = shared.retire_current(&mut current, uri).await?;
        if retired != Retired::NotCurrent {
            return Ok(retired);
        }
        match shared.launcher.connect(uri).await {
            Ok(handle) => shared.stop_if_idle(uri, &handle).await,
            Err(error) => match shared.launcher.proven_gone(uri).await? {
                true => Ok(Retired::Stopped),
                false => Err(PoolError::Unverified(format!(
                    "a host that does not answer is not proven gone: {error}"
                ))),
            },
        }
    }
}
