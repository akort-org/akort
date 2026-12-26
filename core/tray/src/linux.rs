//! The icon as a StatusNotifierItem on the session bus, its menu as com.canonical.dbusmenu.

mod item;
mod menu;
#[cfg(test)]
mod tests;
mod watcher;

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::timeout;
use zbus::Connection;

use self::item::Item;
use self::menu::Menu;
use crate::session::{Clicks, Session, view_changed};
use crate::{TrayState, TrayView};

/// The longest wait for one answer from the bus or from another program on it.
const BUS_TIMEOUT: Duration = Duration::from_secs(5);
/// For taking the name off the bus; closing the connection does the same.
const RELEASE_TIMEOUT: Duration = Duration::from_secs(1);

pub(crate) enum Bus {
    /// `DBUS_SESSION_BUS_ADDRESS`, else the user's bus in the runtime directory.
    Session,
    #[cfg(test)]
    Address(String),
}

#[derive(Debug, thiserror::Error)]
enum BusError {
    #[error("no answer within {BUS_TIMEOUT:?}")]
    Timeout,
    #[error(transparent)]
    Bus(#[from] zbus::Error),
}

pub(crate) fn run(session: Session, bus: Bus) {
    match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime.block_on(serve(session, bus)),
        Err(error) => {
            tracing::warn!(code = "tray_runtime_failed", %error, "running without a tray icon");
            session.set_state(TrayState::Unavailable);
        }
    }
}

enum End {
    Stop,
    Hidden,
    Lost,
}

/// One connection for each time the icon is shown: only a name that leaves the bus takes the icon away.
async fn serve(mut session: Session, bus: Bus) {
    let mut stop = session.stop.clone();
    loop {
        session.set_state(TrayState::Hidden);
        tokio::select! {
            biased;
            () = stop.requested() => return,
            () = visible(&mut session.view) => {}
        }
        let name = item_name();
        let connection = tokio::select! {
            biased;
            () = stop.requested() => return,
            connection = bounded(connect(&bus)) => match connection {
                Ok(connection) => connection,
                Err(error) => {
                    tracing::warn!(code = "tray_no_session_bus", %error, "no session bus, so no tray icon");
                    return session.set_state(TrayState::Unavailable);
                }
            },
        };
        let end = tokio::select! {
            biased;
            () = stop.requested() => End::Stop,
            end = show(&session, &connection, &name) => end,
        };
        if !matches!(end, End::Lost) {
            release(connection, &name).await;
        }
        match end {
            End::Stop => return,
            End::Hidden => {}
            End::Lost => return session.set_state(TrayState::Unavailable),
        }
    }
}

async fn visible(view: &mut watch::Receiver<TrayView>) {
    while !view.borrow_and_update().visible {
        view_changed(view).await;
    }
}

fn item_name() -> String {
    format!("org.kde.StatusNotifierItem-{}-1", std::process::id())
}

async fn connect(bus: &Bus) -> zbus::Result<Connection> {
    let builder = match bus {
        Bus::Session => zbus::connection::Builder::session()?,
        #[cfg(test)]
        Bus::Address(address) => zbus::connection::Builder::address(address.as_str())?,
    };
    builder.build().await
}

/// Returns when the icon must go or the bus is gone.
async fn show(session: &Session, connection: &Connection, name: &str) -> End {
    let revision = Arc::default();
    let shared = Shared {
        clicks: session.clicks.clone(),
        token: Arc::default(),
    };
    let item = Item::new(shared.clone());
    let menu = Menu::new(shared, Arc::clone(&revision));
    if let Err(error) = bounded(publish(connection, name, item, menu)).await {
        tracing::warn!(code = "tray_publish_failed", %error, "the session bus refused the tray icon");
        return End::Lost;
    }
    tokio::select! {
        end = follow_view(session.view.clone(), connection, &revision) => end,
        error = watcher::follow(session, connection, name) => {
            tracing::warn!(code = "tray_bus_lost", error, "the session bus is gone, and the tray icon with it");
            End::Lost
        }
    }
}

/// The objects come before the name: a program that sees the name may call them.
async fn publish(connection: &Connection, name: &str, item: Item, menu: Menu) -> zbus::Result<()> {
    let server = connection.object_server();
    server.at(item::PATH, item).await?;
    server.at(menu::PATH, menu).await?;
    connection.request_name(name).await
}

async fn follow_view(
    mut view: watch::Receiver<TrayView>,
    connection: &Connection,
    revision: &menu::Revision,
) -> End {
    loop {
        view_changed(&mut view).await;
        let now = view.borrow_and_update().clone();
        if !now.visible {
            return End::Hidden;
        }
        let announced = bounded(async {
            item::announce(connection).await?;
            menu::announce(connection, revision, &now).await
        });
        if let Err(error) = announced.await {
            tracing::warn!(code = "tray_update_failed", %error, "the tray may show an old status");
        }
    }
}

async fn release(connection: Connection, name: &str) {
    let released = timeout(RELEASE_TIMEOUT, async {
        connection.release_name(name).await?;
        connection.close().await
    });
    match released.await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            tracing::warn!(code = "tray_release_failed", %error, "the tray icon goes with the bus connection")
        }
        Err(_) => tracing::warn!(
            code = "tray_release_failed",
            error = "timeout",
            "the tray icon goes with the bus connection"
        ),
    }
}

async fn bounded<T>(call: impl Future<Output = zbus::Result<T>>) -> Result<T, BusError> {
    let answer = timeout(BUS_TIMEOUT, call).await;
    Ok(answer.map_err(|_| BusError::Timeout)??)
}

/// What a click on the icon and one in its menu have in common.
#[derive(Clone)]
struct Shared {
    clicks: Clicks,
    token: Arc<Mutex<Option<String>>>,
}

impl Shared {
    fn offer_token(&self, token: String) {
        *self.token() = Some(token).filter(|token| !token.is_empty());
    }

    /// A token is good for one activation.
    fn take_token(&self) -> Option<String> {
        self.token().take()
    }

    fn token(&self) -> std::sync::MutexGuard<'_, Option<String>> {
        self.token.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
