use std::collections::HashMap;
use std::sync::mpsc as std_mpsc;
use std::time::Duration;

use serde::Serialize;
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;
use tokio_stream::StreamExt;
use zbus::zvariant::{DynamicType, OwnedValue, Value};
use zbus::{Connection, MatchRule, Message, MessageStream};

use self::bus::{PrivateBus, Watcher};
use super::{Bus, item, item_name, menu, run};
use crate::{TrayActions, TrayCommand, TrayPort, TrayState, TrayView, host, icon};

mod bus;

const LIMIT: Duration = Duration::from_secs(10);
const ITEM: &str = "org.kde.StatusNotifierItem";
const MENU: &str = "com.canonical.dbusmenu";

/// A tray whose worker waits until the test lets it finish.
struct Tray {
    view: watch::Sender<TrayView>,
    commands: mpsc::UnboundedReceiver<TrayCommand>,
    state: watch::Receiver<TrayState>,
    finish: std_mpsc::Sender<()>,
    host: tokio::task::JoinHandle<u32>,
}

fn view(visible: bool) -> TrayView {
    TrayView {
        visible,
        status: "Akort · Running".to_owned(),
        actions: TrayActions::All,
    }
}

impl Tray {
    fn start(address: &str, first: TrayView) -> Self {
        let (view, view_rx) = watch::channel(first);
        let (commands_tx, commands) = mpsc::unbounded_channel();
        let (state_tx, state) = watch::channel(TrayState::Hidden);
        let (finish, finished) = std_mpsc::channel();
        let port = TrayPort {
            view: view_rx,
            commands: commands_tx,
            state: state_tx,
        };
        let bus = Bus::Address(address.to_owned());
        let host = tokio::task::spawn_blocking(move || {
            let worker = move || {
                finished
                    .recv_timeout(LIMIT * 3)
                    .expect("the test let the worker finish");
                7
            };
            host::beside(port, worker, |session| run(session, bus))
        });
        Self {
            view,
            commands,
            state,
            finish,
            host,
        }
    }

    async fn becomes(&mut self, wanted: TrayState) {
        let reached = timeout(LIMIT, self.state.wait_for(|state| *state == wanted));
        let reached = reached.await.map(|state| state.is_ok());
        let now = *self.state.borrow();
        assert_eq!(reached, Ok(true), "wanted {wanted:?}, still {now:?}");
    }

    async fn command(&mut self) -> Option<TrayCommand> {
        timeout(LIMIT, self.commands.recv())
            .await
            .expect("a command")
    }

    async fn finish(self) {
        self.finish.send(()).unwrap();
        let value = timeout(LIMIT, self.host).await.expect("host returned");
        assert_eq!(value.unwrap(), 7);
    }
}

async fn call<B>(bus: &Connection, path: &str, interface: &str, method: &str, body: &B) -> Message
where
    B: Serialize + DynamicType,
{
    try_call(bus, path, interface, method, body).await.unwrap()
}

async fn try_call<B>(
    bus: &Connection,
    path: &str,
    interface: &str,
    method: &str,
    body: &B,
) -> zbus::Result<Message>
where
    B: Serialize + DynamicType,
{
    let name = item_name();
    let answer = bus.call_method(Some(name.as_str()), path, Some(interface), method, body);
    timeout(LIMIT, answer).await.expect("an answer")
}

async fn property(bus: &Connection, path: &str, interface: &str, name: &str) -> OwnedValue {
    let properties = "org.freedesktop.DBus.Properties";
    let answer = call(bus, path, properties, "Get", &(interface, name)).await;
    answer.body().deserialize().unwrap()
}

async fn text(bus: &Connection, path: &str, interface: &str, name: &str) -> String {
    let value = property(bus, path, interface, name).await;
    String::try_from(value).unwrap()
}

type Pixmap = (i32, i32, Vec<u8>);
type Properties = HashMap<String, OwnedValue>;
type Updated = Vec<(i32, Properties)>;
type Removed = Vec<(i32, Vec<String>)>;

fn string(value: &OwnedValue) -> String {
    value.downcast_ref().unwrap()
}

fn shown(properties: &Properties) -> (Option<String>, Option<bool>) {
    let label = properties.get("label").map(string);
    let enabled = properties.get("enabled").map(|on| on.try_into().unwrap());
    (label, enabled)
}

fn label(text: &str, enabled: bool) -> (Option<String>, Option<bool>) {
    (Some(text.to_owned()), Some(enabled))
}

async fn layout(bus: &Connection, depth: i32) -> (u32, Vec<(i32, Properties)>) {
    let names: Vec<String> = Vec::new();
    let answer = call(bus, menu::PATH, MENU, "GetLayout", &(0, depth, names)).await;
    let body = answer.body();
    assert_eq!(body.signature().unwrap().as_str(), "u(ia{sv}av)");
    let (revision, (id, root, children)): (u32, (i32, Properties, Vec<OwnedValue>)) =
        body.deserialize().unwrap();
    assert_eq!(id, 0);
    assert_eq!(string(&root["children-display"]), "submenu");
    let children = children.into_iter().map(|child| {
        let child: (i32, Properties, Vec<OwnedValue>) = child.try_into().unwrap();
        assert!(child.2.is_empty());
        (child.0, child.1)
    });
    (revision, children.collect())
}

async fn click(bus: &Connection, id: i32) {
    let event = (id, "clicked", Value::from(0), 0u32);
    call(bus, menu::PATH, MENU, "Event", &event).await;
}

async fn offer_token(bus: &Connection, token: &str) {
    call(bus, item::PATH, ITEM, "ProvideXdgActivationToken", &token).await;
}

fn open(token: Option<&str>) -> Option<TrayCommand> {
    Some(TrayCommand::Open {
        activation_token: token.map(str::to_owned),
    })
}

/// A shown tray on a bus of its own; `None` (said on stderr) without dbus-daemon.
async fn shown_tray() -> Option<(PrivateBus, Watcher, Connection, Tray)> {
    let bus = PrivateBus::start()?;
    let mut watcher = Watcher::start(&bus, true).await;
    let client = bus.connect().await;
    let mut tray = Tray::start(&bus.address, view(true));
    assert_eq!(watcher.registered().await, item_name());
    tray.becomes(TrayState::Visible).await;
    Some((bus, watcher, client, tray))
}

#[tokio::test]
async fn the_item_registers_and_describes_itself() {
    let Some((_bus, _watcher, client, tray)) = shown_tray().await else {
        return;
    };
    let item = async |name| property(&client, item::PATH, ITEM, name).await;
    for (name, expected) in [
        ("Category", "ApplicationStatus"),
        ("Id", "akort"),
        ("Title", "Akort"),
        ("Status", "Active"),
        ("IconName", ""),
    ] {
        assert_eq!(text(&client, item::PATH, ITEM, name).await, expected);
    }
    assert_eq!(item("ItemIsMenu").await, OwnedValue::from(false));
    assert_eq!(item("WindowId").await, OwnedValue::from(0i32));
    let path = zbus::zvariant::OwnedObjectPath::try_from(item("Menu").await).unwrap();
    assert_eq!(path.as_str(), "/MenuBar");

    let icons = item("IconPixmap").await;
    assert_eq!(icons.value_signature().as_str(), "a(iiay)");
    let icons: Vec<Pixmap> = icons.try_into().unwrap();
    let expected: Vec<Pixmap> = icon::bitmaps()
        .map(|image| {
            let image = image.unwrap();
            let size = image.size as i32;
            (size, size, icon::argb32_be(&image))
        })
        .collect();
    assert_eq!(expected.len(), 8);
    assert!(icons == expected, "the pixmaps are not the premade icons");

    let tip = item("ToolTip").await;
    assert_eq!(tip.value_signature().as_str(), "(sa(iiay)ss)");
    let tip: (String, Vec<Pixmap>, String, String) = tip.try_into().unwrap();
    assert_eq!(
        (tip.2.as_str(), tip.3.as_str()),
        ("Akort", "Akort · Running")
    );
    tray.finish().await;
}

#[tokio::test]
async fn the_menu_has_a_header_open_and_quit() {
    let Some((_bus, _watcher, client, tray)) = shown_tray().await else {
        return;
    };
    let version = property(&client, menu::PATH, MENU, "Version").await;
    assert_eq!(version, OwnedValue::from(3u32));
    assert_eq!(layout(&client, 0).await, (0, Vec::new()));
    let (_, items) = layout(&client, -1).await;
    let ids: Vec<i32> = items.iter().map(|item| item.0).collect();
    assert_eq!(ids, [1, 2, 3, 4, 5]);
    let texts = [&items[0], &items[2], &items[4]].map(|item| shown(&item.1));
    let expected = [
        label("Akort · Running", false),
        label("Open Akort", true),
        label("Quit Akort", true),
    ];
    assert_eq!(texts, expected);
    for separator in [&items[1], &items[3]] {
        assert_eq!(string(&separator.1["type"]), "separator");
    }

    let wanted = (vec![5, 99], vec!["label"]);
    let answer = call(&client, menu::PATH, MENU, "GetGroupProperties", &wanted).await;
    let group: Vec<(i32, Properties)> = answer.body().deserialize().unwrap();
    assert_eq!(group.len(), 1);
    assert_eq!(shown(&group[0].1), (Some("Quit Akort".to_owned()), None));
    let answer = call(&client, menu::PATH, MENU, "GetProperty", &(3, "label")).await;
    let open: OwnedValue = answer.body().deserialize().unwrap();
    assert_eq!(String::try_from(open).unwrap(), "Open Akort");
    let missing = try_call(&client, menu::PATH, MENU, "GetProperty", &(99, "label")).await;
    assert!(missing.is_err());
    let answer = call(&client, menu::PATH, MENU, "AboutToShow", &0).await;
    assert!(!answer.body().deserialize::<bool>().unwrap());
    let answer = call(&client, menu::PATH, MENU, "AboutToShowGroup", &vec![0, 99]).await;
    let group: (Vec<i32>, Vec<i32>) = answer.body().deserialize().unwrap();
    assert_eq!(group, (vec![], vec![99]));
    tray.finish().await;
}

#[tokio::test]
async fn clicks_become_commands() {
    let Some((_bus, _watcher, client, mut tray)) = shown_tray().await else {
        return;
    };
    offer_token(&client, "first").await;
    call(&client, item::PATH, ITEM, "Activate", &(1, 2)).await;
    assert_eq!(tray.command().await, open(Some("first")));
    call(&client, item::PATH, ITEM, "SecondaryActivate", &(1, 2)).await;
    assert_eq!(tray.command().await, open(None), "a token is used once");
    offer_token(&client, "second").await;
    click(&client, 3).await;
    assert_eq!(tray.command().await, open(Some("second")));

    call(&client, item::PATH, ITEM, "ContextMenu", &(1, 2)).await;
    call(&client, item::PATH, ITEM, "Scroll", &(1, "vertical")).await;
    click(&client, 1).await;
    let hover = (5, "hovered", Value::from(0), 0u32);
    call(&client, menu::PATH, MENU, "Event", &hover).await;
    let events = vec![
        (5, "clicked", Value::from(0), 0u32),
        (99, "clicked", Value::from(0), 0u32),
    ];
    let answer = call(&client, menu::PATH, MENU, "EventGroup", &events).await;
    assert_eq!(answer.body().deserialize::<Vec<i32>>().unwrap(), [99]);
    assert_eq!(tray.command().await, Some(TrayCommand::Quit));

    tray.view
        .send_modify(|view| view.actions = TrayActions::QuitOnly);
    call(&client, item::PATH, ITEM, "Activate", &(1, 2)).await;
    click(&client, 5).await;
    assert_eq!(tray.command().await, Some(TrayCommand::Quit));
    tray.view
        .send_modify(|view| view.actions = TrayActions::None);
    call(&client, item::PATH, ITEM, "Activate", &(1, 2)).await;
    click(&client, 5).await;
    assert!(tray.commands.try_recv().is_err());
    tray.finish().await;
}

#[tokio::test]
async fn a_view_change_is_announced() {
    let Some((_bus, _watcher, client, tray)) = shown_tray().await else {
        return;
    };
    let name = item_name();
    let rule = MatchRule::builder().msg_type(zbus::message::Type::Signal);
    let rule = rule.sender(name.as_str()).unwrap();
    let rule = rule.path_namespace("/").unwrap().build();
    let mut signals = MessageStream::for_match_rule(rule, &client, None)
        .await
        .unwrap();
    tray.view.send_replace(TrayView {
        visible: true,
        status: "stop_ping".to_owned(),
        actions: TrayActions::QuitOnly,
    });
    let mut seen = Vec::new();
    while seen.len() < 3 {
        let signal = timeout(LIMIT, signals.next()).await.expect("a signal");
        let signal = signal.unwrap().unwrap();
        let member = signal.header().member().unwrap().to_string();
        match member.as_str() {
            "NewToolTip" => {}
            "ItemsPropertiesUpdated" => {
                let body = signal.body();
                assert_eq!(body.signature().unwrap().as_str(), "a(ia{sv})a(ias)");
                let (updated, removed): (Updated, Removed) = body.deserialize().unwrap();
                assert!(removed.is_empty());
                let updated: Vec<_> = updated.iter().map(|(id, p)| (*id, shown(p))).collect();
                let expected = [
                    (1, label("stop__ping", false)),
                    (3, label("Open Akort", false)),
                    (5, label("Quit Akort", true)),
                ];
                assert_eq!(updated, expected);
            }
            "LayoutUpdated" => {
                let layout: (u32, i32) = signal.body().deserialize().unwrap();
                assert_eq!(layout, (1, 0));
            }
            // The bus sends its own signals from the same path space.
            _ => continue,
        }
        seen.push(member);
    }
    assert_eq!(
        seen,
        ["NewToolTip", "ItemsPropertiesUpdated", "LayoutUpdated"]
    );
    let (revision, items) = layout(&client, 1).await;
    assert_eq!(revision, 1);
    assert_eq!(shown(&items[0].1), label("stop__ping", false));
    tray.finish().await;
}

#[tokio::test]
async fn the_icon_is_there_only_while_the_view_wants_it() {
    let Some(bus) = PrivateBus::start() else {
        return;
    };
    let mut watcher = Watcher::start(&bus, true).await;
    let mut names = bus.name_changes(&item_name()).await;
    let mut tray = Tray::start(&bus.address, view(false));
    tray.view
        .send_modify(|view| view.status = "still hidden".to_owned());
    tray.view.send_modify(|view| view.visible = true);
    assert!(names.next().await, "the name appeared");
    watcher.registered().await;
    tray.becomes(TrayState::Visible).await;
    tray.view.send_modify(|view| view.visible = false);
    assert!(!names.next().await, "the name went away");
    tray.becomes(TrayState::Hidden).await;
    tray.view.send_modify(|view| view.visible = true);
    assert!(names.next().await, "the name came back");
    watcher.registered().await;
    tray.becomes(TrayState::Visible).await;

    let state = tray.state.clone();
    tray.finish().await;
    assert!(!bus.has_name(&item_name()).await, "gone when host returns");
    assert_eq!(*state.borrow(), TrayState::Hidden);
}

#[tokio::test]
async fn a_restarted_watcher_gets_the_item_again() {
    let Some((bus, watcher, _client, mut tray)) = shown_tray().await else {
        return;
    };
    watcher.stop().await;
    tray.becomes(TrayState::Unavailable).await;
    let mut successor = Watcher::start(&bus, true).await;
    assert_eq!(successor.registered().await, item_name());
    tray.becomes(TrayState::Visible).await;
    tray.finish().await;
}

#[tokio::test]
async fn a_watcher_that_takes_its_name_again_gets_the_item_again() {
    let Some((_bus, mut watcher, _client, tray)) = shown_tray().await else {
        return;
    };
    for _ in 0..3 {
        watcher.take_the_name_again().await;
        assert_eq!(watcher.registered().await, item_name());
    }
    tray.finish().await;
}

#[tokio::test]
async fn a_watcher_that_takes_over_gets_the_item_too() {
    let Some((bus, _watcher, _client, tray)) = shown_tray().await else {
        return;
    };
    let mut successor = Watcher::start(&bus, true).await;
    assert_eq!(successor.registered().await, item_name());
    tray.finish().await;
}

#[tokio::test]
async fn a_watcher_without_a_host_shows_nothing_until_one_comes() {
    let Some(bus) = PrivateBus::start() else {
        return;
    };
    let mut watcher = Watcher::start(&bus, false).await;
    let mut tray = Tray::start(&bus.address, view(true));
    watcher.registered().await;
    tray.becomes(TrayState::Unavailable).await;
    watcher.set_host(true).await;
    tray.becomes(TrayState::Visible).await;
    watcher.set_host(false).await;
    tray.becomes(TrayState::Unavailable).await;
    tray.finish().await;
    assert!(watcher.nothing_registered(), "one registration is enough");
}

#[tokio::test]
async fn no_watcher_is_unavailable_until_one_starts() {
    let Some(bus) = PrivateBus::start() else {
        return;
    };
    let mut tray = Tray::start(&bus.address, view(true));
    tray.becomes(TrayState::Unavailable).await;
    let mut watcher = Watcher::start(&bus, true).await;
    watcher.registered().await;
    tray.becomes(TrayState::Visible).await;
    tray.finish().await;
}

#[tokio::test]
async fn a_bus_that_dies_leaves_the_worker_running() {
    let Some((bus, _watcher, _client, mut tray)) = shown_tray().await else {
        return;
    };
    drop(bus);
    tray.becomes(TrayState::Unavailable).await;
    tray.finish().await;
}

#[tokio::test]
async fn no_bus_leaves_the_worker_running() {
    let mut tray = Tray::start("unix:path=/nonexistent/akort-tray-bus", view(true));
    tray.becomes(TrayState::Unavailable).await;
    tray.finish().await;
}
