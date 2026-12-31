//! Project memory limits around the daemon's life: the boot probe, the keeper's start, and an operator stop.

use std::sync::Arc;

use akort_daemon_containment::resources::Resources;
use akort_daemon_kernel::ipc::ensure_private_dir;
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::resources::{DaemonResourceHost, spawn_wish_follower};
use tokio::task::JoinHandle;

use super::StartupError;
use super::args::Args;
use super::boot::open_failure;
use super::preflight::validate_startup_config;

/// Blocks for up to 5 s, so only for a thread outside the async runtime. The names of the memory groups come from the
/// real path of the state folder: a first start creates it here, after the checks that must pass before any state exists.
pub(super) fn probe(args: &Args) -> Result<Arc<Resources>, StartupError> {
    let delegated = args.cgroup_delegated.is_some();
    if cfg!(target_os = "linux") && !delegated {
        validate_startup_config(args)?;
        ensure_private_dir(&args.state_dir)
            .map_err(|error| open_failure(&args.state_dir, error))?;
    }
    Ok(Resources::probe(&args.state_dir, delegated))
}

/// Runs before anything can launch or recover, since both need a permit or end memory groups. A failure does not stop
/// the boot: the keeper refuses what it cannot place. The returned follower ends with the daemon's shutdown signal.
pub(super) async fn start(daemon: &Arc<AkortDaemon>, resources: &Arc<Resources>) -> JoinHandle<()> {
    let host = DaemonResourceHost::for_daemon(daemon);
    if let Err(error) = resources.start(host).await {
        tracing::error!(
            code = "resource_keeper_start_failed",
            %error,
            "the memory limit keeper did not start cleanly; launches it cannot place are refused"
        );
    }
    spawn_wish_follower(daemon, resources.clone())
}

#[cfg(unix)]
pub(super) use stop::ScopesAtStop;

#[cfg(unix)]
mod stop {
    use std::collections::BTreeSet;
    use std::io;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use akort_daemon_containment::resources::Resources;
    use akort_daemon_containment::resources::slices::SliceFs;

    /// As long as a shim gives its program after SIGTERM; its answer may have timed out before that.
    const GRACE: Duration = Duration::from_secs(5);
    const END_LIMIT: Duration = Duration::from_secs(5);
    const LOOK_AGAIN: Duration = Duration::from_millis(50);

    struct Scopes {
        slices: Arc<dyn SliceFs>,
        prefix: String,
        units: BTreeSet<String>,
    }

    /// The scopes of this akortd, noted while it still holds the state folder: a successor's are never among them.
    pub(in super::super) struct ScopesAtStop(Option<Scopes>);

    impl ScopesAtStop {
        /// Without memory groups there is nothing to note.
        pub(in super::super) async fn note(resources: &Resources) -> Self {
            let Ok(support) = resources.support() else {
                return Self(None);
            };
            let (slices, prefix) = (support.slices.clone(), support.names.prefix());
            let noted = tokio::task::spawn_blocking(move || {
                let units = units(&*slices, &prefix)?;
                Ok::<_, io::Error>(Scopes {
                    slices,
                    prefix,
                    units,
                })
            });
            match noted
                .await
                .unwrap_or_else(|error| Err(io::Error::other(error)))
            {
                Ok(scopes) => Self(Some(scopes)),
                Err(error) => {
                    tracing::error!(code = "scopes_at_stop_unreadable", %error, "memory groups cannot be listed; what a shim leaves behind goes on after this stop");
                    Self(None)
                }
            }
        }

        /// After the shims were told to stop: gives the noted scopes [`GRACE`] to empty and kills what is left.
        pub(in super::super) async fn end(self) {
            self.end_after(GRACE).await;
        }

        pub(in super::super) async fn end_after(self, grace: Duration) {
            let Some(scopes) = self.0 else {
                return;
            };
            let ended = tokio::task::spawn_blocking(move || scopes.end_after(grace));
            match ended
                .await
                .unwrap_or_else(|error| Err(io::Error::other(error)))
            {
                Ok(killed) if killed.is_empty() => {}
                Ok(killed) => tracing::warn!(
                    code = "scopes_killed_at_stop",
                    ?killed,
                    "agents left processes behind at this stop; their memory groups were ended"
                ),
                Err(error) => tracing::error!(
                    code = "scopes_left_at_stop",
                    %error,
                    "a memory group is still there after this stop; the next start looks at it again"
                ),
            }
        }
    }

    impl Scopes {
        fn left(&self) -> io::Result<BTreeSet<String>> {
            let now = units(&*self.slices, &self.prefix)?;
            Ok(now.intersection(&self.units).cloned().collect())
        }

        /// Every scope gets its kill, also after one that does not end.
        fn end_after(self, grace: Duration) -> io::Result<BTreeSet<String>> {
            let kill_at = Instant::now() + grace;
            let mut left = self.left()?;
            while !left.is_empty() && Instant::now() < kill_at {
                std::thread::sleep(LOOK_AGAIN);
                left = self.left()?;
            }
            let deadline = Instant::now() + END_LIMIT;
            let mut stuck = Vec::new();
            for unit in &left {
                let limit = deadline.saturating_duration_since(Instant::now());
                match self.slices.end_scope(unit, limit) {
                    Ok(true) => {}
                    Ok(false) => stuck.push(format!("{unit} is still running")),
                    Err(error) => stuck.push(format!("{unit}: {error}")),
                }
            }
            match stuck.is_empty() {
                true => Ok(left),
                false => Err(io::Error::other(stuck.join("; "))),
            }
        }
    }

    fn units(slices: &dyn SliceFs, prefix: &str) -> io::Result<BTreeSet<String>> {
        let folders = slices.scopes_with_prefix(prefix)?;
        let names = folders.iter().filter_map(|folder| folder.file_name());
        Ok(names
            .map(|name| name.to_string_lossy().into_owned())
            .collect())
    }
}
