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
use tokio_stream::{Stream, StreamExt as _};

use crate::quit_fence::QuitFence;
use crate::supervisor::{DEFAULT_DEVICE_ID, DEFAULT_OWNER_PRINCIPAL};

const RETRY_INITIAL: Duration = Duration::from_millis(250);
const RETRY_MAX: Duration = Duration::from_secs(5);
/// An akortd without the service only gains it through an update.
const RETRY_INCOMPATIBLE: Duration = Duration::from_secs(60);
const ATTACH_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresenceEvent {
    Host(BackgroundHost),
    Raise,
    Quit,
}

/// Stays attached until the returned receiver is dropped or the owner quits Akort.
pub fn start(
    rt: &tokio::runtime::Runtime,
    mode: BackendMode,
    token_file: Option<PathBuf>,
    fence: QuitFence,
) -> UnboundedReceiver<PresenceEvent> {
    let (events, receiver) = unbounded_channel();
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
            () = stay_attached(attach, &fence, &events) => {}
        }
    });
    receiver
}

/// Returns only once the owner quit Akort.
async fn stay_attached<A, S, E>(
    attach: impl Fn() -> A,
    fence: &QuitFence,
    events: &UnboundedSender<PresenceEvent>,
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
    let mut retry = RETRY_INITIAL;
    let (mut failure_reported, mut incompatible_reported) = (false, false);
    loop {
        // A Quit while no stream was open left only its marker.
        if fence.quit_requested() {
            tell(PresenceEvent::Quit);
            return;
        }
        match attach().await {
            Ok(stream) => {
                let mut stream = pin!(stream);
                loop {
                    let event = match stream.next().await {
                        Some(Ok(event)) => event.event,
                        Some(Err(error)) => {
                            tracing::info!(%error, "akortd ended the desktop stream; attaching again");
                            break;
                        }
                        None => {
                            tracing::info!("the desktop stream ended; attaching again");
                            break;
                        }
                    };
                    retry = RETRY_INITIAL;
                    (failure_reported, incompatible_reported) = (false, false);
                    match event {
                        Some(Event::Supervision(supervision)) => {
                            fence.check_state_dir(&supervision.state_dir);
                            let host = host_of(&supervision, fence.foreign_daemon());
                            tell(PresenceEvent::Host(host));
                        }
                        Some(Event::Raise(_)) => tell(PresenceEvent::Raise),
                        Some(Event::Quit(_)) => {
                            fence.latch_quit();
                            tell(PresenceEvent::Quit);
                            return;
                        }
                        None => tracing::warn!(
                            code = "desktop_event_unknown",
                            "ignoring a desktop event of a newer akortd"
                        ),
                    }
                }
            }
            Err(ClientError::IncompatibleProtocol(error)) => {
                if !std::mem::replace(&mut incompatible_reported, true) {
                    tracing::warn!(
                        code = "akortd_without_desktop_service",
                        %error,
                        "this akortd cannot tell whether windows are open; it keeps running after the last one"
                    );
                }
                tell(PresenceEvent::Host(BackgroundHost::External));
                tokio::time::sleep(RETRY_INCOMPATIBLE).await;
                continue;
            }
            Err(error) => {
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

fn host_of(supervision: &v1::DesktopSupervision, foreign: bool) -> BackgroundHost {
    if foreign || !supervision.managed {
        return BackgroundHost::External;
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
pub fn follow(
    mut events: UnboundedReceiver<PresenceEvent>,
    session: Entity<DesktopSession>,
    cx: &mut App,
) {
    cx.spawn(async move |cx| {
        while let Some(event) = events.recv().await {
            cx.update(|cx| match event {
                PresenceEvent::Host(host) => {
                    session.update(cx, |session, cx| session.set_background_host(host, cx));
                }
                PresenceEvent::Raise => raise(&session, cx),
                PresenceEvent::Quit => {
                    tracing::info!("the owner quit Akort; closing the desktop");
                    cx.quit();
                }
            });
        }
    })
    .detach();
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
mod tests;
