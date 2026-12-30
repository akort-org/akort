use std::path::Path;
use std::time::Duration;

use akort_host_fs::desktop_state::{BACKGROUND_FILE, quit_after};
use akort_proto::v1::{self, desktop_event::Event};
use tokio::time::timeout;
use tokio_stream::StreamExt;

use super::*;

const LIMIT: Duration = Duration::from_secs(20);

pub(super) struct TempDir(PathBuf);

impl TempDir {
    pub(super) fn new() -> Self {
        let path = std::env::temp_dir().join(format!("akortd-tray-{}", uuid::Uuid::now_v7()));
        akort_daemon_kernel::ipc::ensure_private_dir(&path).expect("temp dir");
        Self(path)
    }

    pub(super) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn host(dir: &TempDir, managed: bool) -> (TrayPort, TrayHost) {
    TrayHost::new(TrayOptions {
        state_dir: dir.path().to_path_buf(),
        install_path: dir.path().join("akortd"),
        desktop_bin: None,
        managed,
    })
}

fn open() -> TrayCommand {
    TrayCommand::Open {
        activation_token: None,
    }
}

fn marker(dir: &TempDir) -> bool {
    let (quit, problem) = quit_after(dir.path(), 0);
    assert_eq!(problem, None);
    quit
}

async fn settle(host: &mut TrayHost) {
    host.drive(async {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    })
    .await;
}

#[tokio::test]
async fn a_quit_during_startup_stops_akortd_as_soon_as_it_is_ready() {
    let dir = TempDir::new();
    let (port, mut host) = host(&dir, false);
    let handle = host.handle();
    port.commands.send(TrayCommand::Quit).unwrap();
    settle(&mut host).await;
    assert!(marker(&dir), "the marker does not wait for the daemon");
    let hub = Arc::new(DesktopHub::new());
    handle.ready(&hub);
    assert!(hub.attach("late".into()).is_err());
    assert!(!port.view.borrow().visible, "no icon for a stopping akortd");
    let cause = timeout(LIMIT, handle.stop_cause()).await.unwrap();
    assert_eq!(cause, StopCause::TrayQuit);
    assert!(host.quit_requested());
}

#[tokio::test]
async fn a_quit_after_the_daemon_is_done_still_counts() {
    let dir = TempDir::new();
    let (port, mut host) = host(&dir, false);
    let handle = host.handle();
    host.drive(async { handle.ready(&Arc::new(DesktopHub::new())) })
        .await;
    handle.stopping();
    assert!(!host.quit_requested());
    port.commands.send(open()).unwrap();
    port.commands.send(TrayCommand::Quit).unwrap();
    drop(port);
    assert!(host.quit_requested());
    assert!(marker(&dir));
}

#[tokio::test]
async fn a_quit_without_a_marker_still_quits() {
    let dir = TempDir::new();
    let (port, mut host) = host(&dir, false);
    std::fs::remove_dir_all(dir.path()).unwrap();
    std::fs::write(dir.path(), b"no folder").unwrap();
    port.commands.send(TrayCommand::Quit).unwrap();
    let (quit, log) = launch::tests::logged(|| host.quit_requested());
    assert!(quit);
    assert!(log.contains("quit_marker_failed"), "{log}");
    std::fs::remove_file(dir.path()).unwrap();
}

#[tokio::test]
async fn an_attached_desktop_is_raised_and_told_to_quit() {
    let dir = TempDir::new();
    let (port, mut host) = host(&dir, true);
    let handle = host.handle();
    let hub = Arc::new(DesktopHub::new());
    port.state.send_replace(TrayState::Unavailable);
    handle.ready(&hub);
    let mut events = hub.attach("ui".into()).unwrap();
    let supervision = Event::Supervision(v1::DesktopSupervision {
        managed: true,
        tray: Some(DesktopTrayState::Unavailable as i32),
        ..Default::default()
    });
    host.drive(async {
        let mut next = async || {
            let event = timeout(LIMIT, events.next()).await.expect("in time");
            event.map(|event| event.unwrap().event.unwrap())
        };
        assert_eq!(next().await, Some(supervision));
        port.commands.send(open()).unwrap();
        assert_eq!(next().await, Some(Event::Raise(v1::RaiseDesktop {})));
        port.commands.send(TrayCommand::Quit).unwrap();
        port.commands.send(open()).unwrap();
        assert_eq!(next().await, Some(Event::Quit(v1::QuitDesktop {})));
        assert_eq!(next().await, None);
    })
    .await;
    settle(&mut host).await;
    let view = port.view.borrow().clone();
    assert!(view.visible && view.actions == TrayActions::None);
    assert_eq!(view.status, STOPPING, "the late Open changed nothing");
}

#[tokio::test]
async fn a_desktop_that_cannot_be_opened_is_named_in_the_status() {
    let dir = TempDir::new();
    let (port, mut host) = host(&dir, false);
    host.handle().ready(&Arc::new(DesktopHub::new()));
    assert_eq!(port.view.borrow().status, RUNNING);
    port.commands.send(open()).unwrap();
    settle(&mut host).await;
    assert_eq!(port.view.borrow().status, DESKTOP_NOT_FOUND);
    host.handle().stopping();
    assert_eq!(port.view.borrow().status, STOPPING);
}

/// A desktop beside akortd that notes each start and runs until `go` exists; returns the notes.
#[cfg(unix)]
fn waiting_desktop(dir: &TempDir) -> PathBuf {
    let runs = dir.path().join("runs");
    let script = dir.path().join("akort-desktop");
    let text = format!(
        "#!/bin/sh\necho run >>'{0}'\nwhile [ -d '{1}' ] && [ ! -e '{1}/go' ]; do sleep 0.02; done\n",
        runs.display(),
        dir.path().display()
    );
    // Written by a shell: a file open for writing here could leak into a concurrent fork and fail with ETXTBSY.
    let written = std::process::Command::new("/bin/sh")
        .args(["-c", r#"printf %s "$2" >"$1" && chmod 755 "$1""#, "sh"])
        .arg(&script)
        .arg(&text)
        .status();
    assert!(written.unwrap().success());
    runs
}

#[cfg(unix)]
async fn ended(host: &TrayHost) {
    let ended = async {
        while host.launched.as_ref().unwrap().starting(0) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    timeout(LIMIT, ended).await.expect("the script ends");
}

#[cfg(unix)]
#[tokio::test]
async fn clicks_while_a_desktop_starts_open_only_one() {
    let dir = TempDir::new();
    let runs = waiting_desktop(&dir);
    let (port, mut host) = host(&dir, false);
    host.handle().ready(&Arc::new(DesktopHub::new()));
    for _ in 0..3 {
        port.commands.send(open()).unwrap();
    }
    settle(&mut host).await;
    let first = host.launched.as_ref().expect("launched").pid();
    assert!(host.launched.as_ref().unwrap().starting(0));
    std::fs::write(dir.path().join("go"), b"").unwrap();
    ended(&host).await;
    assert_eq!(std::fs::read_to_string(&runs).unwrap(), "run\n");
    port.commands.send(open()).unwrap();
    settle(&mut host).await;
    assert_ne!(host.launched.as_ref().expect("again").pid(), first);
    ended(&host).await;
    assert_eq!(std::fs::read_to_string(&runs).unwrap(), "run\nrun\n");
}

#[cfg(unix)]
#[tokio::test]
async fn a_desktop_that_attached_once_no_longer_holds_back_a_click() {
    let dir = TempDir::new();
    waiting_desktop(&dir);
    let (port, mut host) = host(&dir, false);
    let hub = Arc::new(DesktopHub::new());
    drop(hub.attach("before".into()).unwrap());
    host.handle().ready(&hub);
    port.commands.send(open()).unwrap();
    port.commands.send(open()).unwrap();
    settle(&mut host).await;
    let first = host.launched.as_ref().expect("launched").pid();
    assert_eq!(
        host.children.handover(),
        first.map(|pid| pid.to_string().into())
    );

    drop(hub.attach("ui".into()).unwrap());
    port.commands.send(open()).unwrap();
    settle(&mut host).await;
    let second = host.launched.as_ref().expect("launched").pid();
    assert_ne!(second, first, "the first one still runs, but was there");
    let both = host.children.handover().unwrap().into_string().unwrap();
    assert_eq!(both.split(',').count(), 2);
    std::fs::write(dir.path().join("go"), b"").unwrap();
    let reaped = async {
        while host.children.handover().is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    timeout(LIMIT, reaped).await.expect("both are reaped");
}

#[test]
fn an_unusable_preference_keeps_akortd_running_with_a_warning() {
    let dir = TempDir::new();
    for (text, keep, warns) in [
        (None, true, false),
        (Some("off"), false, false),
        (Some("on"), true, false),
        (Some("maybe"), true, true),
    ] {
        if let Some(text) = text {
            std::fs::write(dir.path().join(BACKGROUND_FILE), text).unwrap();
        }
        let (kept, log) = launch::tests::logged(|| keep_running(dir.path()));
        assert_eq!(kept, keep, "{text:?}");
        let warned = log.contains("background_preference_unusable");
        assert_eq!(warned, warns, "{text:?}: {log}");
    }
}
