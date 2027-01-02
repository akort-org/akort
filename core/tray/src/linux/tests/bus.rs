//! A private session bus and a fake tray host on it; nothing here touches the user's own bus.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, mpsc as std_mpsc};

use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_stream::StreamExt;
use zbus::fdo::{DBusProxy, NameOwnerChangedStream, RequestNameFlags, RequestNameReply};
use zbus::{Connection, interface};

use super::LIMIT;

const NAME: &str = "org.kde.StatusNotifierWatcher";
const PATH: &str = "/StatusNotifierWatcher";

pub(super) struct PrivateBus {
    pub(super) address: String,
    daemon: Child,
    folder: PathBuf,
}

impl PrivateBus {
    /// `None` without dbus-daemon; a test that needs it says so when it is skipped.
    pub(super) fn start() -> Option<Self> {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let count = COUNT.fetch_add(1, Ordering::Relaxed);
        let folder = format!("akort-tray-{}-{count}", std::process::id());
        let folder = std::env::temp_dir().join(folder);
        std::fs::create_dir(&folder).unwrap();
        let spawned = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--nopidfile", "--print-address"])
            .arg(format!("--address=unix:path={}/bus", folder.display()))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn();
        let daemon = match spawned {
            Ok(daemon) => daemon,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::remove_dir(&folder).unwrap();
                assert!(
                    std::env::var_os("AKORT_REQUIRE_RIGS").is_none(),
                    "AKORT_REQUIRE_RIGS: this test needs dbus-daemon: {error}"
                );
                eprintln!("SKIPPED: this test needs dbus-daemon: {error}");
                return None;
            }
            Err(error) => panic!("dbus-daemon did not start: {error}"),
        };
        let mut bus = Self {
            address: String::new(),
            daemon,
            folder,
        };
        let output = bus.daemon.stdout.take().unwrap();
        let (tx, rx) = std_mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let _ = BufReader::new(output).read_line(&mut line);
            let _ = tx.send(line);
        });
        let line = rx.recv_timeout(LIMIT).expect("dbus-daemon said nothing");
        bus.address = line.trim().to_owned();
        assert!(bus.address.starts_with("unix:path="), "{line:?}");
        Some(bus)
    }

    pub(super) async fn connect(&self) -> Connection {
        let builder = zbus::connection::Builder::address(self.address.as_str()).unwrap();
        let connection = timeout(LIMIT, builder.build()).await;
        connection.expect("a connection in time").unwrap()
    }

    pub(super) async fn has_name(&self, name: &str) -> bool {
        let bus = DBusProxy::new(&self.connect().await).await.unwrap();
        let owned = timeout(LIMIT, bus.name_has_owner(name.try_into().unwrap()));
        owned.await.expect("an answer in time").unwrap()
    }

    pub(super) async fn name_changes(&self, name: &str) -> NameChanges {
        let bus = DBusProxy::new(&self.connect().await).await.unwrap();
        let filter = [(0, name)];
        let changes = bus.receive_name_owner_changed_with_args(&filter);
        NameChanges(changes.await.unwrap())
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

pub(super) struct NameChanges(NameOwnerChangedStream<'static>);

impl NameChanges {
    /// Whether the name has an owner after its next change.
    pub(super) async fn next(&mut self) -> bool {
        let change = timeout(LIMIT, self.0.next()).await;
        let change = change.expect("a change in time").unwrap();
        change.args().unwrap().new_owner().is_some()
    }
}

struct Service {
    host: Arc<AtomicBool>,
    items: mpsc::UnboundedSender<String>,
}

#[interface(name = "org.kde.StatusNotifierWatcher")]
impl Service {
    fn register_status_notifier_item(&self, service: String) {
        self.items.send(service).unwrap();
    }

    #[zbus(property)]
    fn is_status_notifier_host_registered(&self) -> bool {
        self.host.load(Ordering::SeqCst)
    }
}

async fn own_the_name(connection: &Connection) {
    let takeover = RequestNameFlags::AllowReplacement | RequestNameFlags::ReplaceExisting;
    let owned = connection.request_name_with_flags(NAME, takeover);
    assert_eq!(owned.await.unwrap(), RequestNameReply::PrimaryOwner);
}

/// The part of a bar that collects status icons.
pub(super) struct Watcher {
    connection: Connection,
    host: Arc<AtomicBool>,
    items: mpsc::UnboundedReceiver<String>,
}

impl Watcher {
    pub(super) async fn start(bus: &PrivateBus, with_host: bool) -> Self {
        let host = Arc::new(AtomicBool::new(with_host));
        let (items_tx, items) = mpsc::unbounded_channel();
        let service = Service {
            host: Arc::clone(&host),
            items: items_tx,
        };
        let connection = bus.connect().await;
        connection.object_server().at(PATH, service).await.unwrap();
        own_the_name(&connection).await;
        Self {
            connection,
            host,
            items,
        }
    }

    /// A bar that starts its tray again on the same connection: the items it knew are gone.
    pub(super) async fn take_the_name_again(&self) {
        self.connection.release_name(NAME).await.unwrap();
        own_the_name(&self.connection).await;
    }

    pub(super) async fn registered(&mut self) -> String {
        let item = timeout(LIMIT, self.items.recv()).await;
        item.expect("a registration in time").unwrap()
    }

    pub(super) fn nothing_registered(&mut self) -> bool {
        self.items.try_recv().is_err()
    }

    pub(super) async fn set_host(&self, present: bool) {
        self.host.store(present, Ordering::SeqCst);
        let member = if present {
            "StatusNotifierHostRegistered"
        } else {
            "StatusNotifierHostUnregistered"
        };
        let to_all = None::<&str>;
        let sent = self.connection.emit_signal(to_all, PATH, NAME, member, &());
        sent.await.unwrap();
    }

    pub(super) async fn stop(self) {
        self.connection.release_name(NAME).await.unwrap();
        self.connection.close().await.unwrap();
    }
}
