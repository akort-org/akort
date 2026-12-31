//! Tells the local akortd that this desktop is open, and does what its tray asks for.

use std::future::Future;
use std::path::PathBuf;
use std::pin::pin;
use std::time::Duration;

use akort_client::v1::{self, desktop_event::Event};
use akort_client::{BackendMode, ClientError, attach_desktop};
use akort_gpui::session::{BackgroundHost, DesktopSession, TrayIcon};
use gpui::{App, Entity};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::watch;
use tokio_stream::{Stream, StreamExt as _};

use crate::ownership::Ownership;
use crate::quit_fence::QuitFence;
use crate::supervisor::{DEFAULT_DEVICE_ID, DEFAULT_OWNER_PRINCIPAL, Readiness};

const RETRY_INITIAL: Duration = Duration::from_millis(250);
const RETRY_MAX: Duration = Duration::from_secs(5);
const ATTACH_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the window waits for akortd to say whose it is.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresenceEvent {
    Host(BackgroundHost),
    /// Whether the running akortd lets agents run without a sandbox; sent when it changes.
    Containment(Option<bool>),
    Raise,
    Quit,
}

/// How far the first attach got.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Contact {
    Waiting,
    Failing(String),
    /// The akortd that answered cannot serve desktops.
    Incompatible(String),
    /// akortd described itself.
    Settled,
    Quit,
}

/// Attached until it is dropped or the owner quits Akort.
pub struct Presence {
    events: UnboundedReceiver<PresenceEvent>,
    contact: watch::Receiver<Contact>,
}

impl Presence {
    /// Waits, for a bounded time, until it is known whose akortd this is; an error when it was lost before that or cannot serve a desktop.
    pub async fn settled(&self, fence: &QuitFence) -> Result<Readiness, String> {
        let unknown = || fence.owner().get() == Ownership::Unknown;
        let mut contact = self.contact.clone();
        let settled = contact.wait_for(|contact| match contact {
            Contact::Settled | Contact::Quit | Contact::Incompatible(_) => true,
            Contact::Failing(_) => !unknown(),
            Contact::Waiting => false,
        });
        let last = match tokio::time::timeout(SETTLE_TIMEOUT, settled).await {
            Ok(Ok(contact)) => contact.clone(),
            Ok(Err(_)) => return Err("the connection to akortd ended unexpectedly".to_owned()),
            Err(_) => self.contact.borrow().clone(),
        };
        match last {
            Contact::Quit => return Ok(Readiness::QuitRequested),
            Contact::Incompatible(error) => {
                return Err(format!(
                    "the akortd at this endpoint cannot serve desktops ({error}); run the akortd of this release"
                ));
            }
            Contact::Failing(error) if unknown() => {
                return Err(format!(
                    "akortd went away before it said which state directory it serves ({error}); not starting another one"
                ));
            }
            Contact::Waiting => tracing::warn!(
                code = "akortd_supervision_missing",
                ownership = ?fence.owner().get(),
                "akortd did not describe itself in time; its background setting stays locked until it does"
            ),
            Contact::Settled | Contact::Failing(_) => {}
        }
        Ok(Readiness::Attached)
    }
}

pub fn start(
    rt: &tokio::runtime::Runtime,
    mode: BackendMode,
    token_file: Option<PathBuf>,
    fence: QuitFence,
) -> Presence {
    let (events, receiver) = unbounded_channel();
    let (contacted, contact) = watch::channel(Contact::Waiting);
    let instance_id = uuid::Uuid::now_v7().to_string();
    let attach = move || {
        let (mode, token_file) = (mode.clone(), token_file.clone());
        let instance_id = instance_id.clone();
        async move {
            let attach = attach_desktop(
                &mode,
                token_file.as_deref(),
                DEFAULT_OWNER_PRINCIPAL,
                DEFAULT_DEVICE_ID,
                &instance_id,
            );
            tokio::time::timeout(ATTACH_TIMEOUT, attach)
                .await
                .unwrap_or_else(|_| Err(ClientError::Transport("timed out attaching".into())))
        }
    };
    rt.spawn(async move {
        tokio::select! {
            () = events.closed() => {}
            () = stay_attached(attach, &fence, &events, &contacted) => {}
        }
    });
    Presence {
        events: receiver,
        contact,
    }
}

/// Returns only once the owner quit Akort.
async fn stay_attached<A, S, E>(
    attach: impl Fn() -> A,
    fence: &QuitFence,
    events: &UnboundedSender<PresenceEvent>,
    contact: &watch::Sender<Contact>,
) where
    A: Future<Output = Result<S, ClientError>>,
    S: Stream<Item = Result<v1::DesktopEvent, E>>,
    E: std::fmt::Display,
{
    let tell = |event| {
        if events.send(event).is_err() {
            tracing::debug!(?event, "the window is gone already");
        }
    };
    let mut applied = None;
    let mut tell_containment = |next: Option<bool>| {
        if std::mem::replace(&mut applied, next) != next {
            tell(PresenceEvent::Containment(next));
        }
    };
    let mut retry = RETRY_INITIAL;
    let (mut failure_reported, mut incompatible_reported) = (false, false);
    loop {
        // A Quit while no stream was open left only its marker.
        if fence.quit_requested() {
            tell(PresenceEvent::Quit);
            contact.send_replace(Contact::Quit);
            return;
        }
        match attach().await {
            Ok(stream) => {
                contact.send_replace(Contact::Waiting);
                let mut stream = pin!(stream);
                loop {
                    let event = match stream.next().await {
                        Some(Ok(event)) => event.event,
                        Some(Err(error)) => {
                            tracing::info!(%error, "akortd ended the desktop stream; attaching again");
                            contact.send_replace(Contact::Failing(error.to_string()));
                            break;
                        }
                        None => {
                            tracing::info!("the desktop stream ended; attaching again");
                            contact.send_replace(Contact::Failing("its stream ended".to_owned()));
                            break;
                        }
                    };
                    retry = RETRY_INITIAL;
                    (failure_reported, incompatible_reported) = (false, false);
                    match event {
                        Some(Event::Supervision(supervision)) => {
                            if !fence.owner().reported(&supervision.state_dir) {
                                let error = "its supervision report names no state directory";
                                tracing::error!(code = "akortd_state_dir_missing", "{error}");
                                tell(PresenceEvent::Host(BackgroundHost::Unknown));
                                tell_containment(None);
                                contact.send_replace(Contact::Incompatible(error.to_owned()));
                                continue;
                            }
                            let host = host_of(&supervision, fence.owner().get());
                            tell(PresenceEvent::Host(host));
                            tell_containment(supervision.allows_uncontained_workers);
                            contact.send_replace(Contact::Settled);
                        }
                        Some(Event::Raise(_)) => tell(PresenceEvent::Raise),
                        Some(Event::Quit(_)) => {
                            fence.latch_quit();
                            tell(PresenceEvent::Quit);
                            contact.send_replace(Contact::Quit);
                            return;
                        }
                        None => tracing::warn!(
                            code = "desktop_event_unknown",
                            "ignoring a desktop event of a newer akortd"
                        ),
                    }
                }
                fence.owner().stream_ended();
            }
            Err(ClientError::IncompatibleProtocol(error)) => {
                if !std::mem::replace(&mut incompatible_reported, true) {
                    tracing::error!(
                        code = "akortd_without_desktop_service",
                        %error,
                        "this akortd does not serve desktops; its background setting is locked"
                    );
                    tell(PresenceEvent::Host(BackgroundHost::Unknown));
                    tell_containment(None);
                }
                contact.send_replace(Contact::Incompatible(error));
            }
            Err(error) => {
                contact.send_replace(Contact::Failing(error.to_string()));
                if std::mem::replace(&mut failure_reported, true) {
                    tracing::debug!(%error, "still cannot attach to akortd");
                } else {
                    tracing::warn!(
                        code = "desktop_attach_failed",
                        %error,
                        "cannot attach to akortd; trying again"
                    );
                }
            }
        }
        tokio::time::sleep(retry).await;
        retry = (retry * 2).min(RETRY_MAX);
    }
}

fn host_of(supervision: &v1::DesktopSupervision, owner: Ownership) -> BackgroundHost {
    if owner == Ownership::Foreign || !supervision.managed {
        return BackgroundHost::External;
    }
    if owner != Ownership::Ours {
        return BackgroundHost::Unknown;
    }
    let tray = match supervision.tray.map(v1::DesktopTrayState::try_from) {
        None | Some(Ok(v1::DesktopTrayState::Off)) => TrayIcon::Pending,
        Some(Ok(v1::DesktopTrayState::Visible)) => TrayIcon::Visible,
        Some(Ok(v1::DesktopTrayState::Unavailable)) => TrayIcon::Unavailable,
        Some(Err(error)) => {
            tracing::warn!(code = "desktop_tray_state_unknown", %error, "assuming no tray state yet");
            TrayIcon::Pending
        }
    };
    BackgroundHost::Managed { tray }
}

/// Applies what akortd says to the session and the windows of this process.
pub fn follow(presence: Presence, session: Entity<DesktopSession>, cx: &mut App) {
    let mut events = presence.events;
    // What the startup already heard is there before the first frame.
    while let Ok(event) = events.try_recv() {
        apply(event, &session, cx);
    }
    cx.spawn(async move |cx| {
        while let Some(event) = events.recv().await {
            cx.update(|cx| apply(event, &session, cx));
        }
    })
    .detach();
}

fn apply(event: PresenceEvent, session: &Entity<DesktopSession>, cx: &mut App) {
    match event {
        PresenceEvent::Host(host) => {
            session.update(cx, |session, cx| session.set_background_host(host, cx));
        }
        PresenceEvent::Containment(applied) => {
            session.update(cx, |session, cx| {
                session.set_applied_containment(applied, cx);
            });
        }
        PresenceEvent::Raise => raise(session, cx),
        PresenceEvent::Quit => {
            tracing::info!("the owner quit Akort; closing the desktop");
            cx.quit();
        }
    }
}

/// The main window, or any other one that is still open.
fn raise(session: &Entity<DesktopSession>, cx: &mut App) {
    let main = session.read(cx).main_window_id;
    let windows = cx.windows();
    let target = windows
        .iter()
        .find(|window| Some(window.window_id()) == main)
        .or_else(|| windows.first());
    let Some(target) = target else {
        tracing::warn!(code = "desktop_raise_failed", "no window is open to raise");
        return;
    };
    match target.update(cx, |_, window, _| window.activate_window()) {
        Ok(()) => tracing::info!(
            "asked the system to raise the window; Wayland may only mark it as wanting attention"
        ),
        Err(error) => {
            tracing::warn!(code = "desktop_raise_failed", %error, "cannot raise the window");
        }
    }
}

#[cfg(test)]
mod containment_tests;
#[cfg(test)]
mod tests;
