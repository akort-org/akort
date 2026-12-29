//! Mesh tests that need the command layer: a full daemon, its router or its commands.

use std::ops::Deref;
use std::sync::Arc;

use parking_lot::Mutex;

use crate::daemon::{AkortDaemon, DaemonConfig};
use crate::mesh::test_host::{CoreConfig, TestHost};

#[cfg(target_os = "linux")]
mod dispatch;
mod forward;
mod host_keys;
mod pairing;
#[cfg(target_os = "linux")]
mod peer_lane;
mod peer_router;
mod push;
mod read_auth;
mod relay;
mod remote_command;
mod transport;

fn daemon_config(config: CoreConfig) -> DaemonConfig {
    let mut daemon = DaemonConfig::new(config.state_dir)
        .with_clock(config.clock)
        .with_mesh_clock(config.mesh_clock)
        .with_credentials(config.credentials);
    daemon.environment_id = config.environment_id;
    daemon.environment_name = config.environment_name;
    daemon.mesh_work_root = config.mesh_work_root;
    daemon
}

/// Runs shared mesh fixtures on the cores of full daemons.
struct DaemonHost {
    host: TestHost,
    opened: Arc<Mutex<Option<Arc<AkortDaemon>>>>,
}

impl DaemonHost {
    fn new() -> Self {
        let opened = Arc::new(Mutex::new(None));
        let slot = opened.clone();
        let host = TestHost::new(
            move |config| {
                let daemon = AkortDaemon::open(daemon_config(config)).expect("open daemon");
                let core = daemon.core().clone();
                *slot.lock() = Some(daemon);
                core
            },
            crate::SHIM_ENTRY,
        );
        Self { host, opened }
    }

    /// `fixture` with the daemon it opened last.
    fn attach<F>(&self, fixture: F) -> OnDaemon<F> {
        let daemon = self
            .opened
            .lock()
            .take()
            .expect("the fixture opened a daemon");
        OnDaemon {
            daemon,
            fixture,
            opened: self.opened.clone(),
        }
    }
}

/// A mesh fixture whose `daemon` is the whole daemon instead of its core.
struct OnDaemon<F> {
    daemon: Arc<AkortDaemon>,
    fixture: F,
    opened: Arc<Mutex<Option<Arc<AkortDaemon>>>>,
}

impl<F> OnDaemon<F> {
    /// `reopen` closes the fixture's daemon and opens the next one on the same state.
    fn reopen_by(self, reopen: impl FnOnce(F) -> F) -> Self {
        let Self {
            daemon,
            fixture,
            opened,
        } = self;
        drop(daemon);
        let fixture = reopen(fixture);
        let daemon = opened.lock().take().expect("the fixture reopened a daemon");
        Self {
            daemon,
            fixture,
            opened,
        }
    }
}

impl<F> Deref for OnDaemon<F> {
    type Target = F;

    fn deref(&self) -> &F {
        &self.fixture
    }
}

#[test]
fn the_mesh_of_this_test_binary_defaults_to_the_memory_vault() {
    let state_dir = std::path::Path::new("/state");
    assert_eq!(
        crate::mesh::credentials::test_support::default_vault_mode(state_dir),
        "memory"
    );
}
