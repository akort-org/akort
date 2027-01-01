use std::future::Future;
use std::mem::ManuallyDrop;
use std::net::{Ipv4Addr, SocketAddr};
use std::panic::resume_unwind;
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use akort_client_core::AkortClient;
use akort_client_grpc::{GrpcAuth, GrpcTransport};
use akort_daemon_kernel::clock::{Clock, ManualClock};
use akort_daemon_kernel::error::{DaemonError, Rejection};
use akort_daemon_kernel::storage::Tx;
use akort_daemon_runtime::daemon::test_support::{TempDir, template};
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig, validate_plaintext_listener};
use akort_daemon_runtime::{fixture, server};
use parking_lot::Mutex;
use tokio::net::TcpListener;
use tokio::runtime::{Builder, Handle};
use tokio::task::JoinError;

use crate::folder;
use crate::traces::{Traces, report};

/// The seeded desktop: the device of [`DemoHost::client`], which the daemon trusts on loopback.
pub const DEVICE: &str = "device-desktop";

const START_LIMIT: Duration = Duration::from_secs(60);
const WRITE_LIMIT: Duration = Duration::from_secs(20);
const STOP_LIMIT: Duration = Duration::from_secs(10);

/// A real daemon with the Atlas scene on loopback. Every method blocks, with or without a tokio runtime; dropping it is [`Self::stop`].
pub struct DemoHost {
    pub daemon: Arc<AkortDaemon>,
    pub endpoint: String,
    clock: Option<Arc<ManualClock>>,
    runtime: Handle,
    owner: Mutex<Option<Owner>>,
}

/// The thread that holds the runtime, because dropping one inside an async test panics.
struct Owner {
    /// Takes the time by which everything must have ended.
    stop: Sender<Instant>,
    done: Receiver<()>,
    traces: Arc<Traces>,
    thread: JoinHandle<Result<(), DaemonError>>,
}

struct Ready {
    daemon: Arc<AkortDaemon>,
    endpoint: String,
    runtime: Handle,
}

impl DemoHost {
    /// Starts at 10:50 of the demo day, on a clock that only the test moves.
    #[track_caller]
    pub fn start() -> Self {
        Self::start_with(|config| config)
    }

    /// [`Self::start`] with a changed configuration.
    #[track_caller]
    pub fn start_with(change: impl FnOnce(DaemonConfig) -> DaemonConfig) -> Self {
        folder::refuse_owner_folder(&std::env::temp_dir()).expect("a temp folder of its own");
        let folder = TempDir::new("demo");
        let (config, clock) = seeded(&folder.0);
        let listen = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        launch(change(config), clock, listen, Some(folder)).expect("start the demo host")
    }

    /// Starts on a folder that the caller keeps and seeds it if it is new. Refuses one with other files, and every address but loopback.
    pub fn open(state_dir: &Path, listen: SocketAddr) -> Result<Self, DaemonError> {
        let (config, clock) = seeded(state_dir);
        launch(config, clock, listen, None)
    }

    /// The owner's client, as [`DEVICE`].
    pub fn client(&self) -> Arc<dyn AkortClient> {
        self.client_as(GrpcAuth::owner(DEVICE, self.daemon.owner_session_token()))
    }

    /// A client with other credentials. Its connection runs on the host, so it also works on a thread without a runtime.
    pub fn client_as(&self, auth: GrpcAuth) -> Arc<dyn AkortClient> {
        let _runtime = self.runtime.enter();
        let transport = GrpcTransport::lazy_with_auth(&self.endpoint, Some(auth));
        Arc::new(transport.expect("the host's own endpoint is valid"))
    }

    /// The daemon's clock. Panics if [`Self::start_with`] gave the daemon another one.
    #[track_caller]
    pub fn clock(&self) -> &ManualClock {
        let clock = self.clock.as_deref();
        clock.expect("start_with replaced the clock of this host")
    }

    /// Commits one write as the daemon itself and returns its result.
    #[track_caller]
    pub fn change<R: Send + 'static>(
        &self,
        decide: impl FnOnce(&mut Tx) -> Result<R, Rejection> + Send + 'static,
    ) -> R {
        let daemon = self.daemon.clone();
        let written = self.on_server(async move { daemon.host(decide).await });
        written
            .expect("the daemon's writer runs")
            .expect("the daemon accepts the change")
    }

    /// Runs `work` on the host's runtime and blocks until it is done.
    #[track_caller]
    pub(crate) fn on_server<T: Send + 'static>(
        &self,
        work: impl Future<Output = T> + Send + 'static,
    ) -> T {
        let (done, result) = channel();
        self.runtime.spawn(async move {
            let _ = done.send(work.await);
        });
        match result.recv_timeout(WRITE_LIMIT) {
            Ok(value) => value,
            Err(RecvTimeoutError::Timeout) => {
                panic!("demo_host_write_timed_out: no result after {WRITE_LIMIT:?}")
            }
            Err(RecvTimeoutError::Disconnected) => {
                panic!("demo_host_write_failed: it panicked or the host has stopped")
            }
        }
    }

    /// Cuts every connection, ends all work and returns when nothing of the host is left. Panics and names it if that takes longer than 10 s.
    #[track_caller]
    pub fn stop(mut self) {
        self.end(STOP_LIMIT);
    }

    #[track_caller]
    fn end(&mut self, limit: Duration) {
        let Some(owner) = self.owner.get_mut().take() else {
            return;
        };
        if let Err(problem) = owner.end(limit) {
            let state = self.daemon.state_dir().display();
            report(&format!("{problem} ({}, {state})", self.endpoint));
            // A second panic would abort the test process and hide the first.
            assert!(thread::panicking(), "{problem}");
        }
    }
}

impl Drop for DemoHost {
    fn drop(&mut self) {
        self.end(STOP_LIMIT);
    }
}

impl Owner {
    fn end(self, limit: Duration) -> Result<(), String> {
        // Fails only if the owner thread has panicked, which the join below reports.
        let _ = self.stop.send(Instant::now() + limit);
        if self.done.recv_timeout(limit) == Err(RecvTimeoutError::Timeout) {
            let waits = self.traces.describe();
            return Err(format!(
                "demo_host_stop_timed_out: after {limit:?} it {waits}"
            ));
        }
        match self.thread.join() {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(format!("demo_host_failed: {error}")),
            Err(_) => Err("demo_host_panicked: its own message is above".to_owned()),
        }
    }
}

fn seeded(state_dir: &Path) -> (DaemonConfig, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::new(fixture::at(10, 50)));
    let config = DaemonConfig::new(state_dir)
        .with_clock(clock.clone())
        .with_atlas_seed()
        .with_account_providers(akort_daemon_harness::test_support::account_port())
        .with_trusted_local_device(Some(DEVICE.to_owned()));
    (config, clock)
}

fn launch(
    mut config: DaemonConfig,
    clock: Arc<ManualClock>,
    listen: SocketAddr,
    folder: Option<TempDir>,
) -> Result<DemoHost, DaemonError> {
    validate_plaintext_listener(listen, false)?;
    config.state_dir = folder::claim(&config.state_dir)?;
    let manual: Arc<dyn Clock> = clock.clone();
    let clock = Arc::ptr_eq(&config.clock, &manual).then_some(clock);
    let (ready, started) = channel();
    let (stop, stopped) = channel();
    let (finished, done) = channel::<()>();
    let traces = Arc::new(Traces::new());
    let owned = traces.clone();
    let thread = thread::Builder::new()
        .name("demo-host".to_owned())
        .spawn(move || {
            let _finished = finished;
            own(folder, config, listen, ready, stopped, &owned)
        })?;
    match started.recv_timeout(START_LIMIT) {
        Ok(Ready {
            daemon,
            endpoint,
            runtime,
        }) => Ok(DemoHost {
            daemon,
            endpoint,
            clock,
            runtime,
            owner: Mutex::new(Some(Owner {
                stop,
                done,
                traces,
                thread,
            })),
        }),
        Err(RecvTimeoutError::Timeout) => {
            panic!("demo_host_start_timed_out: not serving after {START_LIMIT:?}")
        }
        Err(RecvTimeoutError::Disconnected) => match thread.join() {
            Ok(Ok(())) => unreachable!("the host ends only after it reported or failed"),
            Ok(Err(error)) => Err(error),
            Err(panic) => resume_unwind(panic),
        },
    }
}

/// The life of a host on its owner thread. `folder` comes first, so an early return also deletes it last.
fn own(
    folder: Option<TempDir>,
    config: DaemonConfig,
    listen: SocketAddr,
    ready: Sender<Ready>,
    stopped: Receiver<Instant>,
    traces: &Arc<Traces>,
) -> Result<(), DaemonError> {
    let noted = traces.clone();
    let runtime = Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name(traces.thread_name())
        .on_thread_stop(move || noted.note_children())
        .enable_all()
        .build()?;
    // On the runtime, so that what the daemon starts while it opens carries the host's thread name.
    let opening = runtime.spawn(async move {
        let listener = TcpListener::bind(listen).await?;
        Ok::<_, DaemonError>((template::open(config)?, listener))
    });
    let (daemon, listener) = joined(runtime.block_on(opening))?;
    let endpoint = format!("grpc://{}", listener.local_addr()?);
    let serving = runtime.spawn(server::serve(listener, daemon.clone()));
    let started = Ready {
        daemon: daemon.clone(),
        endpoint,
        runtime: runtime.handle().clone(),
    };
    // Without a host, because its start took too long, there is nothing to wait for.
    let _ = ready.send(started);
    let deadline = stopped.recv().unwrap_or_else(|_| Instant::now());
    // The server never ends by itself, so an end before this one is a failure.
    let ended = serving.is_finished().then(|| runtime.block_on(serving));

    daemon.signal_shutdown();
    traces.waits_for("its tasks and blocking work");
    // Closes every socket with the tasks that hold them. The writer still runs, so blocking work can finish.
    drop(runtime);
    traces.waits_for("the writer of its store");
    daemon.shutdown();
    drop(daemon);
    traces.waits_for("threads and processes that it started");
    while !traces.left().is_ok_and(|left| left.is_empty()) {
        if Instant::now() >= deadline {
            // Whatever is left may still use the folder, so it stays.
            let _kept = folder.map(ManuallyDrop::new);
            return Err(DaemonError::Invalid(traces.describe()));
        }
        // Nothing reports the end of a thread or process that its parent did not keep.
        thread::sleep(Duration::from_millis(1));
    }
    traces.waits_for("its folder to be deleted");
    if let Some(folder) = &folder {
        std::fs::remove_dir_all(&folder.0)?;
    }
    match ended {
        None => Ok(()),
        Some(served) => {
            joined(served)?;
            Err(DaemonError::Invalid("the server ended by itself".into()))
        }
    }
}

fn joined<T>(task: Result<T, JoinError>) -> T {
    task.unwrap_or_else(|failed| resume_unwind(failed.into_panic()))
}

#[cfg(test)]
mod tests;
