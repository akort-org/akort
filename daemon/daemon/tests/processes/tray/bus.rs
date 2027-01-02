//! A private session bus and the part of a status bar that collects icons.

use std::fs;
use std::io::{BufRead as _, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};

use tokio::sync::mpsc;
use tokio::time::timeout;
use zbus::Connection;
use zbus::fdo::DBusProxy;
use zbus::interface;

use super::LIMIT;

pub(super) struct PrivateBus {
    pub(super) address: String,
    daemon: Child,
}

impl PrivateBus {
    /// `None` (said on stderr) without dbus-daemon. Its configuration names no service folders, so it starts no programs.
    pub(super) fn start(dir: &Path) -> Option<Self> {
        let config = dir.join("bus.conf");
        let text = format!(
            r#"<busconfig><type>session</type><listen>unix:path={}/bus</listen><auth>EXTERNAL</auth>
<policy context="default"><allow send_destination="*" eavesdrop="true"/><allow eavesdrop="true"/><allow own="*"/></policy></busconfig>"#,
            dir.display()
        );
        fs::write(&config, text).expect("bus.conf");
        let spawned = Command::new("dbus-daemon")
            .args(["--nofork", "--nopidfile", "--print-address"])
            .arg(format!("--config-file={}", config.display()))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn();
        let daemon = match spawned {
            Ok(daemon) => daemon,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                akort_daemon_kernel::test_support::without_rig(format!(
                    "dbus-daemon unavailable: {error}"
                ));
                return None;
            }
            Err(error) => panic!("dbus-daemon did not start: {error}"),
        };
        let mut bus = Self {
            address: String::new(),
            daemon,
        };
        let output = bus.daemon.stdout.take().expect("stdout");
        let (tx, rx) = std::sync::mpsc::channel();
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
        let builder = zbus::connection::Builder::address(self.address.as_str()).expect("address");
        let connection = timeout(LIMIT, builder.build()).await;
        connection.expect("a connection in time").expect("connect")
    }

    pub(super) async fn has_name(&self, name: &str) -> bool {
        let connection = self.connect().await;
        let name = name.try_into().expect("a bus name");
        let owned = async {
            let bus = DBusProxy::new(&connection).await?;
            bus.name_has_owner(name).await
        };
        let owned: zbus::fdo::Result<bool> = timeout(LIMIT, owned).await.expect("in time");
        owned.expect("an answer")
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

struct Service(mpsc::UnboundedSender<String>);

#[interface(name = "org.kde.StatusNotifierWatcher")]
impl Service {
    fn register_status_notifier_item(&self, service: String) {
        self.0.send(service).expect("the test listens");
    }

    #[zbus(property)]
    fn is_status_notifier_host_registered(&self) -> bool {
        true
    }
}

pub(super) struct Watcher {
    _connection: Connection,
    items: mpsc::UnboundedReceiver<String>,
}

impl Watcher {
    pub(super) async fn start(bus: &PrivateBus) -> Self {
        let (tx, items) = mpsc::unbounded_channel();
        let connection = bus.connect().await;
        let served = async {
            let server = connection.object_server();
            server.at("/StatusNotifierWatcher", Service(tx)).await?;
            connection
                .request_name("org.kde.StatusNotifierWatcher")
                .await
        };
        let served = timeout(LIMIT, served).await.expect("in time");
        served.expect("the watcher's name");
        Self {
            _connection: connection,
            items,
        }
    }

    pub(super) async fn registered(&mut self) -> String {
        let item = timeout(LIMIT, self.items.recv()).await;
        item.expect("a registration in time").expect("open")
    }

    pub(super) fn nothing_registered(&mut self) -> bool {
        self.items.try_recv().is_err()
    }
}
