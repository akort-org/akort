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
}

impl HostRecord {
    pub(super) fn slot(&self) -> String {
        host_slot(&self.account_key, &self.agent_id)
    }
}

/// A binding as recorded in the host's instance directory; `thread_id` is set once the session RPC returned.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct BindingRecord {
    pub(super) resume_attempt_id: String,
    pub(super) session_gen: i64,
    pub(super) session_bind_token: String,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(super) control_channel_uri: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(super) thread_id: Option<String>,
    /// Kept after an exact unbind as durable proof the binding was dropped.
    pub(super) unbound: bool,
}

impl BindingRecord {
    pub(super) fn binding(&self) -> SessionBinding {
        SessionBinding {
            resume_attempt_id: self.resume_attempt_id.clone(),
            session_gen: self.session_gen,
            session_bind_token: self.session_bind_token.clone(),
            control_channel_uri: self.control_channel_uri.clone(),
        }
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

    pub(super) fn read_record(
        &self,
        session_bind_token: &str,
    ) -> Result<Option<BindingRecord>, PoolError> {
        read_record(&self.dirs.meta, session_bind_token)
    }

    pub(super) fn write_record(&self, record: &BindingRecord) -> Result<(), PoolError> {
        let bytes = serde_json::to_vec(record)
            .map_err(|error| PoolError::Launch(format!("codex: binding record: {error}")))?;
        // Never recreates a lost folder, which would lack the other bindings.
        RecordDir::bindings(&self.dirs.meta)?
            .write(&binding_file(&record.session_bind_token), &bytes)
    }

    /// Every binding record. `start` makes the folder before the host runs, so a missing one is lost, not empty.
    fn records(&self) -> Result<Vec<BindingRecord>, PoolError> {
        let dir = RecordDir::bindings(&self.dirs.meta)?;
        let mut records = Vec::new();
        for name in dir.names()? {
            // A staged write that was never published bound nothing.
            if name.as_encoded_bytes().starts_with(b".") {
                continue;
            }
            let record = match name.to_str() {
                Some(name) => dir
                    .binding(name)?
                    .filter(|record| name == binding_file(&record.session_bind_token)),
                None => None,
            };
            records.push(record.ok_or_else(|| {
                PoolError::Unverified(format!(
                    "codex: {name:?} in {} is not the record of its binding",
                    self.dirs.meta.display()
                ))
            })?);
        }
        Ok(records)
    }

    pub(super) fn open_bindings(&self) -> Result<Vec<SessionBinding>, PoolError> {
        Ok(self
            .records()?
            .iter()
            .filter(|record| !record.unbound)
            .map(BindingRecord::binding)
            .collect())
    }

    pub(super) async fn lookup_binding(
        &self,
        binding: &SessionBinding,
    ) -> Result<HostLookup, PoolError> {
        let rpc = |error: RpcError| error.into_pool("lookup");
        let token = &binding.session_bind_token;
        let Some(mut record) = self.read_record(token)?.filter(|record| !record.unbound) else {
            return Ok(HostLookup::Unknown);
        };
        let loaded = self.loaded_threads().await.map_err(rpc)?;
        if let Some(thread_id) = &record.thread_id {
            return Ok(HostLookup::Held(HostBinding {
                binding: record.binding(),
                external_session_id: loaded.contains(thread_id).then(|| thread_id.clone()),
            }));
        }
        let confirmed: BTreeSet<String> = self
            .records()?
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
            record.thread_id = Some(thread_id.clone());
            self.write_record(&record)?;
        }
        Ok(HostLookup::Held(HostBinding {
            binding: record.binding(),
            external_session_id: found,
        }))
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
            match host.read_record(&binding.session_bind_token) {
                Ok(Some(current))
                    if current.binding() == *binding
                        && !current.unbound
                        && current
                            .thread_id
                            .as_deref()
                            .is_none_or(|thread_id| thread_id == external_session_id) =>
                {
                    host.write_record(&BindingRecord {
                        thread_id: Some(external_session_id.to_owned()),
                        unbound: true,
                        ..current
                    })
                    .map(|()| TerminateOutcome::Unbound)
                }
                Ok(_) => Err(unproven("the binding record changed during teardown")),
                Err(error) => Err(error),
            }
        }
        Ok(_) => Err(unproven("the host does not hold it")),
        Err(error) => Err(error),
    };
    host.conn.close("codex teardown-only connection");
    outcome
}

/// The record of one binding of the host at `meta`; a missing folder proves nothing about it.
pub(super) fn read_record(
    meta: &Path,
    session_bind_token: &str,
) -> Result<Option<BindingRecord>, PoolError> {
    let Some(dir) = RecordDir::open(meta, &[BINDINGS_DIR])? else {
        tracing::warn!(
            code = "codex_binding_records_missing",
            dir = %meta.display(),
            "a codex host has no binding records; its bindings are unknown"
        );
        return Ok(None);
    };
    dir.binding(&binding_file(session_bind_token))
}

/// Bounds what a swapped-in file can make akortd hold; a record is under 1 KiB.
#[cfg(unix)]
const MAX_RECORD_BYTES: u64 = 1024 * 1024;

/// A folder of daemon-private records, held open so nothing in it is reached through a link.
pub(super) struct RecordDir {
    path: PathBuf,
    #[cfg(unix)]
    fd: std::os::fd::OwnedFd,
}

impl RecordDir {
    fn bindings(meta: &Path) -> Result<Self, PoolError> {
        Self::open(meta, &[BINDINGS_DIR])?.ok_or_else(|| {
            PoolError::Unverified(format!(
                "codex: binding records missing in {}",
                meta.display()
            ))
        })
    }

    fn binding(&self, name: &str) -> Result<Option<BindingRecord>, PoolError> {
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

    pub(super) fn read(&self, name: &str) -> Result<Option<Vec<u8>>, PoolError> {
        akort_providers::private_dir::read_private_file_at(self.fd.as_fd(), name, MAX_RECORD_BYTES)
            .map_err(|error| self.failed(name, &error))
    }

    fn names(&self) -> Result<Vec<std::ffi::OsString>, PoolError> {
        akort_providers::private_dir::list_names_at(self.fd.as_fd())
            .map_err(|error| self.failed("records", &error))
    }

    fn write(&self, name: &str, bytes: &[u8]) -> Result<(), PoolError> {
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

    fn names(&self) -> Result<Vec<std::ffi::OsString>, PoolError> {
        Err(NO_RECORDS)
    }

    fn write(&self, _name: &str, _bytes: &[u8]) -> Result<(), PoolError> {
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
