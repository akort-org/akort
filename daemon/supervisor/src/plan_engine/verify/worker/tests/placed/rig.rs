//! A daemon with [`Resources`] over folders instead of memory groups, and a `systemd-run` that only makes the folder.

use std::collections::HashMap;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, Ordering};

use akort_daemon_containment::resources::probe::Tools;
use akort_daemon_containment::resources::slices::{Names, SliceFs, SliceUsage};
use akort_daemon_containment::resources::{Resources, Support, Unavailable};
use akort_daemon_runtime::resources::DaemonResourceHost;

use super::*;

pub(super) const PROJECT: &str = "project-verify";

type Limits = (Option<u64>, Option<u64>);

/// What recovery had already done to the attempt when one of its scopes was ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Ended {
    pub(super) unit: String,
    pub(super) snapshot_exists: bool,
    pub(super) events: Vec<&'static str>,
}

/// One folder per scope below `scopes`; the pids in `pids` stand for the processes in them.
pub(super) struct Folders {
    root: PathBuf,
    attempt: Mutex<String>,
    limits: Mutex<HashMap<String, Limits>>,
    pub(super) stuck: AtomicBool,
    pub(super) ended: Mutex<Vec<Ended>>,
}

impl Folders {
    pub(super) fn scopes(&self) -> Vec<PathBuf> {
        dir_entries(&self.root.join("scopes"))
    }

    pub(super) fn add(&self, unit: &str) {
        fs::create_dir_all(self.root.join("scopes").join(unit)).expect("scope folder");
    }
}

impl SliceFs for Folders {
    fn read(&self, slice: &str) -> io::Result<Option<SliceUsage>> {
        let limits = self.limits.lock().expect("limits");
        Ok(limits.get(slice).map(|(max, high)| SliceUsage {
            max: *max,
            high: *high,
            ..SliceUsage::default()
        }))
    }

    fn set(&self, slice: &str, max: Option<u64>, high: Option<u64>) -> io::Result<()> {
        let mut limits = self.limits.lock().expect("limits");
        limits.insert(slice.to_owned(), (max, high));
        Ok(())
    }

    fn populated(&self, _slice: &str) -> io::Result<bool> {
        Ok(!self.scopes().is_empty())
    }

    fn scopes_with_prefix(&self, prefix: &str) -> io::Result<Vec<PathBuf>> {
        let mut found = self.scopes();
        found.retain(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(prefix))
        });
        Ok(found)
    }

    fn end_scope(&self, unit: &str, _limit: Duration) -> io::Result<bool> {
        let attempt = self.attempt.lock().expect("attempt").clone();
        self.ended.lock().expect("ended").push(Ended {
            unit: unit.to_owned(),
            snapshot_exists: self.root.join("verify/wt").join(&attempt).exists(),
            events: recovery_events(&attempt),
        });
        if self.stuck.load(Ordering::Acquire) {
            return Ok(false);
        }
        let pids = self.root.join("pids");
        for pid in fs::read_to_string(&pids).unwrap_or_default().lines() {
            let _ = Command::new("kill").args(["-9", pid]).status()?;
        }
        let _ = fs::remove_file(&pids);
        fs::remove_dir_all(self.root.join("scopes").join(unit))?;
        Ok(true)
    }
}

pub(super) fn recovery_events(attempt: &str) -> Vec<&'static str> {
    let events = RECOVERY_EVENTS.lock().expect("events");
    let of_attempt = events.iter().filter(|(id, _)| id == attempt);
    of_attempt.map(|(_, event)| *event).collect()
}

/// Makes the scope's folder, skips the real group script and runs the gate; fails like the real one while `broken` exists.
fn fake_systemd_run(root: &Path) -> PathBuf {
    let path = root.join("systemd-run");
    let root = root.display();
    let script = format!(
        r#"#!/bin/sh
if [ -e "{root}/broken" ]; then echo "Failed to connect to bus" >&2; exit 1; fi
while [ "$1" != "--" ]; do
  case "$1" in --unit=*) mkdir -p "{root}/scopes/${{1#--unit=}}";; esac
  shift
done
shift 5
exec "$@"
"#
    );
    fs::write(&path, script).expect("script");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod");
    path
}

pub(super) struct Rig {
    pub(super) root: TempDir,
    pub(super) daemon: Arc<AkortDaemon>,
    pub(super) config: VerifyConfig,
    pub(super) names: Names,
    pub(super) folders: Arc<Folders>,
    pub(super) base: String,
    pub(super) head: String,
}

impl Rig {
    pub(super) async fn supported(label: &str) -> Self {
        Self::open(label, true, 0).await
    }

    pub(super) async fn unsupported(label: &str, limit_mib: u32) -> Self {
        Self::open(label, false, limit_mib).await
    }

    async fn open(label: &str, supported: bool, limit_mib: u32) -> Self {
        let root = TempDir::new(label);
        let (repo, base, head) = rename_repo(&root.0);
        let names = Names::new(&root.0);
        let folders = Arc::new(Folders {
            root: root.0.clone(),
            attempt: Mutex::default(),
            limits: Mutex::default(),
            stuck: AtomicBool::new(false),
            ended: Mutex::default(),
        });
        let tool = |name: &str| PathBuf::from("/bin").join(name);
        let support = Support {
            tools: Arc::new(Tools {
                systemd_run: fake_systemd_run(&root.0),
                systemctl: tool("false"),
                sh: tool("sh"),
                sed: tool("sed"),
                grep: tool("grep"),
                mkdir: tool("mkdir"),
                cat: tool("cat"),
                sleep: tool("sleep"),
                runtime_dir: root.0.clone(),
            }),
            names: names.clone(),
            slices: folders.clone(),
            pool_bytes: 16 << 30,
        };
        let resources = Resources::with(if supported {
            Ok(support)
        } else {
            Err(Unavailable {
                step: "platform",
                detail: "a test without memory groups".to_owned(),
            })
        });
        let daemon_config =
            DaemonConfig::new(root.0.join("state")).with_resources(resources.clone());
        let daemon = verify_daemon_with(daemon_config, &repo, None).await;
        daemon
            .host(move |tx| {
                tx.put(v1::Project {
                    r#ref: Some(tx.make_ref("projects", PROJECT, 1)),
                    settings: Some(v1::ProjectSettings {
                        memory_max_mib: limit_mib,
                        ..Default::default()
                    }),
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .expect("host")
            .expect("project");
        let host = DaemonResourceHost::for_daemon(&daemon);
        within(resources.start(host)).await.expect("keeper");
        Self {
            config: config(&root.0),
            root,
            daemon,
            names,
            folders,
            base,
            head,
        }
    }

    /// Requests a verification and claims it as the worker does, with `scripts` as the lane's commands.
    pub(super) async fn claim(&self, scripts: &[&str]) -> Claim {
        let attempt = verify(&self.daemon, &self.base, &self.head).await;
        self.folders
            .attempt
            .lock()
            .expect("attempt")
            .clone_from(&attempt);
        let claimed = self.daemon.host(claim_next).await.expect("host");
        let mut claim = claimed.expect("claim").expect("pending");
        assert_eq!(claim.spec.attempt_id, attempt);
        claim.spec.commands = scripts.iter().map(|script| shell(script)).collect();
        claim
    }

    /// Runs the claim as `run_one` does, without settling it.
    pub(super) async fn run(&self, claim: &Claim) -> Result<AttemptOutcome, Status> {
        let flight = Arc::new(FlightGuard(claim.spec.attempt_id.clone()));
        within(run_claim(&self.daemon, &self.config, claim, true, flight)).await
    }

    pub(super) async fn recover(&self) {
        let swept = within(sweep_orphans(&self.daemon, &self.config, self.daemon.now())).await;
        swept.expect("sweep");
    }

    pub(super) fn snapshot(&self, claim: &Claim) -> PathBuf {
        self.root.0.join("verify/wt").join(&claim.spec.attempt_id)
    }

    pub(super) fn path(&self, name: &str) -> PathBuf {
        self.root.0.join(name)
    }

    pub(super) async fn sql(&self, statement: String) {
        let ran = self
            .daemon
            .host(move |tx| tx.sql.execute_batch(&statement).map_err(sql_error));
        ran.await.expect("host").expect("statement");
    }

    pub(super) async fn open_rows(&self) -> i64 {
        crate::internal::store(&self.daemon)
            .read_sql(|sql| {
                Ok(sql.query_row(
                    "SELECT count(*) FROM resource_scopes WHERE attempt_id IS NOT NULL AND ended_at IS NULL",
                    [],
                    |row| row.get(0),
                )?)
            })
            .await
            .expect("count")
    }
}

pub(super) async fn within<T>(work: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(60), work)
        .await
        .expect("finished in time")
}
