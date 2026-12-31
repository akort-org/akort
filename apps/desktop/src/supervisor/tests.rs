use std::sync::{Arc, Mutex};

use super::*;
use crate::handoff::tests::TempDir;

mod bridge;
mod local_trust;

fn block_on<F: Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

#[derive(Default)]
struct World {
    healthy: bool,
    lock: Option<UpdateLockProbe>,
    children: Vec<ChildStatus>,
    spawns: Vec<Vec<OsString>>,
    sleeps: Vec<(SupervisorState, Duration)>,
    states: Vec<SupervisorState>,
    statuses: Vec<v1::UpdateStatus>,
    status_calls: usize,
    clock: Duration,
    probe_cost: Duration,
    quit: bool,
}

/// Of a pipe, which does not tell by itself whose akortd serves it.
fn unsettled_fence(state_dir: &Path) -> QuitFence {
    let name = r"\\.\pipe\akortd-S-1".to_owned();
    let mode = BackendMode::NamedPipe { name };
    QuitFence::new(state_dir, &mode, std::time::SystemTime::now(), None)
}

type Script = Box<dyn FnMut(&mut World) + Send>;

#[derive(Clone)]
struct Fake {
    epoch: Instant,
    fence: QuitFence,
    world: Arc<Mutex<World>>,
    on_sleep: Arc<Mutex<Script>>,
    on_spawn: Arc<Mutex<Script>>,
    /// Where the saved choice is; nothing is saved there unless a test does it.
    state_dir: PathBuf,
    trust_read: Arc<Mutex<Vec<bool>>>,
}

impl Fake {
    fn new(
        on_spawn: impl FnMut(&mut World) + Send + 'static,
        on_sleep: impl FnMut(&mut World) + Send + 'static,
    ) -> Self {
        Self {
            epoch: Instant::now(),
            fence: unsettled_fence(Path::new("/state")),
            world: Arc::default(),
            on_sleep: Arc::new(Mutex::new(Box::new(on_sleep))),
            on_spawn: Arc::new(Mutex::new(Box::new(on_spawn))),
            state_dir: PathBuf::from("/state"),
            trust_read: Arc::default(),
        }
    }

    fn world(&self) -> std::sync::MutexGuard<'_, World> {
        self.world.lock().unwrap()
    }

    fn supervisor(&self, seed_atlas: bool) -> Supervisor<Fake> {
        self.supervisor_with(DaemonArgs::plain(Path::new("/state"), seed_atlas))
    }

    fn supervisor_with(&self, args: DaemonArgs) -> Supervisor<Fake> {
        Supervisor::new(self.clone(), PathBuf::from("/opt/akort/akortd"), args)
    }

    fn backoffs(&self) -> Vec<Duration> {
        self.world()
            .sleeps
            .iter()
            .filter(|(s, _)| *s == SupervisorState::Backoff)
            .map(|(_, d)| *d)
            .collect()
    }
}

impl SupervisorOps for Fake {
    type Child = usize;

    fn probe_update_lock(&self) -> std::io::Result<UpdateLockProbe> {
        Ok(self.world().lock.unwrap_or(UpdateLockProbe::Clear))
    }

    async fn probe_health(&self) -> Result<(), String> {
        let mut world = self.world();
        let cost = world.probe_cost;
        world.clock += cost;
        if world.healthy {
            Ok(())
        } else {
            Err("down".into())
        }
    }

    async fn update_status(&self) -> Result<v1::UpdateStatus, String> {
        let mut world = self.world();
        world.status_calls += 1;
        let next = if world.statuses.len() > 1 {
            world.statuses.remove(0)
        } else {
            world.statuses.first().cloned().unwrap_or_default()
        };
        Ok(next)
    }

    fn spawn_daemon(&self, _program: &Path, args: &[OsString]) -> std::io::Result<usize> {
        let mut world = self.world();
        world.spawns.push(args.to_vec());
        world.children.push(ChildStatus::Running);
        (self.on_spawn.lock().unwrap())(&mut world);
        Ok(world.children.len() - 1)
    }

    fn child_status(&self, child: &mut usize) -> ChildStatus {
        self.world().children[*child]
    }

    async fn sleep(&self, duration: Duration) {
        let mut world = self.world();
        let state = world
            .states
            .last()
            .copied()
            .unwrap_or(SupervisorState::Probing);
        world.sleeps.push((state, duration));
        world.clock += duration;
        (self.on_sleep.lock().unwrap())(&mut world);
    }

    fn now(&self) -> Instant {
        self.epoch + self.world().clock
    }

    fn quit_requested(&self) -> bool {
        self.world().quit
    }

    fn local_trust(&self) -> bool {
        let trust = crate::local_trust_pref::load(&self.state_dir).0;
        self.trust_read.lock().unwrap().push(trust);
        trust
    }

    fn ownership(&self) -> Ownership {
        self.fence.owner().get()
    }

    fn answered(&self, own_child: bool) {
        self.fence.owner().answered(own_child);
    }

    fn observe(&self, state: SupervisorState) {
        self.world().states.push(state);
    }
}

fn os(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

#[test]
fn spawns_akortd_over_local_ipc_only_with_state_dir() {
    let fake = Fake::new(|_| {}, |w| w.healthy = true);
    let mut sup = fake.supervisor(false);
    assert_eq!(block_on(sup.ensure_ready()), Ok(Readiness::Attached));
    let world = fake.world();
    assert_eq!(world.spawns, vec![os(&["--state-dir", "/state"])]);
    assert!(
        !world.spawns[0]
            .iter()
            .any(|a| a == "--listen" || a == "--seed-atlas")
    );
    assert_eq!(sup.state, SupervisorState::Attached);
}

#[test]
fn seed_atlas_is_passed_only_when_opted_in() {
    let fake = Fake::new(|_| {}, |w| w.healthy = true);
    assert_eq!(
        block_on(fake.supervisor(true).ensure_ready()),
        Ok(Readiness::Attached)
    );
    assert_eq!(
        fake.world().spawns,
        vec![os(&["--state-dir", "/state", "--seed-atlas"])]
    );
}

#[test]
fn attaches_to_an_already_healthy_daemon_without_spawning() {
    let fake = Fake::new(|_| panic!("must not spawn"), |_| {});
    fake.world().healthy = true;
    let mut sup = fake.supervisor(false);
    assert_eq!(block_on(sup.ensure_ready()), Ok(Readiness::Attached));
    assert!(fake.world().spawns.is_empty());
    assert!(fake.world().sleeps.is_empty());
    assert_eq!(sup.state, SupervisorState::Attached);
}

#[test]
fn crash_restarts_back_off_exponentially_and_reset_once_healthy() {
    let fake = Fake::new(
        |w| {
            let crashes_before_ready = 6;
            let n = w.children.len();
            if n <= crashes_before_ready {
                w.children[n - 1] = ChildStatus::Exited { code: Some(1) };
            }
        },
        |w| {
            if w.children.len() > 6 && w.children.last() == Some(&ChildStatus::Running) {
                w.healthy = true;
            }
        },
    );
    let mut sup = fake.supervisor(false);
    assert_eq!(block_on(sup.ensure_ready()), Ok(Readiness::Attached));
    let ms = |v: &[u64]| {
        v.iter()
            .map(|m| Duration::from_millis(*m))
            .collect::<Vec<_>>()
    };
    assert_eq!(fake.backoffs(), ms(&[200, 400, 800, 1600, 3200, 6400]));
    assert_eq!(fake.world().spawns.len(), 7);

    let mut backoff = Backoff::new();
    let capped: Vec<_> = (0..9).map(|_| backoff.take()).collect();
    assert_eq!(capped.last(), Some(&BACKOFF_MAX));

    // The attached daemon dies at runtime: the first respawn waits the initial backoff again.
    fake.world().sleeps.clear();
    fake.world().healthy = false;
    fake.world().children[6] = ChildStatus::Exited { code: Some(1) };
    *fake.on_spawn.lock().unwrap() = Box::new(|_| {});
    *fake.on_sleep.lock().unwrap() = Box::new(|w| {
        if w.children.len() > 7 {
            w.healthy = true;
        }
    });
    block_on(sup.keep_alive());
    assert_eq!(fake.backoffs(), ms(&[200]));
    assert_eq!(sup.state, SupervisorState::Attached);
}

#[test]
fn a_held_update_lock_waits_and_attaches_to_the_updated_daemon_without_spawning() {
    let fake = Fake::new(
        |_| panic!("must never launch akortd while an update holds the lock"),
        |w| {
            if w.sleeps.len() == 5 {
                w.healthy = true;
            }
        },
    );
    fake.world().lock = Some(UpdateLockProbe::ActiveUpdateHeld);
    let mut sup = fake.supervisor(false);
    assert_eq!(block_on(sup.ensure_ready()), Ok(Readiness::Attached));
    let world = fake.world();
    assert!(world.spawns.is_empty());
    assert!(
        world
            .sleeps
            .iter()
            .all(|(s, d)| *s == SupervisorState::WaitingForUpdate && *d == UPDATE_POLL)
    );
    assert_eq!(world.states.last(), Some(&SupervisorState::Attached));
}

#[test]
fn a_held_update_lock_at_runtime_never_respawns() {
    let fake = Fake::new(
        |_| panic!("must not spawn during an update"),
        |w| {
            if w.sleeps.len() == 3 {
                w.lock = Some(UpdateLockProbe::Clear);
                w.healthy = true;
            }
        },
    );
    fake.world().lock = Some(UpdateLockProbe::ActiveUpdateHeld);
    let mut sup = fake.supervisor(false);
    block_on(sup.keep_alive());
    assert!(fake.backoffs().is_empty(), "an update is not a crash");
    assert_eq!(sup.state, SupervisorState::Attached);
}

#[test]
fn an_update_lock_that_never_clears_times_out_without_spawning() {
    let fake = Fake::new(|_| panic!("must not spawn"), |_| {});
    fake.world().lock = Some(UpdateLockProbe::ActiveUpdateHeld);
    let err = block_on(fake.supervisor(false).ensure_ready()).unwrap_err();
    assert!(err.contains("update"), "{err}");
}

#[test]
fn an_interrupted_update_spawns_akortd_for_boot_recovery() {
    let fake = Fake::new(
        |w| w.lock = Some(UpdateLockProbe::Clear),
        |w| {
            if !w.spawns.is_empty() {
                w.healthy = true;
            }
        },
    );
    fake.world().lock = Some(UpdateLockProbe::InterruptedUpdate);
    assert_eq!(
        block_on(fake.supervisor(false).ensure_ready()),
        Ok(Readiness::Attached)
    );
    assert_eq!(fake.world().spawns.len(), 1);
}

#[test]
fn a_clean_exit_gets_a_reexec_grace_before_any_respawn() {
    let fake = Fake::new(
        |w| {
            let n = w.children.len();
            w.children[n - 1] = ChildStatus::Exited { code: Some(0) };
        },
        |w| {
            if w.sleeps.len() == 10 {
                w.healthy = true;
            }
        },
    );
    assert_eq!(
        block_on(fake.supervisor(false).ensure_ready()),
        Ok(Readiness::Attached)
    );
    assert_eq!(
        fake.world().spawns.len(),
        1,
        "the re-exec'd successor came up"
    );
    assert!(fake.backoffs().is_empty());
}

/// An akortd that only leaves `spawned` behind.
fn script(program: &Path, spawned: &Path) {
    std::fs::create_dir_all(program.parent().unwrap()).unwrap();
    std::fs::write(program, format!("#!/bin/sh\ntouch {}\n", spawned.display())).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(program, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
}

fn write_quit_marker(dir: &TempDir, at: std::time::SystemTime) {
    let since = at.duration_since(std::time::UNIX_EPOCH).unwrap();
    let marker = dir.path().join(akort_host_fs::desktop_state::QUIT_FILE);
    std::fs::write(marker, since.as_millis().to_string()).unwrap();
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_failed_child_is_reported_once_even_when_a_successor_already_answers() {
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _logged = tracing::subscriber::set_default(subscriber);
    let fake = Fake::new(
        |w| {
            *w.children.last_mut().unwrap() = ChildStatus::Exited { code: Some(101) };
            w.healthy = true;
        },
        |_| {},
    );
    let mut sup = fake.supervisor(false);
    assert_eq!(block_on(sup.ensure_ready()), Ok(Readiness::Attached));
    assert!(sup.child.is_none(), "reaped");
    block_on(sup.keep_alive());
    let logged = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert_eq!(logged.matches("akortd_exited").count(), 1, "{logged}");
    assert!(logged.contains("101"), "{logged}");
    assert_eq!(fake.world().spawns.len(), 1);
}

#[test]
fn a_startup_that_times_out_names_the_last_probe_error() {
    let fake = Fake::new(|_| {}, |_| {});
    let error = block_on(fake.supervisor(false).ensure_ready()).unwrap_err();
    assert!(error.contains("did not become ready"), "{error}");
    assert!(error.contains("last probe: down"), "{error}");
}

#[test]
fn a_refused_configuration_keeps_the_tray_flags() {
    let fake = Fake::new(
        |w| {
            if w.spawns.len() < 3 {
                *w.children.last_mut().unwrap() = ChildStatus::Exited { code: Some(2) };
            }
        },
        |w| w.healthy = w.children.last() == Some(&ChildStatus::Running),
    );
    let args = DaemonArgs::plain(Path::new("/state"), false).with_tray(None);
    let mut sup = fake.supervisor_with(args.clone());
    assert_eq!(block_on(sup.ensure_ready()), Ok(Readiness::Attached));
    assert_eq!(fake.world().spawns, vec![args.current(); 3]);
}

#[test]
fn the_akortd_of_another_state_dir_is_waited_for_and_never_replaced() {
    let fake = Fake::new(
        |_| panic!("must not start ours in its place"),
        |w| w.healthy = w.sleeps.len() > 20,
    );
    let other = TempDir::new("foreign");
    let other = std::fs::canonicalize(other.path()).unwrap();
    fake.fence.owner().reported(&other.display().to_string());
    fake.world().lock = Some(UpdateLockProbe::ActiveUpdateHeld);
    let mut sup = fake.supervisor(false);
    block_on(sup.keep_alive());
    assert_eq!(sup.state, SupervisorState::Attached, "it came back");
    let world = fake.world();
    assert!(world.states.contains(&SupervisorState::ForeignDaemonGone));
    assert!(world.spawns.is_empty());
}

#[test]
fn a_quit_before_akortd_is_up_ends_the_start_without_a_spawn() {
    for lock in [UpdateLockProbe::Clear, UpdateLockProbe::ActiveUpdateHeld] {
        let fake = Fake::new(|_| panic!("must not spawn after a Quit"), |_| {});
        fake.world().quit = true;
        fake.world().lock = Some(lock);
        let mut sup = fake.supervisor(false);
        assert_eq!(block_on(sup.ensure_ready()), Ok(Readiness::QuitRequested));
    }
}

#[test]
fn an_akortd_we_only_found_is_not_replaced_until_it_is_known_to_be_ours() {
    let mut fake = Fake::new(
        |w| w.healthy = true,
        |w| assert!(w.sleeps.len() < 50, "waits for ever"),
    );
    let dir = TempDir::new("found");
    fake.fence = unsettled_fence(dir.path());
    fake.world().healthy = true;
    let mut sup = fake.supervisor(false);
    assert_eq!(block_on(sup.ensure_ready()), Ok(Readiness::Attached));
    assert_eq!(fake.fence.owner().get(), Ownership::Unknown);
    fake.world().healthy = false;
    let refused = block_on(sup.ensure_ready()).unwrap_err();
    assert!(
        refused.contains("not the one of this state directory"),
        "{refused}"
    );
    assert!(fake.world().spawns.is_empty());
    assert!(fake.world().clock < REEXEC_GRACE + 2 * WATCH_INTERVAL);

    let fence = fake.fence.clone();
    *fake.on_sleep.lock().unwrap() = Box::new(move |_| {
        let own = fence.state_dir().display().to_string();
        fence.owner().reported(&own);
    });
    block_on(sup.keep_alive());
    assert_eq!(fake.world().spawns.len(), 1);
    assert_eq!(fake.fence.owner().get(), Ownership::Ours, "we started it");
}

#[cfg(unix)]
#[test]
fn a_socket_in_another_directory_never_starts_ours() {
    let (dir, other) = (TempDir::new("own-dir"), TempDir::new("other-dir"));
    let install = dir.path().join("bin/akort-desktop");
    let spawned = dir.path().join("spawned");
    script(&install.with_file_name(DAEMON_BINARY_NAME), &spawned);
    let state = dir.path().join("state");
    let mode = BackendMode::local_unix(other.path());
    let fence = QuitFence::new(&state, &mode, std::time::SystemTime::now(), None);
    let args = DaemonArgs::plain(&state, false);
    let mut sup = supervise(&mode, None, Some(&install), args, &fence).unwrap();
    let ready = block_on(async {
        tokio::time::pause();
        tokio::time::timeout(Duration::from_secs(20), sup.ensure_ready()).await
    });
    assert!(ready.expect("gives up soon").is_err());
    assert!(
        sup.child.is_none(),
        "a script just started may not have run yet"
    );
    assert!(!spawned.exists() && !state.exists());
}

/// Only the marker says it here: the supervisor knows nothing of the presence stream.
#[test]
fn a_quit_while_watching_ends_the_watch_and_never_respawns() {
    for exit in [Some(0), Some(1), None] {
        let fake = Fake::new(|_| {}, |w| w.healthy = !w.quit);
        let mut sup = fake.supervisor(false);
        assert_eq!(block_on(sup.ensure_ready()), Ok(Readiness::Attached));
        *fake.on_spawn.lock().unwrap() = Box::new(|_| panic!("must not spawn after a Quit"));
        *fake.on_sleep.lock().unwrap() = Box::new(move |w| {
            w.quit = true;
            w.healthy = false;
            w.children[0] = ChildStatus::Exited { code: exit };
        });
        let end = block_on(sup.watch(PathBuf::from("/state"), None));
        assert_eq!(end, WatchEnd::QuitRequested, "{exit:?}");
        assert_eq!(fake.world().spawns.len(), 1);
    }
}

#[test]
fn a_quit_during_the_respawn_backoff_still_wins() {
    let fake = Fake::new(
        |w| *w.children.last_mut().unwrap() = ChildStatus::Exited { code: Some(1) },
        |w| w.quit = w.states.last() == Some(&SupervisorState::Backoff),
    );
    let mut sup = fake.supervisor(false);
    assert_eq!(block_on(sup.ensure_ready()), Ok(Readiness::QuitRequested));
    assert_eq!(fake.world().spawns.len(), 1);
}

#[test]
fn the_real_supervisor_starts_nothing_after_the_quit_marker() {
    let dir = TempDir::new("quit-marker");
    let started = std::time::SystemTime::now();
    write_quit_marker(&dir, started + Duration::from_millis(5));
    let spawned = dir.path().join("spawned");
    let program = dir.path().join(DAEMON_BINARY_NAME);
    script(&program, &spawned);
    let mode = BackendMode::local_ipc(dir.path()).unwrap();
    let install = dir.path().join("akort-desktop");
    let ready = |started| {
        let args = DaemonArgs::plain(dir.path(), false);
        let fence = QuitFence::new(dir.path(), &mode, started, None);
        let mut sup = supervise(&mode, None, Some(&install), args, &fence).unwrap();
        block_on(async { tokio::time::timeout(Duration::from_secs(2), sup.ensure_ready()).await })
    };
    assert_eq!(ready(started), Ok(Ok(Readiness::QuitRequested)));
    assert!(!spawned.exists());
    #[cfg(unix)]
    {
        let later = ready(started + Duration::from_secs(1));
        assert!(
            later.is_err(),
            "a later launch keeps starting it: {later:?}"
        );
        assert!(spawned.exists());
    }
}

#[test]
fn a_daemon_that_never_serves_fails_startup_by_deadline() {
    let fake = Fake::new(|_| {}, |_| {});
    let err = block_on(fake.supervisor(false).ensure_ready()).unwrap_err();
    assert!(err.contains("did not become ready"), "{err}");
    assert_eq!(
        fake.world().spawns.len(),
        1,
        "a running child is not respawned"
    );
}

#[test]
fn slow_health_probes_count_against_the_startup_deadline() {
    let fake = Fake::new(|_| {}, |_| {});
    fake.world().probe_cost = PROBE_TIMEOUT;
    let err = block_on(fake.supervisor(false).ensure_ready()).unwrap_err();
    assert!(err.contains("did not become ready"), "{err}");
    let world = fake.world();
    let per_round = PROBE_TIMEOUT + START_POLL;
    assert!(world.clock >= STARTUP_DEADLINE, "{:?}", world.clock);
    assert!(
        world.clock <= STARTUP_DEADLINE + per_round,
        "gave up {:?} past the deadline",
        world.clock - STARTUP_DEADLINE
    );
}

#[test]
fn a_released_update_lock_gives_an_attached_daemon_a_reexec_grace() {
    let fake = Fake::new(
        |_| panic!("must not race the re-exec'd successor"),
        |w| {
            if w.sleeps.len() == 3 {
                w.lock = Some(UpdateLockProbe::Clear);
            }
            if w.sleeps.len() == 3 + 20 {
                w.healthy = true;
            }
        },
    );
    fake.world().lock = Some(UpdateLockProbe::ActiveUpdateHeld);
    let mut sup = fake.supervisor(false);
    assert_eq!(block_on(sup.ensure_ready()), Ok(Readiness::Attached));
    assert!(fake.world().spawns.is_empty());
    assert_eq!(sup.state, SupervisorState::Attached);

    // A successor that never comes up is replaced once the grace runs out.
    let fake = Fake::new(
        |w| w.healthy = true,
        |w| {
            if w.sleeps.len() == 3 {
                w.lock = Some(UpdateLockProbe::Clear);
            }
        },
    );
    fake.world().lock = Some(UpdateLockProbe::ActiveUpdateHeld);
    block_on(fake.supervisor(false).keep_alive());
    let world = fake.world();
    assert_eq!(world.spawns.len(), 1);
    let after_release: Duration = world.sleeps[3..].iter().map(|(_, d)| *d).sum();
    assert!(after_release >= REEXEC_GRACE, "{after_release:?}");
}

#[test]
fn dropping_the_supervisor_leaves_its_daemon_running() {
    let fake = Fake::new(|_| {}, |w| w.healthy = true);
    let mut sup = fake.supervisor(false);
    assert_eq!(block_on(sup.ensure_ready()), Ok(Readiness::Attached));
    drop(sup);
    assert_eq!(fake.world().children, vec![ChildStatus::Running]);
}

#[cfg(target_os = "linux")]
#[test]
fn spawned_daemon_is_detached_and_survives_the_supervisor() {
    let dir = TempDir::new("detach");
    let ops = SystemSupervisorOps {
        mode: BackendMode::local_unix(dir.path()),
        token_file: None,
        state_dir: dir.path().to_path_buf(),
        fence: unsettled_fence(dir.path()),
    };
    let child = ops
        .spawn_daemon(Path::new("sleep"), &os(&["30"]))
        .expect("spawn sleep");
    let pid = child.id();
    drop(child);
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).expect("still alive");
    let pgid: u32 = stat
        .rsplit(')')
        .next()
        .unwrap()
        .split_whitespace()
        .nth(2)
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(pgid, pid, "own process group");
    let fds = std::fs::read_link(format!("/proc/{pid}/fd/1")).unwrap();
    assert_eq!(
        fds,
        PathBuf::from("/dev/null"),
        "stdout is never piped to the UI"
    );
    let _ = Command::new("kill").arg(pid.to_string()).status();
}

#[test]
fn probe_update_lock_reads_both_files_without_creating_them() {
    let dir = TempDir::new("probe-lock");
    let state = dir.path();
    assert_eq!(probe_update_lock(state).unwrap(), UpdateLockProbe::Clear);
    assert!(
        !state.join(UPDATE_LOCK_GUARD_FILE).exists(),
        "never created"
    );

    std::fs::write(state.join(UPDATE_LOCK_FILE), b"{}").unwrap();
    assert_eq!(
        probe_update_lock(state).unwrap(),
        UpdateLockProbe::InterruptedUpdate
    );

    let guard = std::fs::File::create(state.join(UPDATE_LOCK_GUARD_FILE)).unwrap();
    assert_eq!(
        probe_update_lock(state).unwrap(),
        UpdateLockProbe::InterruptedUpdate
    );
    guard.lock().unwrap();
    assert_eq!(
        probe_update_lock(state).unwrap(),
        UpdateLockProbe::ActiveUpdateHeld
    );
    guard.unlock().unwrap();
    std::fs::remove_file(state.join(UPDATE_LOCK_FILE)).unwrap();
    assert_eq!(probe_update_lock(state).unwrap(), UpdateLockProbe::Clear);
    assert!(!state.join(UPDATE_LOCK_FILE).exists(), "never re-created");
}

#[test]
fn local_ipc_token_defaults_to_the_state_dir_session_token() {
    let state = Path::new("/s");
    let pipe = BackendMode::NamedPipe {
        name: r"\\.\pipe\akortd-S-1".into(),
    };
    assert_eq!(
        resolve_token_file(&pipe, None, state),
        Some(state.join("session.token"))
    );
    assert_eq!(
        resolve_token_file(&BackendMode::local_unix(state), None, state),
        Some(state.join("session.token"))
    );
    assert_eq!(
        resolve_token_file(&pipe, Some(Path::new("/t")), state),
        Some(PathBuf::from("/t"))
    );
    assert_eq!(resolve_token_file(&BackendMode::Shadow, None, state), None);
}

#[test]
fn remote_and_shadow_backends_bypass_supervision() {
    for mode in [
        BackendMode::Shadow,
        BackendMode::Grpc {
            endpoint: "grpc://127.0.0.1:1".into(),
        },
        BackendMode::parse("grpcs://studio.tailnet:7443").unwrap(),
        BackendMode::parse("coord+wss://relay.example.org/v3/tunnel").unwrap(),
    ] {
        let dir = TempDir::new("bypass");
        let args = DaemonArgs::plain(dir.path(), false);
        let fence = QuitFence::new(dir.path(), &mode, std::time::SystemTime::now(), None);
        assert!(supervise(&mode, None, None, args, &fence).is_none());
    }
}

#[test]
fn akortd_is_found_next_to_the_desktop_then_env_then_path() {
    let dir = TempDir::new("locate");
    let install = dir.path().join("akort-desktop");
    assert_eq!(
        locate_akortd(Some(&install), Some("/custom/akortd".into())),
        PathBuf::from("/custom/akortd")
    );
    assert_eq!(
        locate_akortd(Some(&install), None),
        PathBuf::from(DAEMON_BINARY_NAME)
    );
    assert_eq!(
        locate_akortd(None, Some("".into())),
        PathBuf::from(DAEMON_BINARY_NAME)
    );
    std::fs::write(dir.path().join(DAEMON_BINARY_NAME), b"").unwrap();
    assert_eq!(
        locate_akortd(Some(&install), Some("/custom/akortd".into())),
        dir.path().join(DAEMON_BINARY_NAME)
    );
}

fn applying(version: &str) -> v1::UpdateStatus {
    v1::UpdateStatus {
        phase: Some(v1::UpdatePhase::Applying as i32),
        pending_target: Some(v1::UpdateApplyTarget::DesktopOnly as i32),
        active_update_id: Some("upd-1".into()),
        staged: Some(v1::UpdateCandidate {
            version: version.into(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[test]
fn installed_version_recovery_settles_through_update_status() {
    let dir = TempDir::new("watch-recover");
    let updates = dir.path().join(handoff::UPDATES_DIR);
    std::fs::create_dir_all(&updates).unwrap();
    std::fs::write(updates.join(handoff::HANDOFF_FILE), b"{}").unwrap();
    let mut fake = Fake::new(|_| {}, |_| {});
    fake.fence = unsettled_fence(dir.path());
    fake.world().statuses = vec![
        applying(handoff::CURRENT_DESKTOP_VERSION),
        v1::UpdateStatus::default(),
    ];
    let mut sup = fake.supervisor(false);
    fake.fence.owner().answered(false);
    let install = dir.path().join("akort-desktop");
    assert!(!block_on(sup.handoff_tick(dir.path(), &install)));
    assert_eq!(fake.world().status_calls, 0, "not known to be ours");
    assert!(updates.join(handoff::HANDOFF_FILE).exists());
    let own = dir.path().display().to_string();
    fake.fence.owner().reported(&own);
    let swapped = block_on(sup.handoff_tick(dir.path(), &dir.path().join("akort-desktop")));
    assert!(!swapped);
    assert_eq!(fake.world().status_calls, 2, "status read, then settle");
    assert!(!updates.join(handoff::HANDOFF_FILE).exists());
    let consumed = std::fs::read(updates.join(handoff::CONSUMED_FILE)).unwrap();
    assert_eq!(
        handoff::json::parse_string_list(&consumed).unwrap(),
        vec!["upd-1"]
    );
}

#[test]
fn idle_status_never_touches_the_state_dir() {
    let dir = TempDir::new("watch-idle");
    let fake = Fake::new(|_| {}, |_| {});
    fake.fence.owner().answered(true);
    let mut sup = fake.supervisor(false);
    assert!(!block_on(
        sup.handoff_tick(dir.path(), &dir.path().join("akort-desktop"))
    ));
    assert_eq!(fake.world().status_calls, 1);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn serving_host_comes_from_the_cursor_not_a_local_peer_row() {
    let row = |id: &str, active_roots| v1::Environment {
        r#ref: Some(v1::Ref {
            id: id.to_owned(),
            ..Default::default()
        }),
        active_roots,
        ..Default::default()
    };
    let stamped = v1::ListEnvironmentsResponse {
        rows: vec![row("env-local", 3), row("env-custom-host", 0)],
        page: None,
        at: Some(v1::Cursor {
            environment_id: "env-custom-host".to_owned(),
            ..Default::default()
        }),
    };
    assert_eq!(
        serving_environment_id(&stamped).as_deref(),
        Some("env-custom-host")
    );
    let empty_stamp = v1::ListEnvironmentsResponse {
        rows: vec![row("env-local", 3)],
        page: None,
        at: Some(v1::Cursor::default()),
    };
    assert_eq!(serving_environment_id(&empty_stamp), None);
    let rows_only = v1::ListEnvironmentsResponse {
        rows: vec![row("env-idle", 0), row("env-busy", 2)],
        page: None,
        at: None,
    };
    assert_eq!(serving_environment_id(&rows_only), None);
}
