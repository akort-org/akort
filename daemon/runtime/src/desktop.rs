//! Which desktop windows are attached to this akortd, and when a desktop-managed one is no longer needed.

use std::collections::HashMap;
use std::path::Path;
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use akort_proto::v1;
use akort_proto::v1::desktop_event::Event;
use akort_rpc::v1::desktop_service_server::DesktopService;
use parking_lot::Mutex;
use tokio::sync::Notify;
use tokio::time::Instant;
use tokio_stream::Stream;
use tonic::{Request, Response, Status};

use crate::mesh;
use crate::mesh::policy::Rpc;
use crate::server::AkortService;

#[cfg(test)]
mod containment_tests;
#[cfg(test)]
mod tests;

/// How long a managed akortd waits for a desktop to come back after the last one left.
pub const DETACH_GRACE: Duration = Duration::from_secs(5);
/// How long a managed akortd waits for its first desktop once it can serve one.
pub const STARTUP_GRACE: Duration = Duration::from_secs(60);
pub const MAX_INSTANCE_ID_BYTES: usize = 128;

/// Events owed to one desktop. Repeats collapse, so a desktop that stops reading costs no memory.
struct Attached {
    generation: u64,
    supervision: bool,
    raise: bool,
    quit: bool,
    waker: Option<Waker>,
}

struct State {
    managed: bool,
    tray: v1::DesktopTrayState,
    attached: HashMap<String, Attached>,
    last_generation: u64,
    closing: bool,
    /// Start of the current stretch without a desktop, and how long it may last.
    idle_since: Instant,
    idle_grace: Duration,
    idle_epoch: u64,
}

impl State {
    fn wake_all(&mut self) {
        for entry in self.attached.values_mut() {
            if let Some(waker) = entry.waker.take() {
                waker.wake();
            }
        }
    }

    fn supervision_changed(&mut self) {
        for entry in self.attached.values_mut() {
            entry.supervision = true;
        }
        self.wake_all();
    }
}

enum Idle {
    /// Nothing to time until the hub changes.
    No,
    Until {
        deadline: Instant,
        epoch: u64,
    },
}

pub struct DesktopHub {
    state: Mutex<State>,
    changed: Notify,
}

impl Default for DesktopHub {
    fn default() -> Self {
        Self::new()
    }
}

impl DesktopHub {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State {
                managed: false,
                tray: v1::DesktopTrayState::Off,
                attached: HashMap::new(),
                last_generation: 0,
                closing: false,
                idle_since: Instant::now(),
                idle_grace: STARTUP_GRACE,
                idle_epoch: 0,
            }),
            changed: Notify::new(),
        }
    }

    /// Counts `instance_id` as attached until the stream is dropped; `Unavailable` once this akortd is stopping.
    pub fn attach(self: &Arc<Self>, instance_id: String) -> Result<DesktopEvents, Status> {
        let mut state = self.state.lock();
        if state.closing {
            return Err(Status::unavailable("akortd is stopping"));
        }
        state.last_generation += 1;
        let generation = state.last_generation;
        let replaced = state.attached.insert(
            instance_id.clone(),
            Attached {
                generation,
                supervision: true,
                raise: false,
                quit: false,
                waker: None,
            },
        );
        if let Some(waker) = replaced.and_then(|entry| entry.waker) {
            waker.wake();
        }
        drop(state);
        self.changed.notify_waiters();
        Ok(DesktopEvents {
            hub: Arc::clone(self),
            instance_id,
            generation,
            state_dir: String::new(),
            allows_uncontained_workers: None,
        })
    }

    /// Marks this akortd as started by a desktop, so it may end with the last window. Called once it can serve one: `STARTUP_GRACE` runs from here, not from a slow boot.
    pub fn set_managed(&self) {
        let mut state = self.state.lock();
        if state.last_generation == 0 {
            state.idle_since = Instant::now();
            state.idle_epoch += 1;
        }
        if !state.managed {
            state.managed = true;
            state.supervision_changed();
        }
        drop(state);
        self.changed.notify_waiters();
    }

    pub fn set_tray(&self, tray: v1::DesktopTrayState) {
        let mut state = self.state.lock();
        if state.tray != tray {
            state.tray = tray;
            state.supervision_changed();
        }
    }

    /// Asks the desktop that attached last to come forward; `false` when there is none.
    pub fn raise(&self) -> bool {
        let mut state = self.state.lock();
        if state.closing {
            return false;
        }
        let latest = state
            .attached
            .values_mut()
            .max_by_key(|entry| entry.generation);
        let Some(entry) = latest else {
            return false;
        };
        entry.raise = true;
        if let Some(waker) = entry.waker.take() {
            waker.wake();
        }
        true
    }

    /// How often a desktop has attached so far, reattachments included.
    pub fn attachments(&self) -> u64 {
        self.state.lock().last_generation
    }

    /// Sends Quit to every desktop and ends its stream; nothing attaches afterwards.
    pub fn quit(&self) {
        self.stop(true);
    }

    /// Ends every stream without Quit, except for a Quit already owed; nothing attaches afterwards.
    pub fn close(&self) {
        self.stop(false);
    }

    fn stop(&self, quit: bool) {
        let mut state = self.state.lock();
        state.closing = true;
        if quit {
            for entry in state.attached.values_mut() {
                entry.quit = true;
            }
        }
        state.wake_all();
        drop(state);
        self.changed.notify_waiters();
    }

    fn idle(&self) -> Idle {
        let state = self.state.lock();
        if !state.managed || state.closing || !state.attached.is_empty() {
            return Idle::No;
        }
        Idle::Until {
            deadline: state.idle_since + state.idle_grace,
            epoch: state.idle_epoch,
        }
    }

    /// Closes the hub if it is still in the idle stretch `epoch`; an attach that came first wins.
    fn expire(&self, epoch: u64) -> bool {
        let mut state = self.state.lock();
        let still_idle = !state.closing && state.attached.is_empty() && state.idle_epoch == epoch;
        state.closing |= still_idle;
        still_idle
    }

    /// Resolves once a managed akortd has outlived its desktops and `keep_running` is off; it is closed by then.
    pub async fn abandoned(&self, keep_running: impl Fn() -> bool) {
        let mut kept_epoch = None;
        loop {
            let mut changed = pin!(self.changed.notified());
            changed.as_mut().enable();
            let Idle::Until { deadline, epoch } = self.idle() else {
                changed.await;
                continue;
            };
            if kept_epoch == Some(epoch) {
                changed.await;
                continue;
            }
            if Instant::now() < deadline {
                tokio::select! {
                    () = tokio::time::sleep_until(deadline) => {}
                    () = changed => {}
                }
                continue;
            }
            if keep_running() {
                kept_epoch = Some(epoch);
            } else if self.expire(epoch) {
                return;
            }
        }
    }
}

/// One attached desktop's events; dropping it detaches the desktop.
pub struct DesktopEvents {
    hub: Arc<DesktopHub>,
    instance_id: String,
    generation: u64,
    state_dir: String,
    allows_uncontained_workers: Option<bool>,
}

impl DesktopEvents {
    /// Describes the akortd in every supervision event: its state directory, and whether agents run without a sandbox.
    fn of(mut self, state_dir: String, allows_uncontained_workers: bool) -> Self {
        self.state_dir = state_dir;
        self.allows_uncontained_workers = Some(allows_uncontained_workers);
        self
    }
}

impl Stream for DesktopEvents {
    type Item = Result<v1::DesktopEvent, Status>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut guard = self.hub.state.lock();
        let state = &mut *guard;
        let Some(entry) = state
            .attached
            .get_mut(&self.instance_id)
            .filter(|entry| entry.generation == self.generation)
        else {
            return Poll::Ready(None);
        };
        let event = if std::mem::take(&mut entry.quit) {
            Event::Quit(v1::QuitDesktop {})
        } else if state.closing {
            return Poll::Ready(None);
        } else if std::mem::take(&mut entry.supervision) {
            Event::Supervision(v1::DesktopSupervision {
                managed: state.managed,
                tray: Some(state.tray as i32),
                state_dir: self.state_dir.clone(),
                allows_uncontained_workers: self.allows_uncontained_workers,
            })
        } else if std::mem::take(&mut entry.raise) {
            Event::Raise(v1::RaiseDesktop {})
        } else {
            entry.waker = Some(cx.waker().clone());
            return Poll::Pending;
        };
        Poll::Ready(Some(Ok(v1::DesktopEvent { event: Some(event) })))
    }
}

impl Drop for DesktopEvents {
    fn drop(&mut self) {
        let mut state = self.hub.state.lock();
        let current = state
            .attached
            .get(&self.instance_id)
            .is_some_and(|entry| entry.generation == self.generation);
        if !current {
            return;
        }
        state.attached.remove(&self.instance_id);
        if state.attached.is_empty() {
            state.idle_since = Instant::now();
            state.idle_grace = DETACH_GRACE;
            state.idle_epoch += 1;
        }
        drop(state);
        self.hub.changed.notify_waiters();
    }
}

/// The desktop compares this with the canonical form of its own state directory.
fn canonical(state_dir: &Path) -> Result<String, Status> {
    let canonical = std::fs::canonicalize(state_dir).map_err(|error| {
        tracing::error!(code = "state_dir_unresolved", %error, "cannot tell a desktop the state directory");
        Status::internal("the state directory cannot be resolved")
    })?;
    if canonical.to_str().is_none() {
        tracing::warn!(
            code = "state_dir_not_unicode",
            path = %canonical.display(),
            "a desktop gets the state directory with replacement characters"
        );
    }
    Ok(canonical.to_string_lossy().into_owned())
}

#[tonic::async_trait]
impl DesktopService for AkortService {
    type AttachDesktopStream = mesh::Revocable<DesktopEvents>;

    async fn attach_desktop(
        &self,
        request: Request<v1::AttachDesktopRequest>,
    ) -> Result<Response<Self::AttachDesktopStream>, Status> {
        let actor = self.authenticate(&request).await?;
        let authz = self.daemon.mesh().subscribe_authz(&actor.device);
        self.gate(&request, &actor, Rpc::AttachDesktop)?;
        if self.daemon.is_device_revoked(&actor.device) {
            return Err(Status::permission_denied("device revoked"));
        }
        let instance_id = request.into_inner().instance_id;
        if instance_id.is_empty() || instance_id.len() > MAX_INSTANCE_ID_BYTES {
            return Err(Status::invalid_argument(format!(
                "instance_id must be 1 to {MAX_INSTANCE_ID_BYTES} bytes"
            )));
        }
        let state_dir = canonical(self.daemon.state_dir())?;
        let events = self
            .daemon
            .desktop()
            .attach(instance_id)?
            .of(state_dir, self.daemon.allow_uncontained_local_workers());
        Ok(Response::new(mesh::revocable(authz, events)))
    }
}
