#![cfg(target_os = "linux")]

//! The real `akortd --tray` against a private session bus with a fake status bar; nothing here reaches the user's own bus.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use akort_client::{BackendMode, attach_desktop};
use akort_daemon_kernel::ipc::UNIX_SOCKET_FILE;
use akort_host_fs::desktop_state::{BACKGROUND_FILE, background_text, quit_after};
use akort_proto::v1;
use rustix::process::{Pid, Signal, kill_process};
use tokio::io::{AsyncBufReadExt, BufReader, Lines};
use tokio::process::{Child, ChildStdout, Command};
use tokio::time::timeout;
use tokio_stream::StreamExt;
use v1::DesktopTrayState;
use v1::desktop_event::Event;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

use self::bus::{PrivateBus, Watcher};
use crate::common;

mod bus;

/// Only ever elapses when the test is about to fail.
const LIMIT: Duration = Duration::from_secs(60);
const DETACH_GRACE: Duration = Duration::from_secs(5);
const ITEM: &str = "org.kde.StatusNotifierItem";
const MENU: &str = "com.canonical.dbusmenu";
const OPEN_ID: i32 = 3;
const QUIT_ID: i32 = 5;

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        // A Unix socket path must stay under 108 bytes, which a long TMPDIR leaves no room for.
        let temp = std::env::temp_dir();
        let short = temp.as_os_str().len() <= 40;
        let base = if short { temp } else { "/tmp".into() };
        let path = base.join(format!("akortd-tray-{}", uuid::Uuid::now_v7().simple()));
        fs::create_dir(&path).expect("test dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Akortd {
    child: Child,
    stdout: Lines<BufReader<ChildStdout>>,
    state: PathBuf,
    log: PathBuf,
}

impl Akortd {
    async fn start(dir: &TestDir, name: &str, bus: &str, flags: &[&str]) -> Self {
        let home = dir.path().join(name);
        let state = home.join("state");
        fs::create_dir(&home).expect("home");
        akort_daemon_kernel::ipc::ensure_private_dir(&state).expect("state dir");
        let program = Command::new(env!("CARGO_BIN_EXE_akortd"));
        Self::start_as(program, home, state, bus, flags).await
    }

    /// `program` becomes akortd once it gets the arguments.
    async fn start_as(
        mut program: Command,
        home: PathBuf,
        state: PathBuf,
        bus: &str,
        flags: &[&str],
    ) -> Self {
        let log = home.join("log");
        let mut child = program
            .env_clear()
            .env("RUST_LOG", "info")
            .env("HOME", &home)
            .env("XDG_RUNTIME_DIR", &home)
            .env("PATH", "/usr/bin:/bin")
            .env("DBUS_SESSION_BUS_ADDRESS", bus)
            .env("XDG_ACTIVATION_TOKEN", "stale")
            .arg("--state-dir")
            .arg(&state)
            .args(["--update-check-interval-secs", "0"])
            .args(flags)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(File::create(&log).expect("log"))
            .kill_on_drop(true)
            .spawn()
            .expect("spawn akortd");
        let stdout = BufReader::new(child.stdout.take().expect("stdout")).lines();
        let mut akortd = Self {
            child,
            stdout,
            state,
            log,
        };
        let line = timeout(LIMIT, akortd.stdout.next_line()).await;
        let line = line.expect("ready in time").expect("stdout");
        let ready = line.is_some_and(|line| line.starts_with("akortd ready"));
        assert!(ready, "{}", akortd.logged());
        akortd
    }

    fn pid(&self) -> u32 {
        self.child.id().expect("still running")
    }

    fn item_name(&self) -> String {
        format!("org.kde.StatusNotifierItem-{}-1", self.pid())
    }

    fn logged(&self) -> String {
        fs::read_to_string(&self.log).expect("log")
    }

    fn thread_names(&self) -> Vec<String> {
        let tasks = fs::read_dir(format!("/proc/{}/task", self.pid())).expect("tasks");
        tasks
            .filter_map(|task| fs::read_to_string(task.ok()?.path().join("comm")).ok())
            .map(|name| name.trim().to_owned())
            .collect()
    }

    async fn attach(&self, id: &str) -> Desktop {
        let mode = BackendMode::Unix {
            path: self.state.join(UNIX_SOCKET_FILE),
        };
        let attached = attach_desktop(&mode, None, "owner", "desktop-local", id);
        let stream = timeout(LIMIT, attached).await.expect("an answer in time");
        Desktop(stream.unwrap_or_else(|error| panic!("{error:?}: {}", self.logged())))
    }

    fn terminate(&self) {
        let pid = Pid::from_raw(self.pid() as i32).expect("pid");
        kill_process(pid, Signal::TERM).expect("SIGTERM");
    }

    async fn exit(&mut self) -> ExitStatus {
        let status = timeout(LIMIT, self.child.wait()).await;
        status
            .unwrap_or_else(|_| panic!("akortd did not exit: {}", self.logged()))
            .expect("wait")
    }

    /// A clean stop leaves no socket behind.
    async fn exits_cleanly(&mut self) {
        let status = self.exit().await;
        assert_eq!(status.code(), Some(0), "{}", self.logged());
        for entry in fs::read_dir(&self.state).expect("state dir") {
            let path = entry.expect("entry").path();
            assert_ne!(path.extension(), Some("sock".as_ref()), "{path:?}");
        }
    }
}

struct Desktop(tonic::Streaming<v1::DesktopEvent>);

impl Desktop {
    async fn next(&mut self) -> Option<Event> {
        let event = timeout(LIMIT, self.0.next()).await;
        let event = event.expect("an event or the end in time")?;
        Some(event.expect("event").event.expect("event is set"))
    }

    /// Whether akortd is managed, once it reports `tray`.
    async fn reports(&mut self, tray: DesktopTrayState) -> bool {
        loop {
            match self.next().await.expect("open") {
                Event::Supervision(now) if now.tray == Some(tray as i32) => return now.managed,
                Event::Supervision(_) => {}
                other => panic!("{other:?}"),
            }
        }
    }
}

struct Icon {
    bus: zbus::Connection,
    name: String,
}

impl Icon {
    async fn call<B>(&self, path: &str, interface: &str, method: &str, body: &B) -> zbus::Message
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        let name = self.name.as_str();
        let answer = self
            .bus
            .call_method(Some(name), path, Some(interface), method, body);
        let answer = timeout(LIMIT, answer).await.expect("an answer in time");
        answer.unwrap_or_else(|error| panic!("{method}: {error}"))
    }

    async fn property(&self, path: &str, interface: &str, name: &str) -> OwnedValue {
        let properties = "org.freedesktop.DBus.Properties";
        let answer = self.call(path, properties, "Get", &(interface, name)).await;
        answer.body().deserialize().expect("a value")
    }

    async fn item_text(&self, name: &str) -> String {
        let value = self.property("/StatusNotifierItem", ITEM, name).await;
        value.try_into().expect("text")
    }

    async fn label(&self, id: i32) -> String {
        let answer = self
            .call("/MenuBar", MENU, "GetProperty", &(id, "label"))
            .await;
        let value: OwnedValue = answer.body().deserialize().expect("a label");
        value.try_into().expect("text")
    }

    async fn activate(&self, token: Option<&str>) {
        let path = "/StatusNotifierItem";
        if let Some(token) = token {
            self.call(path, ITEM, "ProvideXdgActivationToken", &token)
                .await;
        }
        self.call(path, ITEM, "Activate", &(0, 0)).await;
    }

    async fn click(&self, id: i32) {
        let event = (id, "clicked", Value::from(0), 0u32);
        self.call("/MenuBar", MENU, "Event", &event).await;
    }
}

/// Stands in for akort-desktop: records how it was started, one folder per run.
fn fake_desktop(dir: &Path) -> (PathBuf, PathBuf) {
    let (program, runs) = (dir.join("fake-desktop"), dir.join("runs"));
    fs::create_dir(&runs).expect("runs");
    let script = format!(
        r#"#!/bin/sh
out='{}'/$$
mkdir "$out.tmp"
printf '%s' "${{AKORTD_LAUNCHED_DESKTOPS-unset}}" >"$out.tmp/handed"
printf '%s\n' "$@" >"$out.tmp/args"
printf '%s' "${{XDG_ACTIVATION_TOKEN-unset}}" >"$out.tmp/token"
ls -l /proc/$$/fd >"$out.tmp/fds"
cut -d' ' -f5 /proc/$$/stat >"$out.tmp/group"
mv "$out.tmp" "$out"
"#,
        runs.display()
    );
    common::write_program(&program, script);
    (program, runs)
}

fn runs(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .expect("runs")
        .map(|run| run.expect("run").path())
        .collect()
}

async fn finished_run(dir: &Path) -> PathBuf {
    let found = async {
        loop {
            let run = runs(dir).into_iter().find(|run| run.extension().is_none());
            if let Some(run) = run {
                return run;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    timeout(LIMIT, found).await.expect("the desktop ran")
}

fn now_ms() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.expect("a clock after 1970").as_millis() as u64
}

#[tokio::test(flavor = "multi_thread")]
async fn the_icon_opens_raises_and_quits() {
    let dir = TestDir::new();
    let Some(bus) = PrivateBus::start(dir.path()) else {
        return;
    };
    let mut watcher = Watcher::start(&bus).await;
    let (program, launches) = fake_desktop(dir.path());
    let flags = ["--tray", "--desktop-bin", program.to_str().expect("utf8")];
    let mut akortd = Akortd::start(&dir, "a", &bus.address, &flags).await;
    let icon = Icon {
        name: watcher.registered().await,
        bus: bus.connect().await,
    };
    assert_eq!(icon.name, akortd.item_name());

    assert_eq!(icon.item_text("Id").await, "akort");
    assert_eq!(icon.item_text("Title").await, "Akort");
    assert_eq!(icon.item_text("Status").await, "Active");
    let menu = icon.property("/StatusNotifierItem", ITEM, "Menu").await;
    let menu = OwnedObjectPath::try_from(menu).expect("a path");
    assert_eq!(*menu, ObjectPath::from_static_str_unchecked("/MenuBar"));
    assert_eq!(icon.label(1).await, "Akort · Running");
    assert_eq!(icon.label(OPEN_ID).await, "Open Akort");
    assert_eq!(icon.label(QUIT_ID).await, "Quit Akort");

    icon.activate(Some("click-token")).await;
    let run = finished_run(&launches).await;
    let read = |name: &str| fs::read_to_string(run.join(name)).expect("a record");
    let expected = format!("--state-dir\n{}\n", akortd.state.display());
    assert_eq!(read("args"), expected);
    assert_eq!(read("token"), "click-token");
    let pid = run.file_name().expect("pid").to_str().expect("utf8");
    assert_eq!(read("group").trim(), pid, "a process group of its own");
    let fds = read("fds");
    assert!(fds.contains("/dev/null"), "{fds}");
    let inherited = ["socket:", akortd.state.to_str().expect("utf8")];
    assert!(!inherited.iter().any(|bad| fds.contains(bad)), "{fds}");

    let mut desktop = akortd.attach("ui-1").await;
    assert!(!desktop.reports(DesktopTrayState::Visible).await);
    let started = now_ms();
    icon.activate(None).await;
    assert_eq!(
        desktop.next().await,
        Some(Event::Raise(v1::RaiseDesktop {}))
    );
    assert_eq!(runs(&launches), [run], "raised instead of launched");

    icon.click(QUIT_ID).await;
    assert_eq!(desktop.next().await, Some(Event::Quit(v1::QuitDesktop {})));
    assert_eq!(quit_after(&akortd.state, started), (true, None));
    assert_eq!(desktop.next().await, None);
    akortd.exits_cleanly().await;
    assert!(!bus.has_name(&icon.name).await, "the icon is gone");
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_managed_akortd_ends_with_its_last_window() {
    let dir = TestDir::new();
    let Some(bus) = PrivateBus::start(dir.path()) else {
        return;
    };
    let mut watcher = Watcher::start(&bus).await;
    let flags = ["--tray", "--desktop-managed"];
    let mut managed = Akortd::start(&dir, "m", &bus.address, &flags).await;
    watcher.registered().await;
    let mut external = Akortd::start(&dir, "e", &bus.address, &flags[..1]).await;
    watcher.registered().await;
    for akortd in [&managed, &external] {
        fs::write(akortd.state.join(BACKGROUND_FILE), background_text(false)).expect("off");
    }
    let mut first = managed.attach("ui").await;
    assert!(first.reports(DesktopTrayState::Visible).await);
    let mut second = external.attach("ui").await;
    assert!(!second.reports(DesktopTrayState::Visible).await);

    let left = Instant::now();
    drop((first, second));
    managed.exits_cleanly().await;
    let took = left.elapsed();
    let slack = Duration::from_secs(15);
    assert!(
        took >= DETACH_GRACE && took < DETACH_GRACE + slack,
        "{took:?}"
    );
    let on_its_own = quit_after(&managed.state, 0);
    assert_eq!(on_its_own, (false, None), "nobody clicked Quit");
    let ends = timeout(Duration::from_secs(2), external.child.wait()).await;
    assert!(ends.is_err(), "{}", external.logged());
    external.terminate();
    external.exits_cleanly().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_bus_akortd_serves_and_stops_as_usual() {
    let dir = TestDir::new();
    let nowhere = "unix:path=/nonexistent";
    let mut akortd = Akortd::start(&dir, "a", nowhere, &["--tray"]).await;
    let mut desktop = akortd.attach("ui").await;
    desktop.reports(DesktopTrayState::Unavailable).await;
    assert!(akortd.logged().contains("tray_no_session_bus"));
    akortd.terminate();
    assert_eq!(desktop.next().await, None, "a signal is no Quit");
    akortd.exits_cleanly().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn without_the_flag_there_is_no_tray() {
    let dir = TestDir::new();
    let Some(bus) = PrivateBus::start(dir.path()) else {
        return;
    };
    let mut watcher = Watcher::start(&bus).await;
    let mut akortd = Akortd::start(&dir, "a", &bus.address, &[]).await;
    let mut desktop = akortd.attach("ui").await;
    assert!(!desktop.reports(DesktopTrayState::Off).await);
    let threads = akortd.thread_names();
    assert!(!threads.is_empty());
    assert!(!threads.contains(&"akort-tray".to_owned()), "{threads:?}");
    assert!(!bus.has_name(&akortd.item_name()).await);
    assert!(watcher.nothing_registered());
    akortd.terminate();
    akortd.exits_cleanly().await;
}

/// A shell in the place of the akortd before a re-exec: it starts a "desktop", then becomes the successor.
#[tokio::test(flavor = "multi_thread")]
async fn a_successor_reaps_the_desktop_it_was_handed() {
    let dir = TestDir::new();
    let Some(bus) = PrivateBus::start(dir.path()) else {
        return;
    };
    let mut watcher = Watcher::start(&bus).await;
    let (program, launches) = fake_desktop(dir.path());
    let home = dir.path().join("a");
    let state = home.join("state");
    fs::create_dir(&home).expect("home");
    akort_daemon_kernel::ipc::ensure_private_dir(&state).expect("state dir");
    let (go, pid_file) = (home.join("go"), home.join("pid"));
    let mut shell = Command::new("/bin/sh");
    let script = r#"
go=$1; pid_file=$2; akortd=$3; shift 3
(while [ -d "${go%/*}" ] && [ ! -e "$go" ]; do sleep 0.02; done) </dev/null >/dev/null 2>&1 &
printf %s "$!" >"$pid_file"
AKORTD_LAUNCHED_DESKTOPS=$!,1 exec "$akortd" "$@"
"#;
    shell
        .args(["-c", script, "sh"])
        .args([&go, &pid_file])
        .arg(env!("CARGO_BIN_EXE_akortd"));
    let flags = ["--tray", "--desktop-bin", program.to_str().expect("utf8")];
    let mut akortd = Akortd::start_as(shell, home, state, &bus.address, &flags).await;
    let icon = Icon {
        name: watcher.registered().await,
        bus: bus.connect().await,
    };
    let desktop = fs::read_to_string(&pid_file).expect("pid");
    let desktop = PathBuf::from("/proc").join(desktop);
    let parent = fs::read_to_string(desktop.join("status")).expect("still running");
    let parent = parent.lines().find_map(|line| line.strip_prefix("PPid:"));
    assert_eq!(parent.map(str::trim), Some(&*akortd.pid().to_string()));
    fs::write(&go, b"").expect("go");
    let gone = async {
        while desktop.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let gone = timeout(LIMIT, gone).await;
    assert!(gone.is_ok(), "a zombie is left: {}", akortd.logged());

    icon.activate(None).await;
    let run = finished_run(&launches).await;
    let handed = fs::read_to_string(run.join("handed")).expect("a record");
    assert_eq!(handed, "unset");
    let token = fs::read_to_string(run.join("token")).expect("a record");
    assert_eq!(token, "unset", "akortd's own token is not for the desktop");
    akortd.terminate();
    akortd.exits_cleanly().await;
}
