use std::cell::Cell;
use std::net::TcpListener;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{
    Command, DeviceScope, DeviceStorage, DraftContent, DraftOp, HeldMessage, LocalBatch,
    LocalState, MemoryDeviceStorage, PendingIntent, Rpc, v1,
};
use gpui::{AnyWindowHandle, App, Modifiers, TestAppContext, VisualTestContext, WindowHandle, px};
use tokio::runtime::Runtime;
use tokio::sync::Notify;

use super::*;
use crate::cli::UiMode;
use crate::storage::FileDeviceStorage;
use crate::supervisor::{DEFAULT_DEVICE_ID, DEFAULT_OWNER_PRINCIPAL};
use crate::test_support::TempDir;

fn runtime() -> Runtime {
    Runtime::new().expect("tokio runtime")
}

fn launch(args: &[&str]) -> Launch {
    let args = cli::parse(args.iter().map(|arg| (*arg).to_owned())).expect("valid arguments");
    let fence = QuitFence::new(&args.state_dir, &args.backend, SystemTime::now());
    Launch {
        args,
        install_path: None,
        fence,
    }
}

fn state_of(dir: &TempDir) -> &str {
    dir.path().to_str().expect("a UTF-8 path")
}

/// The reason `prepare` stopped; a session here is a failed test.
fn stopped(launch: &Launch) -> Stop {
    match runtime().block_on(prepare(launch)) {
        Ok(_) => panic!("no backend could be reached"),
        Err(stop) => stop,
    }
}

fn failure(stop: &Stop) -> &str {
    match stop {
        Stop::Failed(message) => message,
        Stop::Quit => panic!("nobody quit"),
    }
}

/// Reserves a loopback port and releases it at once, so a dial fails fast with ECONNREFUSED.
fn closed_loopback_endpoint() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    format!("grpc://{addr}")
}

fn reaches_the_backend(mode_args: &[&str], mode: UiMode, size: &str, view: &str) {
    let dir = TempDir::new("startup-mode");
    let endpoint = closed_loopback_endpoint();
    let mut args = vec!["--backend", &endpoint, "--state-dir", state_of(&dir)];
    args.extend(["--size", size, "--view", view]);
    args.extend(mode_args);
    let launch = launch(&args);
    assert_eq!(launch.args.mode, mode);
    let stop = stopped(&launch);
    assert!(!failure(&stop).is_empty());
    assert_eq!(stop.conclude(), EXIT_BACKEND);
}

#[test]
fn mode_guided_reaches_backend_connect() {
    for mode_args in [&["--mode", "guided"][..], &["--mode=guided"][..]] {
        reaches_the_backend(mode_args, UiMode::Guided, "1440x900", "101-focused");
    }
}

#[test]
fn mode_dense_reaches_backend_connect() {
    for mode_args in [&["--mode", "dense"][..], &["--mode=dense"][..]] {
        let view = "122-command-center-4k";
        reaches_the_backend(mode_args, UiMode::Dense, "2560x1440", view);
    }
}

/// Keeps the order in which the start-up read the device and settled requests on it.
#[derive(Clone, Default)]
struct RecordingStorage {
    memory: MemoryDeviceStorage,
    steps: Arc<Mutex<Vec<&'static str>>>,
}

impl DeviceStorage for RecordingStorage {
    fn load(&self, scope: DeviceScope) -> Rpc<LocalState> {
        self.steps.lock().unwrap().push("read");
        self.memory.load(scope)
    }

    fn commit(&self, batch: LocalBatch) -> Rpc<()> {
        if !batch.remove_intents.is_empty() {
            self.steps.lock().unwrap().push("settled");
        }
        self.memory.commit(batch)
    }
}

const REQUEST: &str = "01950000-0000-7000-8000-000000000001";
const THREAD: &str = "thread-of-nobody";

fn scope() -> DeviceScope {
    DeviceScope {
        environment_id: ENV_LOCAL.to_owned(),
        principal_id: DEFAULT_OWNER_PRINCIPAL.to_owned(),
        device_id: DEFAULT_DEVICE_ID.to_owned(),
    }
}

fn content(text: &str) -> DraftContent {
    DraftContent {
        text: text.to_owned(),
        ..Default::default()
    }
}

/// A message with the outbox that becomes unsent again: the host knows no such thread and refuses it.
fn refused_message() -> (HeldMessage, LocalBatch) {
    let message = HeldMessage {
        request_id: REQUEST.to_owned(),
        thread_id: THREAD.to_owned(),
        content: content("Ship it"),
    };
    let send = Command::Send(v1::SendRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: REQUEST.to_owned(),
            target: Some(v1::Target {
                environment_id: ENV_LOCAL.to_owned(),
                thread_id: Some(THREAD.to_owned()),
                ..Default::default()
            }),
            expected_revision: 0,
            device_id: DEFAULT_DEVICE_ID.to_owned(),
        }),
        delivery_mode: Some(v1::SendDeliveryMode::Queue as i32),
        ..Default::default()
    });
    let mut batch = LocalBatch::new(scope());
    batch.draft_ops.push(DraftOp::BeginSend {
        seq: 1,
        message: message.clone(),
    });
    batch.put_intents.push(PendingIntent {
        client_request_id: REQUEST.to_owned(),
        method: "send".to_owned(),
        payload: send.encode(),
    });
    (message, batch)
}

/// Opens Shadow on `storage`, as `prepare` does with the storage of the state directory.
async fn open_on(storage: impl DeviceStorage) -> Result<Backend, Stop> {
    let launch = launch(&["--backend", "shadow"]);
    let opened = backend::open_backend(&launch.args, None, Arc::new(storage), false);
    opened.await.map_err(Stop::Failed)
}

#[test]
fn an_unsent_message_is_restored_before_drafts_are_read() {
    let (message, batch) = refused_message();
    let storage = RecordingStorage::default();
    let rt = runtime();
    rt.block_on(storage.memory.commit(batch)).unwrap();
    let stored = storage.memory.state(&scope());
    assert!(stored.handed_over.contains_key(REQUEST));

    let opened = rt.block_on(open_on(storage.clone()));
    let backend = opened.unwrap_or_else(|stop| panic!("shadow opens: {stop:?}"));
    let steps = storage.steps.lock().unwrap().clone();
    assert_eq!(steps, ["read", "settled", "read"]);
    let drafts = backend.store.take_loaded_drafts().expect("drafts");
    assert_eq!(drafts.sending, [message]);
    assert!(drafts.handed_over.is_empty());
}

/// Says when the start-up wants to settle a request, and never lets it.
struct StuckStorage {
    disk: FileDeviceStorage,
    settling: Arc<Notify>,
}

impl DeviceStorage for StuckStorage {
    fn load(&self, scope: DeviceScope) -> Rpc<LocalState> {
        self.disk.load(scope)
    }

    fn commit(&self, batch: LocalBatch) -> Rpc<()> {
        if batch.remove_intents.is_empty() {
            return self.disk.commit(batch);
        }
        self.settling.notify_one();
        Box::pin(std::future::pending())
    }
}

fn no_session(_: AnyWindowHandle, _: Ready, _: &mut App) {
    panic!("there is no session");
}

/// The window as `run_app` opens it, for a start-up that makes no session.
fn loading(
    startup: impl Future<Output = Result<Ready, Stop>> + 'static,
    cx: &mut TestAppContext,
) -> (WindowHandle<StartupView>, Rc<Cell<u8>>) {
    let exit = Rc::new(Cell::new(0));
    let view_exit = exit.clone();
    let window = cx.add_window(|window, cx| {
        StartupView::new(startup, no_session, true, view_exit, window, cx)
    });
    (window, exit)
}

/// Closes the window as the owner does: the platform asks first, then removes it.
fn close(window: WindowHandle<StartupView>, cx: &mut TestAppContext) {
    let mut vcx = VisualTestContext::from_window(window.into(), cx);
    assert!(vcx.simulate_close(), "nothing holds the window open");
    cx.run_until_parked();
    let removed = window.update(cx, |_, window, _| window.remove_window());
    removed.expect("the request alone does not remove it");
    cx.run_until_parked();
}

fn message_in(window: WindowHandle<StartupView>, cx: &mut TestAppContext) -> String {
    let message = window.update(cx, |view, _, _| view.message().to_string());
    message.expect("the window is open")
}

#[gpui::test]
fn the_loading_view_says_that_akort_starts(cx: &mut TestAppContext) {
    let (window, _) = loading(std::future::pending(), cx);
    cx.run_until_parked();
    assert_eq!(message_in(window, cx), "Starting Akort…");
    let mut vcx = VisualTestContext::from_window(window.into(), cx);
    let drawn = vcx.debug_bounds("startup-message").expect("it is drawn");
    assert!(drawn.size.width > px(0.0) && drawn.size.height > px(0.0));
    assert_eq!(vcx.debug_bounds("startup-quit"), None);
}

#[gpui::test]
fn a_failure_reaches_the_window(cx: &mut TestAppContext) {
    let dir = TempDir::new("startup-failure");
    let endpoint = closed_loopback_endpoint();
    let args = ["--backend", &endpoint, "--state-dir", state_of(&dir)];
    let stop = stopped(&launch(&args));
    let message = failure(&stop).to_owned();

    let (window, exit) = loading(async move { Err(stop) }, cx);
    cx.run_until_parked();
    assert_eq!(message_in(window, cx), message);
    let mut vcx = VisualTestContext::from_window(window.into(), cx);
    assert!(vcx.debug_bounds("startup-message").is_some());

    let quit = vcx.debug_bounds("startup-quit").expect("a Quit button");
    vcx.simulate_click(quit.center(), Modifiers::none());
    vcx.run_until_parked();
    assert!(cx.windows().is_empty(), "Quit closes the last window");
    assert_eq!(exit.get(), EXIT_BACKEND);
}

#[gpui::test]
fn a_result_that_waits_when_the_window_closes_is_not_heard(cx: &mut TestAppContext) {
    let rt = runtime();
    let backend = rt.block_on(open_on(MemoryDeviceStorage::new()));
    let ready = backend.map(|backend| Ready {
        backend,
        attendance: None,
    });
    assert!(ready.is_ok(), "a session could be built");
    for result in [Err(Stop::Failed("too late".to_owned())), ready] {
        let (done, outcome) = oneshot::channel();
        let startup = async move { outcome.await.expect("a result") };
        let (window, exit) = loading(startup, cx);
        cx.run_until_parked();
        // Queued first, but the close request comes before its turn; `no_session` panics if it is heard.
        assert!(done.send(result).is_ok(), "the start-up is waited for");
        close(window, cx);
        assert_eq!(exit.get(), 0);
    }
}

#[gpui::test]
fn a_start_up_cut_off_before_the_outbox_settled_loses_nothing(cx: &mut TestAppContext) {
    const DRAFT_THREAD: &str = "thread-with-a-draft";
    const LIMIT: Duration = Duration::from_secs(30);
    let dir = TempDir::new("startup-cut-off");
    let disk = || FileDeviceStorage::in_state_dir(dir.path()).expect("the device file");
    let (message, mut batch) = refused_message();
    batch.draft_ops.push(DraftOp::Save {
        thread_id: DRAFT_THREAD.to_owned(),
        seq: 1,
        content: Some(content("Not yet")),
    });
    // It lives to the end, so only the closed window can end the start-up.
    let rt = runtime();
    rt.block_on(disk().commit(batch)).unwrap();

    let settling = Arc::new(Notify::new());
    let stuck = StuckStorage {
        disk: disk(),
        settling: settling.clone(),
    };
    let (running, ended) = oneshot::channel::<()>();
    let startup = run(rt.handle().clone(), async move {
        let _running = running;
        let _ = open_on(stuck).await;
        // Only the cancel can let go of `running`; the outbox gives up by itself after a while.
        std::future::pending::<Result<Ready, Stop>>().await
    });
    let (window, exit) = loading(startup, cx);
    cx.run_until_parked();
    let reached = rt.block_on(async { tokio::time::timeout(LIMIT, settling.notified()).await });
    reached.expect("the start-up settles the outbox");
    close(window, cx);
    let ended = rt.block_on(async { tokio::time::timeout(LIMIT, ended).await });
    assert!(ended.expect("the start-up is ended").is_err());
    assert_eq!(exit.get(), 0);
    let left = rt.block_on(disk().load(scope())).unwrap();
    assert!(left.intents.contains_key(REQUEST), "it had not settled");

    let opened = rt.block_on(open_on(disk()));
    let backend = opened.unwrap_or_else(|stop| panic!("it starts again: {stop:?}"));
    let drafts = backend.store.take_loaded_drafts().expect("drafts");
    assert_eq!(drafts.sending, [message]);
    assert_eq!(drafts.drafts.get(DRAFT_THREAD), Some(&content("Not yet")));
}

#[cfg(unix)]
mod local {
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    use std::path::Path;

    use akort_host_fs::desktop_state::QUIT_FILE;

    use super::*;
    use crate::storage::DEVICE_STORAGE_FILE;
    use crate::supervisor::{DAEMON_BINARY_NAME, SESSION_TOKEN_FILE};

    /// A desktop binary's path whose neighbour is an akortd that notes each start in `starts` and then runs `body`.
    fn install(dir: &Path, body: &str) -> PathBuf {
        let bin = dir.join("bin");
        std::fs::create_dir(&bin).expect("the install dir");
        let akortd = bin.join(DAEMON_BINARY_NAME);
        let starts = dir.join("starts");
        let script = format!(
            "#!/bin/sh\necho started >> '{}'\n{body}\n",
            starts.display()
        );
        std::fs::write(&akortd, script).expect("write the script");
        let mode = std::fs::Permissions::from_mode(0o700);
        std::fs::set_permissions(&akortd, mode).expect("chmod");
        bin.join("akort-desktop")
    }

    fn starts(dir: &Path) -> usize {
        std::fs::read_to_string(dir.join("starts")).map_or(0, |text| text.lines().count())
    }

    /// Starts up on an akortd that never serves and after `pause` seconds writes the Quit its tray was asked for.
    fn quit_by_the_daemon(pause: u32) -> (TempDir, Stop) {
        let dir = TempDir::new("startup-quit");
        let state = dir.path().join("state");
        std::fs::create_dir(&state).expect("the state dir");
        let marker = state.join(QUIT_FILE);
        let body = format!("sleep {pause}\necho {} > '{}'", u64::MAX, marker.display());
        let mut launch = launch(&["--state-dir", state.to_str().expect("a UTF-8 path")]);
        launch.install_path = Some(install(dir.path(), &body));
        let stop = stopped(&launch);
        (dir, stop)
    }

    #[test]
    fn a_quit_while_the_daemon_starts_ends_with_0() {
        let (dir, stop) = quit_by_the_daemon(0);
        assert_eq!(stop, Stop::Quit);
        assert_eq!(stop.conclude(), 0);
        assert_eq!(starts(dir.path()), 1, "it had begun to start akortd");
    }

    #[test]
    fn no_second_akortd_is_started_while_the_first_one_starts() {
        let (dir, stop) = quit_by_the_daemon(2);
        assert_eq!(stop, Stop::Quit);
        assert_eq!(starts(dir.path()), 1);
    }

    /// An akortd this test started; it is ended through its own handle, which no other process can have.
    struct Served(std::process::Child);

    impl Served {
        /// Starts a copy of `akortd` with nothing of the owner's session: neither its home nor its bus, where a tray
        /// would show. A copy, because akortd first settles an interrupted update that it finds beside its own file,
        /// whichever state dir that update names.
        fn start(akortd: &Path, home: &Path, state: &Path) -> Self {
            const SHIM: &str = "akort-shim";
            let installed = home.join("served");
            std::fs::create_dir(&installed).expect("its install dir");
            let copy = installed.join(DAEMON_BINARY_NAME);
            std::fs::copy(akortd, &copy).expect("copy akortd");
            // A release build refuses to start without it and says so; a debug build does not need it.
            let shim = akortd.with_file_name(SHIM);
            if shim.exists() {
                std::fs::copy(&shim, installed.join(SHIM)).expect("copy the shim");
            }
            let child = std::process::Command::new(&copy)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", home)
                .env("XDG_RUNTIME_DIR", home)
                .arg("--state-dir")
                .arg(state)
                .args(["--update-check-interval-secs", "0"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .spawn();
            Self(child.expect("start akortd"))
        }

        /// Looks again until it answers, because akortd tells nobody else that it serves.
        async fn answers(&mut self, launch: &Launch) {
            let token = launch.args.state_dir.join(SESSION_TOKEN_FILE);
            let serves = async {
                let backend = &launch.args.backend;
                while let Err(error) = connect_scoped(backend.clone(), Some(token.clone())).await {
                    let ended = self.0.try_wait().expect("read how akortd does");
                    assert_eq!(ended, None, "akortd ended: {error}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            };
            let served = tokio::time::timeout(Duration::from_secs(60), serves).await;
            served.expect("akortd serves in time");
        }
    }

    impl Drop for Served {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    #[ignore = "needs a built akortd"]
    fn prepare_starts_no_second_akortd() {
        const AKORTD: &str = "AKORT_TEST_AKORTD";
        let akortd = std::env::var(AKORTD)
            .unwrap_or_else(|_| panic!("{AKORTD} must hold the path of a built akortd"));
        let akortd = Path::new(&akortd);
        assert!(akortd.is_absolute(), "{AKORTD}: {}", akortd.display());
        let dir = TempDir::new("one");
        let state = dir.path().join("s");
        let mut launch = launch(&["--state-dir", state.to_str().expect("a UTF-8 path")]);
        launch.install_path = Some(install(dir.path(), ""));
        let mut served = Served::start(akortd, dir.path(), &state);
        runtime().block_on(async {
            served.answers(&launch).await;
            let ready = prepare(&launch).await;
            let ready = ready.unwrap_or_else(|stop| panic!("akortd serves: {stop:?}"));
            assert_eq!(starts(dir.path()), 0, "after the start-up");
            let attendance = ready.attendance.expect("a watched akortd");
            // Longer than the pause between two looks of the watch.
            let watched = tokio::time::timeout(Duration::from_secs(5), attendance.watch).await;
            assert!(watched.is_err(), "the watch goes on");
            assert_eq!(starts(dir.path()), 0, "after the handover to the watch");
        });
        let ended = served.0.try_wait().expect("read how akortd does");
        assert_eq!(ended, None, "the same akortd served all along");
    }

    #[test]
    fn a_dead_socket_fails_with_3_and_writes_nothing() {
        let dir = TempDir::new("foreign-socket");
        let (state, other) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::create_dir(&other).expect("the other state dir");
        let socket = format!("unix://{}", other.join("akortd.sock").display());
        let state_arg = state.to_str().expect("a UTF-8 path");
        let mut launch = launch(&["--backend", &socket, "--state-dir", state_arg]);
        launch.install_path = Some(install(dir.path(), ""));
        assert_eq!(launch.fence.owner().get(), Ownership::Foreign);
        let stop = stopped(&launch);
        assert!(failure(&stop).contains("no akortd answers"), "{stop:?}");
        assert_eq!(stop.conclude(), EXIT_BACKEND);
        assert_eq!(starts(dir.path()), 0, "no akortd was started");
        assert!(!state.exists(), "nothing was written");
    }

    #[test]
    fn symlinked_storage_is_refused() {
        let dir = TempDir::new("symlink-device-storage");
        let outside = dir.path().join("outside.json");
        std::fs::write(&outside, b"{}").expect("write outside");
        symlink(&outside, dir.path().join(DEVICE_STORAGE_FILE)).expect("symlink");
        let endpoint = closed_loopback_endpoint();
        let args = ["--backend", &endpoint, "--state-dir", state_of(&dir)];
        let stop = stopped(&launch(&args));
        assert!(failure(&stop).contains("symlink"), "{stop:?}");
        assert_eq!(stop.conclude(), EXIT_BACKEND);
    }
}
