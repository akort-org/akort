use super::*;

/// Owns the filesystem side of the pool (`$STATE_DIR/accounts`, the live homes it must never touch) and its CLIProxy reader.
pub struct AccountPool {
    pub(super) state_dir: PathBuf,
    accounts_root: PathBuf,
    owner_uid: u32,
    live_links: Vec<PathBuf>,
    live_homes: Vec<PathBuf>,
    pins: Mutex<HashMap<PathBuf, (u64, u64)>>,
    reader: Arc<dyn ProxyReader>,
}

impl AccountPool {
    pub fn new(
        state_dir: &Path,
        user_home: Option<&Path>,
        reader: Arc<dyn ProxyReader>,
    ) -> Result<Self, AccountError> {
        Self::open(state_dir, user_home, reader, true)
    }

    /// `new`, but with `create_root` false it neither creates nor tightens `$STATE_DIR/accounts` (F506 admission).
    #[doc(hidden)]
    pub fn open(
        state_dir: &Path,
        user_home: Option<&Path>,
        reader: Arc<dyn ProxyReader>,
        create_root: bool,
    ) -> Result<Self, AccountError> {
        let state = state_dir.canonicalize().map_err(io_error)?;
        let state_meta = std::fs::metadata(&state).map_err(io_error)?;
        #[cfg(unix)]
        let owner_uid = state_meta.uid();
        #[cfg(not(unix))]
        let owner_uid = {
            let _ = state_meta;
            0
        };
        let live_links = live_cli_homes(user_home.as_slice());
        let live_homes = live_links
            .iter()
            .map(|live| {
                live.canonicalize()
                    .ok()
                    .or_else(|| resolve_path_with_dangling(live))
                    .unwrap_or_else(|| live.clone())
            })
            .collect();
        let pool = Self {
            accounts_root: state.join("accounts"),
            state_dir: state,
            owner_uid,
            live_links,
            live_homes,
            pins: Mutex::default(),
            reader,
        };
        if create_root {
            pool.dir_chain(&[], true)?;
        }
        Ok(pool)
    }

    /// The canonical state dir every home is checked against.
    #[doc(hidden)]
    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// The uid that must own every level of a home.
    #[doc(hidden)]
    pub fn owner_uid(&self) -> u32 {
        self.owner_uid
    }

    pub fn local_home(&self, provider: &str, account_id: &str) -> PathBuf {
        self.accounts_root.join(provider).join(account_id)
    }

    /// Creates the isolated home an official CLI login writes into, never through a symlink.
    pub fn prepare_local_home(
        &self,
        provider: &str,
        account_id: &str,
    ) -> Result<PathBuf, AccountError> {
        self.create_local_home(provider, account_id)
            .map(|(home, _)| home)
    }

    /// `prepare_local_home`, also saying whether this call created the leaf so a failed insert can remove it again.
    #[doc(hidden)]
    pub fn create_local_home(
        &self,
        provider: &str,
        account_id: &str,
    ) -> Result<(PathBuf, bool), AccountError> {
        single_component("provider", provider)?;
        single_component("account_id", account_id)?;
        let home = self.local_home(provider, account_id);
        self.ensure_not_live(&home)?;
        let created = self.dir_chain(&[provider, account_id], true)?.created_leaf;
        let checked = self
            .contained_home(provider, account_id, &home)
            .map(|(home, _)| (home, created));
        if checked.is_err() && created {
            self.remove_created_home(provider, account_id);
        }
        checked
    }

    /// Removes the still empty home `create_local_home` just made for this account.
    #[doc(hidden)]
    pub fn remove_created_home(&self, provider: &str, account_id: &str) {
        if let Err(error) = single_component("provider", provider)
            .and_then(|()| single_component("account_id", account_id))
        {
            tracing::warn!(%error, "refused to remove an isolated home outside the accounts folder");
            return;
        }
        let home = self.local_home(provider, account_id);
        match std::fs::remove_dir(&home) {
            Ok(()) => {
                self.pins().remove(&home);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.pins().remove(&home);
            }
            Err(error) => {
                tracing::warn!(
                    home = %home.display(),
                    %error,
                    "failed to remove newly created isolated home during rollback"
                );
            }
        }
    }

    /// Removes the home of an unfinished sign-in with all it holds, once its chain still matches the pins.
    #[doc(hidden)]
    pub fn remove_unfinished_home(
        &self,
        provider: &str,
        account_id: &str,
    ) -> Result<(), AccountError> {
        single_component("provider", provider)?;
        single_component("account_id", account_id)?;
        self.dir_chain(&[provider, account_id], false)?;
        let home = self.local_home(provider, account_id);
        std::fs::remove_dir_all(&home).map_err(io_error)?;
        self.pins().remove(&home);
        Ok(())
    }

    /// F506: a Local home that does not exist yet is checked lexically and up to its existing parent, never created.
    #[doc(hidden)]
    pub fn check_new_local_home(&self, account: &NewAccount) -> Result<(), AccountError> {
        single_component("account_id", &account.account_id)?;
        single_component("provider", &account.provider)?;
        let home = self.local_home(&account.provider, &account.account_id);
        let raw = home.to_str().ok_or(AccountError::Invalid {
            field: "home_path",
            reason: "not UTF-8".into(),
        })?;
        validate_account_home(raw).map_err(|error| AccountError::Invalid {
            field: "home_path",
            reason: error.to_string(),
        })?;
        self.ensure_not_live(&home)?;
        let provider_dir = self.accounts_root.join(&account.provider);
        for (level, components) in [
            (&provider_dir, &[account.provider.as_str()][..]),
            (&self.accounts_root, &[][..]),
        ] {
            match std::fs::symlink_metadata(level) {
                Ok(_) => return self.dir_chain(components, false).map(drop),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(io_error(error)),
            }
        }
        Ok(())
    }

    /// Whether `account` names its own expected Local home and that home does not exist yet.
    #[doc(hidden)]
    pub fn wants_new_local_home(&self, account: &NewAccount) -> bool {
        matches!(&account.binding, Binding::Local { home_path }
            if *home_path == self.local_home(&account.provider, &account.account_id)
                && std::fs::symlink_metadata(home_path).is_err())
    }

    pub async fn register(
        &self,
        sql: &Connection,
        account: &NewAccount,
        now_ms: i64,
    ) -> Result<AccountSource, AccountError> {
        self.checked_binding(account)?;
        ensure_insertable(sql, account, true)?;
        let mut reads = self
            .read_proxies(sql, &account.provider, &account.provider_account_id, now_ms)
            .await?;
        if let Binding::Cliproxy {
            ref base_url,
            ref secret_ref,
        } = account.binding
        {
            let read = self.read_proxy(base_url, secret_ref, now_ms).await?;
            reads.0.insert(account.account_id.clone(), read);
        }
        atomic(sql, || {
            self.insert_checked(sql, account, true, &reads, now_ms)?;
            load(sql, &account.account_id)
        })
    }

    /// Inserts a new row with its F292 pin; an enabled one first passes every activation check.
    #[doc(hidden)]
    pub fn insert_checked(
        &self,
        sql: &Connection,
        account: &NewAccount,
        enabled: bool,
        reads: &ProxyReads,
        now_ms: i64,
    ) -> Result<(), AccountError> {
        self.insert_checked_keyed(sql, account, None, enabled, reads, now_ms)
    }

    /// `insert_checked`, with the client key slot of a CLIProxy account.
    #[doc(hidden)]
    pub fn insert_checked_keyed(
        &self,
        sql: &Connection,
        account: &NewAccount,
        client_secret_ref: Option<&str>,
        enabled: bool,
        reads: &ProxyReads,
        now_ms: i64,
    ) -> Result<(), AccountError> {
        ensure_client_ref_fits(account, client_secret_ref)?;
        ensure_insertable(sql, account, enabled)?;
        endpoint::ensure_usable_address(account)?;
        let (binding, pin) = self.checked_binding(account)?;
        if enabled {
            let candidate = as_source(account, &binding);
            ensure_remote_enabled(&candidate, reads, i64::MIN)?;
            ensure_aliases_quiesced(sql, &candidate, reads)?;
        }
        insert_keyed(
            sql,
            account,
            &binding,
            client_secret_ref,
            pin.as_ref(),
            enabled,
            now_ms,
        )
    }

    /// Re-verifies a Local row's home (containment, live-home isolation, F292 persisted pin) and returns it.
    pub fn verify_local_home(
        &self,
        sql: &Connection,
        account_id: &str,
    ) -> Result<PathBuf, AccountError> {
        let account = load(sql, account_id)?;
        match self.checked_row_binding(sql, &as_new(&account))? {
            Binding::Local { home_path } => Ok(home_path),
            _ => Err(AccountError::Invalid {
                field: "source_kind",
                reason: "not a Local account".into(),
            }),
        }
    }

    /// Checks a binding for an existing row, holding a Local home to the row's persisted pin.
    pub(super) fn checked_row_binding(
        &self,
        sql: &Connection,
        account: &NewAccount,
    ) -> Result<Binding, AccountError> {
        let (binding, pin) = self.checked_binding(account)?;
        if let (Binding::Local { home_path }, Some(pin)) = (&binding, &pin) {
            verify_pin(sql, &account.account_id, home_path, pin)?;
        }
        Ok(binding)
    }

    /// F211: a failover launches a brand-new session on the picked account, never reusing the old session's ids.
    pub fn prepare_failover_launch(
        &self,
        sql: &Connection,
        agent_id: &str,
        harness_key: &str,
        provider_key: &str,
        decision: PoolDecision,
    ) -> Result<FreshFailoverLaunch, AccountError> {
        let PoolDecision::FreshSession {
            from_account_id,
            account,
            handoff_artifact_id,
        } = decision
        else {
            return Err(AccountError::InvalidMove(
                "only a fresh-session decision launches a failover",
            ));
        };
        let current = load(sql, &account.account_id)?;
        if !current.enabled || current.generation != account.generation {
            return Err(AccountError::MoveTokenMismatch(
                "the picked account changed before its failover launch",
            ));
        }
        ensure_not_moving(sql, &current)?;
        ensure_supported_binding(&current)?;
        let account = current;
        let home = match self.checked_row_binding(sql, &as_new(&account))? {
            Binding::Local { home_path } => Some(home_path),
            _ => None,
        };
        Ok(FreshFailoverLaunch {
            from_account_id,
            session_key: SessionKey {
                agent_id: agent_id.to_owned(),
                harness_key: harness_key.to_owned(),
                provider_key: provider_key.to_owned(),
                account_key: account.account_id.clone(),
            },
            session_binding: SessionBinding {
                resume_attempt_id: format!("launch:{}", uuid::Uuid::now_v7()),
                session_gen: 1,
                session_bind_token: akort_daemon_kernel::session::new_bind_token(),
                control_channel_uri: None,
            },
            account,
            home,
            handoff_artifact_id,
        })
    }

    /// Rebinds an account within its source kind; a kind change is a fenced move, and a CLIProxy base never changes.
    pub fn update(
        &self,
        sql: &Connection,
        account_id: &str,
        binding: Binding,
        now_ms: i64,
    ) -> Result<AccountSource, AccountError> {
        atomic(sql, || {
            let current = load(sql, account_id)?;
            ensure_not_moving(sql, &current)?;
            if binding.kind() != current.binding.kind() {
                return Err(AccountError::InvalidMove(
                    "a source kind change goes through begin_move",
                ));
            }
            let wanted = NewAccount {
                binding,
                ..as_new(&current)
            };
            endpoint::ensure_usable_address(&wanted)?;
            let binding = self.checked_row_binding(sql, &wanted)?;
            write_binding(sql, &current, &binding, now_ms)?;
            load(sql, account_id)
        })
    }

    /// Re-enables an account; the pool reads CLIProxy to show it enabled and every CLIProxy alias disabled upstream.
    pub async fn enable(
        &self,
        sql: &Connection,
        account_id: &str,
        now_ms: i64,
    ) -> Result<AccountSource, AccountError> {
        let current = load(sql, account_id)?;
        let reads = self
            .read_proxies(sql, &current.provider, &current.provider_account_id, now_ms)
            .await?;
        self.enable_with_reads(sql, account_id, &reads, now_ms)
    }

    /// The transactional half of `enable`, on CLIProxy reads already taken.
    #[doc(hidden)]
    pub fn enable_with_reads(
        &self,
        sql: &Connection,
        account_id: &str,
        reads: &ProxyReads,
        now_ms: i64,
    ) -> Result<AccountSource, AccountError> {
        atomic(sql, || {
            let current = load(sql, account_id)?;
            ensure_not_moving(sql, &current)?;
            ensure_no_pending_move(sql, &current.provider, &current.provider_account_id)?;
            ensure_remote_enabled(&current, reads, i64::MIN)?;
            self.activate(sql, &current, reads, now_ms)?;
            load(sql, account_id)
        })
    }

    /// The one path that re-enables a row: revalidates the binding (F180 home, F292 pin, F169), the refresh fence, F175 and F309 first.
    pub(super) fn activate(
        &self,
        sql: &Connection,
        account: &AccountSource,
        reads: &ProxyReads,
        now_ms: i64,
    ) -> Result<(), AccountError> {
        let binding = self.checked_row_binding(sql, &as_new(account))?;
        ensure_can_activate(sql, account)?;
        ensure_aliases_quiesced(sql, account, reads)?;
        write_binding(sql, account, &binding, now_ms)?;
        set_enabled(sql, &account.account_id, true, now_ms)
    }

    /// Reads every CLIProxy alias of one provider account through the pool's own reader, begun at `now_ms`.
    pub(super) async fn read_proxies(
        &self,
        sql: &Connection,
        provider: &str,
        provider_account_id: &str,
        now_ms: i64,
    ) -> Result<ProxyReads, AccountError> {
        let targets = proxy_targets(sql, provider, provider_account_id)?;
        self.read_targets(targets, now_ms).await
    }

    /// The network half of `read_proxies`, run outside any SQLite transaction.
    #[doc(hidden)]
    pub async fn read_targets(
        &self,
        targets: Vec<ProxyTarget>,
        now_ms: i64,
    ) -> Result<ProxyReads, AccountError> {
        let mut reads = ProxyReads::none();
        for (account_id, base_url, secret_ref) in targets {
            let read = self.read_proxy(&base_url, &secret_ref, now_ms).await?;
            reads.0.insert(account_id, read);
        }
        Ok(reads)
    }

    async fn read_proxy(
        &self,
        base_url: &str,
        secret_ref: &str,
        now_ms: i64,
    ) -> Result<Result<AuthFileSnapshot, &'static str>, AccountError> {
        let origin = proxy_origin(base_url)?;
        Ok(match self.reader.auth_files(base_url, secret_ref).await {
            Ok(files) => Ok(AuthFileSnapshot::new(origin, now_ms, files)),
            Err(_) => Err("the CLIProxy auth-files read failed"),
        })
    }

    /// F311/F334: a live home that now resolves to a level of our chain, or into the home itself, is refused.
    fn ensure_no_live_identity(
        &self,
        home: &Path,
        chain: &[(u64, u64)],
    ) -> Result<(), AccountError> {
        match self.live_links.iter().find(|live| {
            overlaps_live(
                home,
                chain,
                chain.last().copied(),
                live,
                CASE_INSENSITIVE_PATHS,
            )
        }) {
            Some(live) => Err(AccountError::LiveHome { home: live.clone() }),
            None => Ok(()),
        }
    }

    fn pins(&self) -> std::sync::MutexGuard<'_, HashMap<PathBuf, (u64, u64)>> {
        self.pins
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Early path guard: a home equal to, inside, or containing a live CLI home, as resolved at boot or now, is refused.
    fn ensure_not_live(&self, home: &Path) -> Result<(), AccountError> {
        if self
            .live_homes
            .iter()
            .any(|live| paths_nest(home, live, CASE_INSENSITIVE_PATHS))
            || self
                .live_links
                .iter()
                .any(|live| overlaps_live(home, &[], None, live, CASE_INSENSITIVE_PATHS))
        {
            return Err(AccountError::LiveHome {
                home: home.to_path_buf(),
            });
        }
        Ok(())
    }

    /// Validates a binding; a Local one comes back canonical with the live pin of its home.
    #[doc(hidden)]
    pub fn checked_binding(
        &self,
        account: &NewAccount,
    ) -> Result<(Binding, Option<HomePin>), AccountError> {
        single_component("account_id", &account.account_id)?;
        single_component("provider", &account.provider)?;
        let (binding, pin) = match &account.binding {
            Binding::Local { home_path } => {
                let (home_path, pin) =
                    self.contained_home(&account.provider, &account.account_id, home_path)?;
                (Binding::Local { home_path }, Some(pin))
            }
            Binding::Cliproxy { base_url, .. } => {
                proxy_origin(base_url)?;
                (account.binding.clone(), None)
            }
            other => (other.clone(), None),
        };
        let (owner, _) = binding.refresh_owner();
        // F169: the wire validator owns the one base_url authority rule the schema trigger mirrors.
        akort_proto::validate_account_source(&v1::AccountSource {
            kind: Some(binding.kind() as i32),
            harness_key: account.provider.clone(),
            upstream_identity: account.provider_account_id.clone(),
            priority: account.priority,
            base_url: binding.base_url().map(str::to_owned),
            secret_ref: binding.secret_ref().map(str::to_owned),
            refresh_owner: Some(owner as i32),
            home_path: binding.home_path(),
            generation: 1,
            ..Default::default()
        })?;
        if let Some(secret_ref) = binding.secret_ref() {
            issued_secret_ref(secret_ref, &account.provider, &account.account_id)?;
        }
        Ok((binding, pin))
    }

    /// F180: the home is exactly `$STATE_DIR/accounts/<provider>/<account_id>`, every level a real owned dir, never a live CLI home.
    fn contained_home(
        &self,
        provider: &str,
        account_id: &str,
        home: &Path,
    ) -> Result<(PathBuf, HomePin), AccountError> {
        let raw = home.to_str().ok_or(AccountError::Invalid {
            field: "home_path",
            reason: "not UTF-8".into(),
        })?;
        validate_account_home(raw).map_err(|error| AccountError::Invalid {
            field: "home_path",
            reason: error.to_string(),
        })?;
        let escape = |reason| AccountError::HomeContainment {
            home: home.to_path_buf(),
            reason,
        };
        if home.components().any(|c| c == Component::ParentDir) {
            return Err(escape("contains `..`"));
        }
        let canonical = home
            .canonicalize()
            .map_err(|_| escape("does not resolve to an existing directory"))?;
        self.ensure_not_live(&canonical)?;
        let expected = self.local_home(provider, account_id);
        if canonical != expected {
            return Err(escape(
                "does not resolve to its own $STATE_DIR/accounts/<provider>/<account_id>",
            ));
        }
        let chain = self.dir_chain(&[provider, account_id], false)?.identities;
        self.ensure_no_live_identity(&canonical, &chain)?;
        Ok((canonical, HomePin::from_identities(&chain)))
    }

    /// Walks `accounts/<components>` through the shared `O_NOFOLLOW` chain (owner uid, 0700), then holds each level to its in-memory pin.
    fn dir_chain(
        &self,
        components: &[&str],
        create: bool,
    ) -> Result<crate::containment::PrivateDirChain, AccountError> {
        let parts: Vec<&OsStr> = std::iter::once("accounts")
            .chain(components.iter().copied())
            .map(OsStr::new)
            .collect();
        let mode = match create {
            true => DirChainMode::CreateStrictPrivate,
            false => DirChainMode::VerifyStrictPrivate,
        };
        let chain = walk_private_dir_chain(&self.state_dir, &parts, mode, self.owner_uid).map_err(
            |error| match error {
                DirChainError::Io(error) => io_error(error),
                DirChainError::Unsafe(refused) => AccountError::HomeContainment {
                    home: refused.path,
                    reason: refused.reason,
                },
            },
        )?;
        // A same-uid attacker who can write into the 0700 state dir is outside the threat model.
        let mut pins = self.pins();
        let mut path = self.state_dir.clone();
        for (part, identity) in parts.iter().zip(&chain.identities[1..]) {
            path.push(part);
            if *pins.entry(path.clone()).or_insert(*identity) != *identity {
                return Err(AccountError::HomeContainment {
                    home: path,
                    reason: "was replaced after it was created",
                });
            }
        }
        Ok(chain)
    }
}
