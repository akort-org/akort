use tokio::sync::{mpsc, watch};

use crate::menu::{self, ItemId};
use crate::{TrayCommand, TrayPort, TrayState, TrayView};

/// Everything a backend gets: what to show, where clicks go, where to report, when to leave.
pub(crate) struct Session {
    pub(crate) view: watch::Receiver<TrayView>,
    pub(crate) clicks: Clicks,
    pub(crate) stop: Stop,
    state: watch::Sender<TrayState>,
}

impl Session {
    /// The tray must leave when the returned guard is dropped.
    pub(crate) fn new(port: TrayPort) -> (Self, StopGuard) {
        let (guard, stop) = watch::channel(());
        let session = Self {
            clicks: Clicks {
                view: port.view.clone(),
                commands: port.commands,
            },
            view: port.view,
            stop: Stop(stop),
            state: port.state,
        };
        (session, StopGuard(guard))
    }

    pub(crate) fn set_state(&self, state: TrayState) {
        set_state(&self.state, state);
    }

    pub(crate) fn state(&self) -> watch::Sender<TrayState> {
        self.state.clone()
    }

    /// Calls `notify` from a thread of its own: `Wake::View` at once and after every view change, then `Wake::Stop` last.
    #[cfg(any(windows, target_os = "macos", test))]
    pub(crate) fn relay(
        &self,
        notify: impl Fn(Wake) + Send + 'static,
    ) -> std::io::Result<std::thread::JoinHandle<()>> {
        let mut view = self.view.clone();
        let mut stop = self.stop.clone();
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        std::thread::Builder::new()
            .name("akort-tray-relay".to_owned())
            .spawn(move || {
                runtime.block_on(async {
                    view.mark_changed();
                    loop {
                        tokio::select! {
                            biased;
                            () = stop.requested() => return notify(Wake::Stop),
                            () = view_changed(&mut view) => notify(Wake::View),
                        }
                    }
                });
            })
    }
}

pub(crate) fn set_state(sender: &watch::Sender<TrayState>, state: TrayState) {
    sender.send_if_modified(|current| std::mem::replace(current, state) != state);
}

/// Waits for the next view; for ever once nobody can change it any more.
pub(crate) async fn view_changed(view: &mut watch::Receiver<TrayView>) {
    if view.changed().await.is_err() {
        std::future::pending().await
    }
}

/// Why a message loop is woken.
#[cfg(any(windows, target_os = "macos", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Wake {
    View,
    Stop,
}

pub(crate) struct StopGuard(
    #[expect(dead_code, reason = "held only to be dropped")] watch::Sender<()>,
);

#[derive(Clone)]
pub(crate) struct Stop(watch::Receiver<()>);

impl Stop {
    pub(crate) async fn requested(&mut self) {
        while self.0.changed().await.is_ok() {}
    }
}

/// Turns clicks into commands by the view of that moment.
#[derive(Clone)]
pub(crate) struct Clicks {
    view: watch::Receiver<TrayView>,
    commands: mpsc::UnboundedSender<TrayCommand>,
}

impl Clicks {
    pub(crate) fn view(&self) -> TrayView {
        self.view.borrow().clone()
    }

    /// A click on the icon itself: the default item. On macOS that click opens the menu.
    #[cfg(any(not(target_os = "macos"), test))]
    pub(crate) fn icon(&self, activation_token: Option<String>) {
        self.item(ItemId::Open, activation_token);
    }

    pub(crate) fn item(&self, id: ItemId, activation_token: Option<String>) {
        let Some(command) = menu::command(id, &self.view.borrow(), activation_token) else {
            tracing::debug!(?id, "a click on a disabled tray item");
            return;
        };
        if self.commands.send(command).is_err() {
            tracing::warn!(
                code = "tray_command_dropped",
                ?id,
                "nobody receives tray commands any more"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc as std_mpsc;
    use std::time::Duration;

    use super::*;
    use crate::TrayActions;

    fn session() -> (
        Session,
        StopGuard,
        watch::Sender<TrayView>,
        mpsc::UnboundedReceiver<TrayCommand>,
    ) {
        let (view_tx, view) = watch::channel(TrayView::default());
        let (commands, commands_rx) = mpsc::unbounded_channel();
        let (state, _) = watch::channel(TrayState::Hidden);
        let (session, guard) = Session::new(TrayPort {
            view,
            commands,
            state,
        });
        (session, guard, view_tx, commands_rx)
    }

    #[test]
    fn the_relay_reports_the_first_view_every_change_and_the_stop() {
        let (session, guard, view, _commands) = session();
        let (tx, rx) = std_mpsc::channel();
        let relay = session.relay(move |wake| tx.send(wake).unwrap()).unwrap();
        let next = || rx.recv_timeout(Duration::from_secs(5));
        assert_eq!(next(), Ok(Wake::View));
        view.send_modify(|view| view.visible = true);
        assert_eq!(next(), Ok(Wake::View));
        drop(guard);
        assert_eq!(next(), Ok(Wake::Stop));
        assert_eq!(next(), Err(std_mpsc::RecvTimeoutError::Disconnected));
        relay.join().unwrap();
    }

    #[test]
    fn the_relay_still_reports_the_stop_after_the_view_sender_is_gone() {
        let (session, guard, view, _commands) = session();
        let (tx, rx) = std_mpsc::channel();
        let relay = session.relay(move |wake| tx.send(wake).unwrap()).unwrap();
        drop(view);
        drop(guard);
        let last = std::iter::from_fn(|| rx.recv_timeout(Duration::from_secs(5)).ok()).last();
        assert_eq!(last, Some(Wake::Stop));
        relay.join().unwrap();
    }

    #[test]
    fn clicks_follow_the_view_of_the_moment() {
        let (session, _guard, view, mut commands) = session();
        session.clicks.icon(Some("token".to_owned()));
        session.clicks.item(ItemId::Quit, None);
        view.send_modify(|view| view.actions = TrayActions::QuitOnly);
        session.clicks.icon(None);
        session.clicks.item(ItemId::Quit, None);
        view.send_modify(|view| view.actions = TrayActions::None);
        session.clicks.icon(None);
        session.clicks.item(ItemId::Quit, None);
        let open = TrayCommand::Open {
            activation_token: Some("token".to_owned()),
        };
        assert_eq!(commands.try_recv(), Ok(open));
        assert_eq!(commands.try_recv(), Ok(TrayCommand::Quit));
        assert_eq!(commands.try_recv(), Ok(TrayCommand::Quit));
        assert!(commands.try_recv().is_err());
    }
}
