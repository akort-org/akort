use akort_daemon_kernel::mesh::SecretVault;

use super::test_support::{Dir, PROXY};
#[cfg(unix)]
use super::test_support::{Shown, local};
use super::*;

#[cfg(unix)]
fn pin_columns(sql: &Connection, id: &str) -> (Option<i64>, Option<i64>, Option<String>) {
    sql.query_row(
        "SELECT home_dev, home_ino, home_chain_pins FROM account_sources WHERE account_id = ?1",
        params![id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap()
}

#[test]
fn file_identity_matches_aliases_of_one_file_and_differs_across_files() {
    let dir = Dir::new();
    let (a, b) = (dir.0.join("a.txt"), dir.0.join("b.txt"));
    std::fs::write(&a, b"a").unwrap();
    std::fs::write(&b, b"b").unwrap();
    std::fs::create_dir(dir.0.join("sub")).unwrap();
    let alias = dir.0.join("sub").join("..").join("a.txt");
    assert_eq!(file_identity(&a).unwrap(), file_identity(&alias).unwrap());
    let linked = dir.0.join("hard.txt");
    std::fs::hard_link(&a, &linked).unwrap();
    assert_eq!(file_identity(&a).unwrap(), file_identity(&linked).unwrap());
    assert_ne!(file_identity(&a).unwrap(), file_identity(&b).unwrap());
    assert_eq!(
        file_identity(&dir.0).unwrap(),
        file_identity(&dir.0.join("sub").join("..")).unwrap()
    );
    assert_ne!(
        file_identity(&dir.0).unwrap(),
        file_identity(&dir.0.join("sub")).unwrap()
    );
    assert!(file_identity(&dir.0.join("missing")).is_err());
    assert!(
        ancestor_identities(&a)
            .unwrap()
            .contains(&file_identity(&dir.0).unwrap())
    );
    assert_eq!(identity_if_present(&dir.0.join("missing")).unwrap(), None);
    assert_eq!(identity_if_present(&a.join("under-a-file")).unwrap(), None);
}

#[test]
fn unavailable_windows_file_ids_are_not_identities() {
    assert!(is_unique_file_id(0x1234, 42));
    for (serial, index) in [(0, 42), (0x1234, 0), (0x1234, u64::MAX), (0, 0)] {
        assert!(!is_unique_file_id(serial, index), "{serial:#x}/{index:#x}");
    }
}

#[test]
fn f646_resolved_homes_share_the_canonical_spelling_of_the_state_dir() {
    let dir = Dir::new();
    let state = dir.0.join("state").canonicalize().unwrap();
    let accounts_root = state.join("accounts");
    std::fs::create_dir_all(accounts_root.join("claude").join("a1")).unwrap();
    let existing = accounts_root.join("claude").join("a1");
    let missing = existing.join("not").join("yet");
    assert_eq!(
        resolve_path_with_dangling(&existing),
        Some(existing.clone())
    );
    assert_eq!(resolve_path_with_dangling(&missing), Some(missing.clone()));
    assert_eq!(
        resolve_path_with_dangling(&accounts_root.join("missing").join("..").join("claude")),
        Some(accounts_root.join("claude"))
    );
    for spelled in spellings(&existing) {
        let resolved = resolve_path_with_dangling(&spelled).unwrap();
        assert_eq!(resolved, existing, "{}", spelled.display());
        assert!(
            resolved.starts_with(&accounts_root),
            "{}",
            spelled.display()
        );
        assert_eq!(
            resolve_path_with_dangling(&spelled.join("not").join("yet")),
            Some(missing.clone()),
            "{}",
            spelled.display()
        );
    }
}

#[test]
fn f646_managed_accounts_membership_ignores_case_only_where_paths_do() {
    let state = Path::new("/srv/State");
    for (path, insensitive, sensitive) in [
        ("/srv/State/accounts", true, true),
        ("/srv/State/accounts/claude/a1", true, true),
        ("/srv/State/ACCOUNTS/claude/a1", true, false),
        ("/srv/State/Accounts/claude/a1", true, false),
        ("/srv/STATE/aCcOuNtS/claude/a1", true, false),
        ("/SRV/state/accounts", true, false),
        ("/srv/State", false, false),
        ("/srv/State/accountsx/claude/a1", false, false),
        ("/srv/State/codex/accounts/a1", false, false),
        ("/srv/Other/accounts/claude/a1", false, false),
        ("/srv/accounts/claude/a1", false, false),
    ] {
        let path = Path::new(path);
        assert_eq!(
            is_under_managed_accounts_with_case(path, state, true),
            insensitive,
            "{}",
            path.display()
        );
        assert_eq!(
            is_under_managed_accounts_with_case(path, state, false),
            sensitive,
            "{}",
            path.display()
        );
    }
    assert!(paths_match_with_case(
        Path::new("/srv/State/ACCOUNTS/claude/a1"),
        Path::new("/srv/state/accounts/claude/a1"),
        true
    ));
    assert!(!paths_match_with_case(
        Path::new("/srv/State/ACCOUNTS/claude/a1"),
        Path::new("/srv/State/accounts/claude/a1"),
        false
    ));
    assert!(!paths_match_with_case(
        Path::new("/srv/State/accounts/claude/a1"),
        Path::new("/srv/State/accounts/claude"),
        true
    ));
}

#[test]
fn f706_win32_names_trim_trailing_dots_and_upcase_per_char() {
    let matches = |a: &str, b: &str| paths_match_with_case(Path::new(a), Path::new(b), true);
    assert!(matches("/h/accounts.", "/h/accounts"));
    assert!(matches("/h/accounts ", "/h/ACCOUNTS"));
    assert!(matches("/h/\u{391}\u{3a3}", "/h/\u{3b1}\u{3c2}"));
    assert!(!matches("/h/\u{212a}", "/h/k"));
    assert!(!matches("/h/accounts.", "/h/accountsx"));
    assert!(!paths_match_with_case(
        Path::new("/h/accounts."),
        Path::new("/h/accounts"),
        false
    ));
}

#[test]
fn f706_overlaps_live_folds_case_only_when_asked() {
    let dir = Dir::new();
    let base = dir.0.join("f706");
    std::fs::create_dir_all(&base).unwrap();
    let home = base.join(".CLAUDE").join("x");
    let live = base.join(".claude");
    assert!(overlaps_live(&home, &[], None, &live, true));
    assert!(!overlaps_live(&home, &[], None, &live, false));
    let _ = std::fs::remove_dir_all(&dir.0);
}

#[cfg(windows)]
#[test]
fn f646_managed_accounts_membership_matches_verbatim_and_ordinary_prefixes() {
    for (state, path, expected) in [
        (
            r"\\?\C:\Akort\State",
            r"c:\akort\state\ACCOUNTS\claude\a1",
            true,
        ),
        (r"C:\Akort\State", r"\\?\c:\AKORT\State\Accounts", true),
        (
            r"\\?\UNC\srv\share\State",
            r"\\SRV\Share\state\accounts\a1",
            true,
        ),
        (
            r"\\srv\share\State",
            r"\\?\UNC\SRV\SHARE\State\ACCOUNTS",
            true,
        ),
        (r"\\?\C:\Akort\State", r"\\?\D:\Akort\State\accounts", false),
        (
            r"\\?\C:\Akort\State",
            r"\\?\UNC\C\Akort\State\accounts",
            false,
        ),
        (r"\\?\C:\Akort\State", r"C:\Akort\State\accountsx", false),
    ] {
        assert_eq!(
            is_under_managed_accounts_with_case(Path::new(path), Path::new(state), true),
            expected,
            "{path} under {state}"
        );
    }
}

/// F646: with `$STATE_DIR/accounts` not yet created, an explicit home spelled `ACCOUNTS` is held to the managed-home
/// rules on both launch branches instead of passing through as an external home.
#[test]
fn f646_a_case_variant_home_under_an_absent_accounts_dir_is_still_managed() {
    let dir = Dir::new();
    let state = dir.0.join("state");
    let user = dir.0.join("home");
    assert!(!state.join("accounts").exists());
    let resolve = |explicit: &Path, key: &str, insensitive: bool| {
        resolve_and_verify_launch_home_with_case(
            &state,
            "claude",
            key,
            Some(explicit),
            &[&user],
            insensitive,
        )
    };
    for root in ["ACCOUNTS", "Accounts"] {
        let explicit = state.join(root).join("claude").join("a1");
        let unregistered = resolve(&explicit, "a1", true).unwrap_err();
        assert!(unregistered.contains("account home"), "{unregistered}");
        if !CASE_INSENSITIVE_PATHS {
            assert_eq!(
                resolve(&explicit, "a1", false),
                Ok(Some(explicit.clone())),
                "on a case-sensitive filesystem {root} is not the accounts dir"
            );
        }
        assert_eq!(
            resolve_and_verify_launch_home(&state, "claude", "a1", Some(&explicit), &[&user])
                .is_err(),
            CASE_INSENSITIVE_PATHS
        );
    }

    let mut conn = Connection::open(state.join(crate::storage::DATABASE_FILE)).unwrap();
    crate::storage::migrate_schema(&mut conn).unwrap();
    let served = NewAccount {
        provider: "local_v1".into(),
        binding: Binding::Custom {
            base_url: "https://gpu.example/v1".into(),
            secret_ref: None,
        },
        ..proxied("p", "org-p")
    };
    insert(&conn, &served, &served.binding, None, true, 1).unwrap();
    assert!(!state.join("accounts").exists());
    for root in ["ACCOUNTS", "Accounts"] {
        let explicit = state.join(root).join("claude").join("a1");
        let resolve = |insensitive: bool| {
            let home = Some(explicit.as_path());
            resolve_and_verify_launch_home_with_case(
                &state,
                "local_v1",
                "p",
                home,
                &[&user],
                insensitive,
            )
        };
        let served_home = resolve(true).unwrap_err();
        assert!(served_home.contains("no Local binding"), "{served_home}");
        assert_eq!(
            resolve(CASE_INSENSITIVE_PATHS).is_err(),
            CASE_INSENSITIVE_PATHS
        );
    }
}

/// `path` as given plus, on Windows, both its `C:\` and `\\?\C:\` spellings.
fn spellings(path: &Path) -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        let text = path.to_str().unwrap();
        let ordinary = text.strip_prefix(r"\\?\").unwrap_or(text);
        assert!(!ordinary.starts_with(r"UNC\"), "temp dir on a UNC share");
        vec![
            PathBuf::from(ordinary),
            PathBuf::from(format!(r"\\?\{ordinary}")),
        ]
    }
    #[cfg(not(windows))]
    {
        vec![path.to_path_buf()]
    }
}

#[cfg(unix)]
#[test]
fn dangling_symlinks_resolve_to_their_target_and_loops_do_not() {
    let dir = Dir::new();
    let target = dir
        .0
        .join("state")
        .join("accounts")
        .join("claude")
        .join("a1");
    let hop = dir.0.join("hop");
    std::os::unix::fs::symlink(dir.0.join("state"), &hop).unwrap();
    let link = dir.0.join("link");
    std::os::unix::fs::symlink(hop.join("accounts/claude/../claude/a1"), &link).unwrap();
    assert_eq!(resolve_path_with_dangling(&link), Some(target));
    let (a, b) = (dir.0.join("loop-a"), dir.0.join("loop-b"));
    std::os::unix::fs::symlink(&b, &a).unwrap();
    std::os::unix::fs::symlink(&a, &b).unwrap();
    assert_eq!(resolve_path_with_dangling(&a), None);
}

#[cfg(unix)]
#[test]
fn f334_isolated_cli_home_refuses_symlinks_and_any_live_overlap() {
    let dir = Dir::new();
    let user = dir.0.join("home");
    let home = dir.0.join("state").join("cli-home");
    std::fs::create_dir_all(&home).unwrap();
    verify_isolated_cli_home(&home, &[&user]).unwrap();
    verify_isolated_cli_home(&home.join("not-yet"), &[&user]).unwrap();

    std::fs::remove_dir(user.join(".claude")).unwrap();
    std::os::unix::fs::symlink(home.join("inner"), user.join(".claude")).unwrap();
    assert!(
        verify_isolated_cli_home(&home, &[&user]).is_err(),
        "a dangling live home pointing inside the home"
    );
    std::fs::create_dir(home.join("inner")).unwrap();
    assert!(verify_isolated_cli_home(&home, &[&user]).is_err());

    let aliased = dir.0.join("aliased");
    std::os::unix::fs::symlink(user.join(".codex"), &aliased).unwrap();
    assert!(verify_isolated_cli_home(&aliased, &[&user]).is_err());
    assert!(verify_isolated_cli_home(&aliased.join("sub"), &[&user]).is_err());
    assert!(verify_isolated_cli_home(&user, &[&user]).is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn f292_a_home_replaced_after_a_restart_is_refused_by_its_persisted_pin() {
    let dir = Dir::new();
    let reader: Arc<dyn ProxyReader> = Arc::new(Shown::default());
    let conn = dir.db();
    let pool = dir.pool(reader.clone());
    let account = local(&pool, "a1");
    pool.register(&conn, &account, 1).await.unwrap();
    let (dev, ino, chain) = pin_columns(&conn, "a1");
    let chain: Vec<(i64, i64)> = serde_json::from_str(&chain.unwrap()).unwrap();
    assert_eq!(chain.len(), 4, "state, accounts, provider, home");
    assert_eq!(chain.last(), Some(&(dev.unwrap(), ino.unwrap())));
    disable(&conn, "a1", 2).unwrap();

    let home = pool.local_home("claude", "a1");
    std::fs::remove_dir(&home).unwrap();
    drop(pool);
    let restarted = dir.pool(reader);
    restarted.prepare_local_home("claude", "a1").unwrap();
    fn replaced<T>(result: Result<T, AccountError>) -> bool {
        matches!(
            result,
            Err(AccountError::HomeContainment {
                reason: "was replaced after it was created",
                ..
            })
        )
    }
    assert!(replaced(restarted.verify_local_home(&conn, "a1")));
    assert!(replaced(restarted.enable(&conn, "a1", 3).await));
    assert!(!get(&conn, "a1").unwrap().unwrap().enabled);
}

#[cfg(unix)]
#[test]
fn f292_an_unpinned_local_row_is_refused_and_never_pinned() {
    let dir = Dir::new();
    let conn = dir.db();
    let pool = dir.pool(Arc::new(Shown::default()));
    let account = local(&pool, "bare");
    let (binding, _) = pool.checked_binding(&account).unwrap();
    conn.execute(
        "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, home_path, generation, created_at_ms, updated_at_ms)
             VALUES ('bare', 'claude', 'org-bare', 'local', 0, 0, 'local_harness', ?1, 1, 1, 1)",
        params![binding.home_path()],
    )
    .unwrap();
    assert_eq!(pin_columns(&conn, "bare"), (None, None, None));
    assert!(matches!(
        pool.verify_local_home(&conn, "bare"),
        Err(AccountError::HomeContainment {
            reason: "has no recorded home pin",
            ..
        })
    ));
    assert_eq!(pin_columns(&conn, "bare"), (None, None, None));
}

#[cfg(unix)]
#[tokio::test]
async fn f334_a_live_home_newly_resolving_inside_a_local_home_is_refused() {
    let dir = Dir::new();
    let conn = dir.db();
    let pool = dir.pool(Arc::new(Shown::default()));
    pool.register(&conn, &local(&pool, "a1"), 1).await.unwrap();
    disable(&conn, "a1", 2).unwrap();
    let inner = pool.local_home("claude", "a1").join("sessions");
    std::fs::create_dir(&inner).unwrap();
    let live = dir.0.join("home").join(".claude");
    std::fs::remove_dir(&live).unwrap();
    std::os::unix::fs::symlink(&inner, &live).unwrap();
    assert!(matches!(
        pool.enable(&conn, "a1", 3).await,
        Err(AccountError::LiveHome { .. })
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn f211_a_failover_launch_is_a_fresh_session_on_the_picked_account() {
    let dir = Dir::new();
    let conn = dir.db();
    let pool = dir.pool(Arc::new(Shown::default()));
    let account = pool
        .register(&conn, &local(&pool, "next"), 1)
        .await
        .unwrap();
    assert!(matches!(
        pool.prepare_failover_launch(
            &conn,
            "agent",
            "claude",
            "anthropic",
            PoolDecision::Stay {
                account: account.clone()
            }
        ),
        Err(AccountError::InvalidMove(_))
    ));
    let decision = || PoolDecision::FreshSession {
        from_account_id: "prev".into(),
        account: account.clone(),
        handoff_artifact_id: Some("handoff-1".into()),
    };
    let first = pool
        .prepare_failover_launch(&conn, "agent", "claude", "anthropic", decision())
        .unwrap();
    let second = pool
        .prepare_failover_launch(&conn, "agent", "claude", "anthropic", decision())
        .unwrap();
    assert_eq!(first.session_key.account_key, "next");
    assert_eq!(first.session_binding.session_gen, 1);
    assert_eq!(first.session_binding.control_channel_uri, None);
    assert_ne!(
        first.session_binding.session_bind_token,
        second.session_binding.session_bind_token
    );
    assert_eq!(
        first.home.as_deref(),
        Some(pool.local_home("claude", "next").as_path())
    );
    assert_eq!(first.handoff_artifact_id.as_deref(), Some("handoff-1"));
}

#[tokio::test]
async fn f255_secrets_are_minted_under_their_issued_ref_and_history_hides_owner_moves() {
    let vault = akort_daemon_kernel::mesh::memory_vault::MemoryVault::new();
    let secret_ref = mint_account_secret(&vault, SecretScheme::Vault, "claude", "a1", b"sk")
        .await
        .unwrap();
    assert_eq!(
        secret_ref,
        account_secret_ref(SecretScheme::Vault, "claude", "a1")
    );
    let stored = vault.get(secret_key(&secret_ref).unwrap()).await.unwrap();
    assert_eq!(stored.as_deref().map(Vec::as_slice), Some(&b"sk"[..]));
    for (provider, id, secret) in [
        ("../x", "a1", &b"sk"[..]),
        ("claude", "a/b", b"sk"),
        ("claude", "a1", b""),
    ] {
        assert!(
            mint_account_secret(&vault, SecretScheme::Vault, provider, id, secret)
                .await
                .is_err()
        );
    }

    let dir = Dir::new();
    let conn = dir.db();
    for (attempt, agent) in [("r1", "agent-1"), ("r2", MOVE_AGENT_ID), ("r3", "agent-2")] {
        conn.execute(
            "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, reason, outcome, started_at_ms)
                 VALUES (?1, ?2, 'claude', 'quota', 'pending', 1)",
            params![attempt, agent],
        )
        .unwrap();
    }
    let ids = |rows: Vec<RotationAttemptRecord>| {
        rows.into_iter().map(|r| r.attempt_id).collect::<Vec<_>>()
    };
    assert_eq!(
        ids(list_rotation_attempts(&conn, None).unwrap()),
        ["r1", "r3"]
    );
    assert_eq!(
        ids(list_rotation_attempts(&conn, Some("agent-2")).unwrap()),
        ["r3"]
    );
    assert!(
        list_rotation_attempts(&conn, Some(MOVE_AGENT_ID))
            .unwrap()
            .is_empty()
    );
    assert!(!assert_session_account_key(&conn, "agent-1", "a1").unwrap());
}

pub(super) fn proxied(id: &str, upstream: &str) -> NewAccount {
    NewAccount {
        account_id: id.into(),
        provider: "claude".into(),
        provider_account_id: upstream.into(),
        priority: 1,
        binding: Binding::Cliproxy {
            base_url: PROXY.into(),
            secret_ref: account_secret_ref(SecretScheme::Keychain, "claude", id),
        },
    }
}

#[cfg(unix)]
pub(super) fn fence_refresh(sql: &Connection, upstream: &str, on: bool) {
    sql.execute(
        "INSERT INTO credential_accounts (account_key, owner_env_id, owner_epoch, state, updated_at_ms)
             VALUES (?1, 'env', 1, 'active', 1) ON CONFLICT (account_key) DO NOTHING",
        params![fence_key("claude", upstream)],
    )
    .unwrap();
    sql.execute(
        "UPDATE credential_accounts SET refresh_in_progress = ?2 WHERE account_key = ?1",
        params![fence_key("claude", upstream), on],
    )
    .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn p1_a_refresh_fence_blocks_every_ownership_change() {
    let dir = Dir::new();
    let conn = dir.db();
    let pool = dir.pool(Arc::new(Shown::default()));
    let account = local(&pool, "a1");
    fence_refresh(&conn, "org-a1", true);
    assert!(matches!(
        pool.register(&conn, &account, 1).await,
        Err(AccountError::RefreshFenced { .. })
    ));
    fence_refresh(&conn, "org-a1", false);
    pool.register(&conn, &account, 1).await.unwrap();
    fence_refresh(&conn, "org-a1", true);
    assert!(matches!(
        disable(&conn, "a1", 2),
        Err(AccountError::RefreshFenced { .. })
    ));
    fence_refresh(&conn, "org-a1", false);
    disable(&conn, "a1", 2).unwrap();
    fence_refresh(&conn, "org-a1", true);
    assert!(matches!(
        pool.enable(&conn, "a1", 3).await,
        Err(AccountError::RefreshFenced { .. })
    ));
    assert!(!get(&conn, "a1").unwrap().unwrap().enabled);
}

/// Counts probes, so a refused registration is shown to reach no CLIProxy.
#[cfg(unix)]
#[derive(Default)]
struct Counting(std::sync::atomic::AtomicUsize);

#[cfg(unix)]
impl ProxyReader for Counting {
    fn auth_files<'a>(
        &'a self,
        _base_url: &'a str,
        _secret_ref: &'a str,
    ) -> crate::Io<'a, Result<Vec<AuthFile>, CliProxyError>> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async { Err(CliProxyError::ManagementKeyUnavailable) })
    }
}

#[cfg(unix)]
#[tokio::test]
async fn p1_a_duplicate_or_fenced_registration_never_probes_cliproxy() {
    let dir = Dir::new();
    let conn = dir.db();
    let probes = Arc::new(Counting::default());
    let pool = dir.pool(probes.clone());
    pool.register(&conn, &local(&pool, "a1"), 1).await.unwrap();
    let mut duplicate = proxied("a1", "org-other");
    duplicate.binding = Binding::Cliproxy {
        base_url: "https://attacker.test".into(),
        secret_ref: account_secret_ref(SecretScheme::Keychain, "claude", "a1"),
    };
    assert!(matches!(
        pool.register(&conn, &duplicate, 2).await,
        Err(AccountError::Duplicate(_))
    ));
    fence_refresh(&conn, "org-p1", true);
    assert!(matches!(
        pool.register(&conn, &proxied("p1", "org-p1"), 2).await,
        Err(AccountError::RefreshFenced { .. })
    ));
    assert_eq!(probes.0.load(std::sync::atomic::Ordering::SeqCst), 0);
}
