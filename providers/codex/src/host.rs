use super::bindings::BindingRecord;
use super::*;
#[cfg(unix)]
use std::os::fd::AsFd;

/// The host process identity, kept in the daemon-private instance dir so any daemon can stop it verifiably.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct HostRecord {
    /// The control socket this host listens on; a URI naming another socket never matches this record.
    pub(super) socket: PathBuf,
    pub(super) pid: u32,
    pub(super) start_identity: String,
    pub(super) account_key: String,
    pub(super) codex_home: PathBuf,
    /// The one agent this host was started for.
    pub(super) agent_id: String,
    pub(super) contained: bool,
    pub(super) worktree: PathBuf,
    /// The names of `KEPT_OFF` when it was started; none in an older record.
    #[serde(default)]
    pub(super) kept_off: Vec<String>,
    /// Read before the process started.
    #[cfg(unix)]
    pub(super) launch: akort_providers::launch_record::LaunchRecord,
}

impl HostRecord {
    pub(super) fn slot(&self) -> String {
        host_slot(&self.account_key, &self.agent_id)
    }
}

/// Writes `name` in the verified private `dir` via an exclusive no-follow temp file, rename and directory sync.
pub(super) fn write_durably(dir: &Path, name: &str, bytes: &[u8]) -> Result<(), PoolError> {
    akort_daemon_kernel::ipc::write_private_file(dir, name, bytes)
        .map(drop)
        .map_err(|error| PoolError::Launch(format!("codex: writing {name}: {error}")))
}

/// A live connection to one `codex app-server` instance and the daemon-private directory that records its bindings.
pub struct CodexHost {
    pub(super) dirs: HostDirs,
    pub(super) conn: Arc<Conn>,
    /// Runs inside bubblewrap, so codex's own sandbox would nest a user namespace the outer one forbids.
    pub(super) contained: bool,
    /// The only tree a contained host can see; threads must stay inside it.
    pub(super) worktree: Option<PathBuf>,
}

impl CodexHost {
    /// A connection used only to prove or write a teardown; it never opens threads.
    pub(super) fn teardown(dirs: HostDirs, conn: Arc<Conn>) -> Self {
        Self {
            dirs,
            conn,
            contained: false,
            worktree: None,
        }
    }

    /// Refuses a thread whose cwd the host's sandbox does not bind.
    pub(super) fn check_cwd(&self, cwd: &Path) -> Result<(), PoolError> {
        let Some(worktree) = &self.worktree else {
            return Ok(());
        };
        let inside = std::fs::canonicalize(cwd).is_ok_and(|cwd| cwd.starts_with(worktree));
        match inside {
            true => Ok(()),
            false => Err(PoolError::LaunchRefused(format!(
                "codex: cwd {} is outside the agent host's worktree {}",
                cwd.display(),
                worktree.display()
            ))),
        }
    }

    pub(super) fn bindings(&self) -> Bindings<'_> {
        Bindings(&self.dirs.meta)
    }

    pub(super) async fn lookup_binding(
        &self,
        binding: &SessionBinding,
    ) -> Result<HostLookup, PoolError> {
        let rpc = |error: RpcError| error.into_pool("lookup");
        let token = &binding.session_bind_token;
        let Some(record) = self
            .bindings()
            .read(token)?
            .filter(|record| !record.unbound)
        else {
            return Ok(HostLookup::Unknown);
        };
        let recorded = record.binding();
        // An unbind may land while a request below waits for its answer.
        let held = |external_session_id| {
            let current = self.bindings().read(token)?;
            Ok(
                match current.is_some_and(|now| now.is_open_for(&recorded)) {
                    true => HostLookup::Held(HostBinding {
                        binding: recorded.clone(),
                        external_session_id,
                    }),
                    false => HostLookup::Unknown,
                },
            )
        };
        let loaded = self.loaded_threads().await.map_err(rpc)?;
        if let Some(thread_id) = &record.thread_id {
            return held(loaded.contains(thread_id).then(|| thread_id.clone()));
        }
        let confirmed: BTreeSet<String> = self
            .bindings()
            .all()?
            .into_iter()
            .filter_map(|record| record.thread_id)
            .collect();
        let tag = bind_tag(token);
        let mut found = None;
        for thread_id in loaded.iter().filter(|id| !confirmed.contains(*id)) {
            let read = self
                .conn
                .request("thread/read", json!({ "threadId": thread_id }))
                .await
                .map_err(rpc)?;
            if str_at(&read, "/thread/threadSource") == Some(tag.as_str()) {
                found = Some(thread_id.clone());
                break;
            }
        }
        if let Some(thread_id) = &found {
            self.bindings().update(&recorded, |record| {
                record.thread_id.get_or_insert_with(|| thread_id.clone());
            })?;
        }
        held(found)
    }

    async fn loaded_threads(&self) -> Result<BTreeSet<String>, RpcError> {
        let mut loaded = BTreeSet::new();
        let mut cursor = Value::Null;
        loop {
            let page = self
                .conn
                .request("thread/loaded/list", json!({ "cursor": cursor }))
                .await?;
            let ids = page
                .get("data")
                .and_then(Value::as_array)
                .and_then(|data| data.iter().map(Value::as_str).collect::<Option<Vec<_>>>())
                .ok_or_else(|| RpcError::Lost("malformed thread/loaded/list reply".into()))?;
            loaded.extend(ids.into_iter().map(str::to_owned));
            match page.get("nextCursor").filter(|next| !next.is_null()) {
                Some(next) => cursor = next.clone(),
                None => return Ok(loaded),
            }
        }
    }
}

/// Durably unbinds `binding` once the host on `host.conn` proves it holds `external_session_id`, then closes that
/// teardown-only connection; the host is never published into a supervisor.
pub(super) async fn unbind_over_teardown_conn(
    host: CodexHost,
    binding: &SessionBinding,
    external_session_id: &str,
) -> Result<TerminateOutcome, PoolError> {
    let unproven = |detail: &str| {
        PoolError::BindingMismatch(format!(
            "codex: no host proof that binding {} is gone: {detail}",
            binding.session_bind_token
        ))
    };
    let outcome = match host.lookup_binding(binding).await {
        Ok(HostLookup::Held(held))
            if held.binding == *binding
                && held.external_session_id.as_deref() == Some(external_session_id) =>
        {
            host.bindings()
                .unbind(binding, Some(external_session_id))
                .map(|()| TerminateOutcome::Unbound)
        }
        Ok(_) => Err(unproven("the host does not hold it")),
        Err(error) => Err(error),
    };
    host.conn.close("codex teardown-only connection");
    outcome
}

/// A folder of daemon-private records, held open so nothing in it is reached through a link.
pub(super) struct RecordDir {
    path: PathBuf,
    #[cfg(unix)]
    fd: std::os::fd::OwnedFd,
}

impl RecordDir {
    pub(super) fn bindings(meta: &Path) -> Result<Self, PoolError> {
        Self::open(meta, &[BINDINGS_DIR])?.ok_or_else(|| {
            PoolError::Unverified(format!(
                "codex: binding records missing in {}",
                meta.display()
            ))
        })
    }

    pub(super) fn binding(&self, name: &str) -> Result<Option<BindingRecord>, PoolError> {
        self.read(name)?
            .map(|bytes| serde_json::from_slice(&bytes).map_err(|error| self.failed(name, &error)))
            .transpose()
    }

    fn failed(&self, name: &str, error: &dyn std::fmt::Display) -> PoolError {
        PoolError::Launch(format!("codex: {name} in {}: {error}", self.path.display()))
    }
}

#[cfg(unix)]
impl RecordDir {
    /// `None` when a folder on the way is missing.
    pub(super) fn open(meta: &Path, below: &[&str]) -> Result<Option<Self>, PoolError> {
        let opened = akort_providers::private_dir::open_pinned_private_dir(meta, below, false)
            .map_err(|error| {
                PoolError::Launch(format!("codex: records in {}: {error}", meta.display()))
            })?;
        Ok(opened.map(|fd| Self {
            path: below
                .iter()
                .fold(meta.to_path_buf(), |path, part| path.join(part)),
            fd,
        }))
    }

    /// Unbounded, as its writer is: akortd must be able to read back all it wrote.
    pub(super) fn read(&self, name: &str) -> Result<Option<Vec<u8>>, PoolError> {
        akort_providers::private_dir::read_private_file_at(self.fd.as_fd(), name, u64::MAX)
            .map_err(|error| self.failed(name, &error))
    }

    pub(super) fn names(&self) -> Result<Vec<std::ffi::OsString>, PoolError> {
        akort_providers::private_dir::list_names_at(self.fd.as_fd())
            .map_err(|error| self.failed("records", &error))
    }

    pub(super) fn write(&self, name: &str, bytes: &[u8]) -> Result<(), PoolError> {
        akort_providers::private_dir::write_private_file_at(self.fd.as_fd(), name, bytes)
            .map_err(|error| self.failed(name, &error))
    }
}

#[cfg(not(unix))]
const NO_RECORDS: PoolError = PoolError::Unsupported("codex hosts need unix sockets");

#[cfg(not(unix))]
impl RecordDir {
    pub(super) fn open(meta: &Path, _below: &[&str]) -> Result<Option<Self>, PoolError> {
        transport::supported()?;
        Ok(Some(Self {
            path: meta.to_path_buf(),
        }))
    }

    pub(super) fn read(&self, _name: &str) -> Result<Option<Vec<u8>>, PoolError> {
        Err(NO_RECORDS)
    }

    pub(super) fn names(&self) -> Result<Vec<std::ffi::OsString>, PoolError> {
        Err(NO_RECORDS)
    }

    pub(super) fn write(&self, _name: &str, _bytes: &[u8]) -> Result<(), PoolError> {
        Err(NO_RECORDS)
    }
}

/// An account's verified `CODEX_HOME`, pinned so one host never serves two homes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PinnedHome {
    /// Validated in `prepare` or left by an exited host; only `start` reuses it, `prepare` re-resolves it.
    Prepared(PathBuf),
    /// Backed by a running host process; demoted to `Prepared` once that process provably exited or was stopped.
    Live {
        home: PathBuf,
        pid: u32,
        start_identity: String,
    },
}
