//! Keeps the item registered with whatever bar owns the watcher name, and tells whether one shows it.

use tokio_stream::StreamExt;
use zbus::message::Type;
use zbus::names::{BusName, OwnedUniqueName};
use zbus::zvariant::OwnedValue;
use zbus::{Connection, MatchRule, MessageStream, fdo};

use super::{BusError, bounded};
use crate::TrayState;
use crate::session::Session;

const WATCHER: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";
const DBUS: &str = "org.freedesktop.DBus";

/// What the last look at the watcher found; only a change is logged.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Found {
    NoWatcher,
    NoHost,
    Failed(String),
    Shown,
}

/// Follows the watcher until the bus is gone; returns why.
pub(super) async fn follow(session: &Session, connection: &Connection, name: &str) -> String {
    // The subscriptions come before the first look, so no change is missed in between.
    let mut events = match bounded(subscribe(connection)).await {
        Ok(events) => events,
        Err(error) => return error.to_string(),
    };
    let mut registered_with = None;
    let mut last = None;
    loop {
        let found = look(connection, name, &mut registered_with)
            .await
            .unwrap_or_else(|error| Found::Failed(error.to_string()));
        session.set_state(match found {
            Found::Shown => TrayState::Visible,
            _ => TrayState::Unavailable,
        });
        if last.as_ref() != Some(&found) {
            log(&found);
            last = Some(found);
        }
        match events.next().await {
            Some(Ok(event)) => {
                // Also when the same connection takes the name again: it has forgotten its items.
                if former_owner(&event).is_some_and(|former| {
                    registered_with
                        .as_ref()
                        .is_some_and(|owner| owner.as_str() == former)
                }) {
                    registered_with = None;
                }
            }
            Some(Err(error)) => return error.to_string(),
            None => return "the connection was closed".to_owned(),
        }
    }
}

/// Who lost the watcher's name, if `event` says so.
fn former_owner(event: &zbus::Message) -> Option<String> {
    let header = event.header();
    if header.member()?.as_str() != "NameOwnerChanged" {
        return None;
    }
    let (_, former, _): (String, String, String) = event.body().deserialize().ok()?;
    Some(former).filter(|former| !former.is_empty())
}

fn log(found: &Found) {
    match found {
        Found::Shown => tracing::info!("the tray icon is shown"),
        Found::NoWatcher => tracing::warn!(
            code = "tray_no_watcher",
            "this desktop has no tray for status icons; waiting for one"
        ),
        Found::NoHost => tracing::warn!(
            code = "tray_no_host",
            "status icons are collected but nothing shows them; waiting for a tray"
        ),
        Found::Failed(error) => tracing::warn!(
            code = "tray_register_failed",
            error,
            "the desktop's tray did not take the icon"
        ),
    }
}

async fn subscribe(
    connection: &Connection,
) -> zbus::Result<impl tokio_stream::Stream<Item = zbus::Result<zbus::Message>> + Unpin + use<>> {
    let owner = signal(DBUS, DBUS, "NameOwnerChanged")?.add_arg(WATCHER)?;
    let owner = MessageStream::for_match_rule(owner.build(), connection, None).await?;
    let mut hosts = Vec::new();
    for member in [
        "StatusNotifierHostRegistered",
        "StatusNotifierHostUnregistered",
    ] {
        let rule = signal(WATCHER, WATCHER, member)?.build();
        hosts.push(MessageStream::for_match_rule(rule, connection, None).await?);
    }
    let [registered, unregistered] = <[_; 2]>::try_from(hosts).expect("two signals");
    Ok(owner.merge(registered.merge(unregistered)))
}

fn signal<'m>(
    sender: &'m str,
    interface: &'m str,
    member: &'m str,
) -> zbus::Result<zbus::MatchRuleBuilder<'m>> {
    MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(sender)?
        .interface(interface)?
        .member(member)
}

/// Registers with a watcher that does not know the item yet, then asks it for a host.
async fn look(
    connection: &Connection,
    name: &str,
    registered_with: &mut Option<OwnedUniqueName>,
) -> Result<Found, BusError> {
    let Some(owner) = bounded(watcher_owner(connection)).await? else {
        return Ok(Found::NoWatcher);
    };
    // Calls go to the owner itself: the well-known name could already belong to its successor.
    let destination = Some(BusName::from(owner.inner().clone()));
    if registered_with.as_ref() != Some(&owner) {
        let register = connection.call_method(
            destination.clone(),
            WATCHER_PATH,
            Some(WATCHER),
            "RegisterStatusNotifierItem",
            &name,
        );
        bounded(register).await?;
        *registered_with = Some(owner);
    }
    let host = bounded(async {
        let property = (WATCHER, "IsStatusNotifierHostRegistered");
        let properties = Some("org.freedesktop.DBus.Properties");
        let answer = connection
            .call_method(destination, WATCHER_PATH, properties, "Get", &property)
            .await?;
        Ok(bool::try_from(answer.body().deserialize::<OwnedValue>()?)?)
    });
    Ok(if host.await? {
        Found::Shown
    } else {
        Found::NoHost
    })
}

async fn watcher_owner(connection: &Connection) -> zbus::Result<Option<OwnedUniqueName>> {
    let bus = fdo::DBusProxy::new(connection).await?;
    match bus.get_name_owner(WATCHER.try_into()?).await {
        Ok(owner) => Ok(Some(owner)),
        Err(fdo::Error::NameHasNoOwner(_)) => Ok(None),
        Err(error) => Err(error.into()),
    }
}
