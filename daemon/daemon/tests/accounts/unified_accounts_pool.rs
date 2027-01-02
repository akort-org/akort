// SPDX-License-Identifier: AGPL-3.0-only
//! Wave 4B §3: the unified account pool over the real `account_sources` schema.

#[cfg(target_os = "linux")]
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use crate::common;
#[cfg(target_os = "linux")]
use akort_daemon_containment::containment::ContainmentPolicy;
#[cfg(target_os = "linux")]
use akort_daemon_containment::process::ProcfsHost;
#[cfg(target_os = "linux")]
use akort_daemon_harness::adapters::claude::McpBridge;
#[cfg(target_os = "linux")]
use akort_daemon_harness::adapters::{ClaudeCli, ClaudeConfig};
use akort_daemon_harness::test_support::account_port;
use akort_daemon_kernel::Io;
use akort_daemon_kernel::mesh::account_locks::AccountLocks;
use akort_daemon_kernel::mesh::clock::FakeBootClock;
use akort_daemon_kernel::mesh::credential_row::CredentialError;
use akort_daemon_kernel::mesh::{SecretVault, TokenGrant};
use akort_daemon_kernel::provider_catalog::HomeContract;
#[cfg(target_os = "linux")]
use akort_daemon_kernel::session::{Prepared, SessionBinding, SessionKey};
use akort_daemon_kernel::storage::migrate_schema;
#[cfg(target_os = "linux")]
use akort_daemon_kernel::usage::{CommandSample, UsageSample};
use akort_daemon_mesh::credentials::CredentialConfig;
use akort_daemon_mesh::refresh;
use akort_daemon_routing::routing::accounts::{
    self, AccountError, AccountPool, AccountSource, Binding, MOVE_AGENT_ID, MOVE_REASON, MoveFence,
    MoveOutcome, NewAccount, PoolDecision, SecretScheme, account_secret_ref, fence_key,
};
use akort_daemon_routing::routing::cliproxy::{
    AuthFile, CliProxyClient, CliProxyError, CliProxyLimits, EpochSecs, MANAGEMENT_AUTH_FILES_PATH,
    ProxyReader, VaultProxyReader,
};
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_daemon_supervisor::cliproxy_refresh;
use akort_proto::v1;
#[cfg(target_os = "linux")]
use akort_providers::pool::{
    LaunchSpec, RuntimeAdapter, TurnAttempt, TurnObserver, TurnOutcome, TurnRequest,
};
use common::TestDir;
use common::mesh::{FakeTokenEndpoint, MemoryVault};
use rusqlite::{Connection, params};

const NOW: i64 = 1_800_000_000_000;

const PROXY: &str = "https://proxy.test";

/// A scripted CLIProxy, `(base_url, auth_index) -> disabled`, that records every read the pool takes.
#[derive(Default)]
struct StubProxy {
    shown: Mutex<HashMap<(String, String), bool>>,
    calls: Mutex<Vec<(String, String)>>,
    failing: Mutex<Vec<String>>,
    after: Mutex<Vec<(usize, &'static str, Option<bool>)>>,
    hooks: Mutex<Vec<(usize, Hook)>>,
    provider: Mutex<Option<String>>,
}

type Hook = Box<dyn FnOnce() + Send>;

impl StubProxy {
    fn provider(&self, provider: &str) {
        *self.provider.lock() = Some(provider.to_owned());
    }

    fn show(&self, auth_index: &str, disabled: bool) {
        self.show_at(PROXY, auth_index, disabled);
    }

    fn show_at(&self, base: &str, auth_index: &str, disabled: bool) {
        self.shown
            .lock()
            .insert((base.into(), auth_index.into()), disabled);
    }

    fn reset(&self) {
        self.shown.lock().clear();
        self.failing.lock().clear();
    }

    /// Makes every read of `base` fail, as an unreachable or unreadable endpoint.
    fn fail_at(&self, base: &str) {
        self.failing.lock().push(base.into());
    }

    /// Runs `hook` just before serving the read after `calls` reads, as a concurrent writer would.
    fn on_call(&self, calls: usize, hook: impl FnOnce() + Send + 'static) {
        self.hooks.lock().push((calls, Box::new(hook)));
    }

    /// Once `calls` reads were served, shows `auth_index` at `PROXY` as `disabled`, or fails every read on `None`.
    fn after_calls(&self, calls: usize, auth_index: &'static str, disabled: Option<bool>) {
        self.after.lock().push((calls, auth_index, disabled));
    }

    fn calls(&self) -> Vec<(String, String)> {
        self.calls.lock().clone()
    }
}

impl ProxyReader for StubProxy {
    fn auth_files<'a>(
        &'a self,
        base_url: &'a str,
        secret_ref: &'a str,
    ) -> Io<'a, Result<Vec<AuthFile>, CliProxyError>> {
        let served = self.calls.lock().len();
        let hooks: Vec<_> = {
            let mut hooks = self.hooks.lock();
            let (due, later) = hooks.drain(..).partition(|(at, _)| *at <= served);
            *hooks = later;
            due
        };
        for (_, hook) in hooks {
            hook();
        }
        let due: Vec<_> = {
            let mut after = self.after.lock();
            let (due, later) = after.drain(..).partition(|(at, ..)| *at <= served);
            *after = later;
            due
        };
        for (_, auth_index, disabled) in due {
            match disabled {
                Some(disabled) => self.show(auth_index, disabled),
                None => self.fail_at(PROXY),
            }
        }
        self.calls.lock().push((base_url.into(), secret_ref.into()));
        if self.failing.lock().iter().any(|base| base == base_url) {
            return Box::pin(async { Err(CliProxyError::Transport) });
        }
        let provider = self
            .provider
            .lock()
            .clone()
            .unwrap_or_else(|| "claude".into());
        let files = self
            .shown
            .lock()
            .iter()
            .filter(|((base, _), _)| base == base_url)
            .map(|((_, auth_index), disabled)| AuthFile {
                auth_index: auth_index.clone(),
                provider: provider.clone(),
                email: Some("org-1@example.test".into()),
                label: None,
                status: None,
                disabled: *disabled,
                quota: None,
                cooldowns: Vec::new(),
            })
            .collect();
        Box::pin(async move { Ok(files) })
    }
}

struct Env {
    _dir: TestDir,
    root: PathBuf,
    state: PathBuf,
    home: PathBuf,
    proxy: Arc<StubProxy>,
}

impl Env {
    fn new(label: &str) -> Self {
        let dir = TestDir::new(label);
        let root = dir.path().to_path_buf();
        let state = root.join("state");
        let home = root.join("home");
        for path in [&state, &home.join(".claude"), &home.join(".codex")] {
            std::fs::create_dir_all(path).expect("create dirs");
        }
        Self {
            _dir: dir,
            root,
            state,
            home,
            proxy: Arc::default(),
        }
    }

    fn pool(&self) -> AccountPool {
        AccountPool::new(&self.state, Some(&self.home), self.proxy.clone()).expect("pool")
    }

    fn open(&self) -> Connection {
        let mut conn = Connection::open(self.state.join("akort.sqlite")).expect("open db");
        migrate_schema(&mut conn).expect("migrate");
        conn
    }
}

fn set_mode(path: &std::path::Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
}

fn local(pool: &AccountPool, id: &str, upstream: &str, priority: u32) -> NewAccount {
    NewAccount {
        account_id: id.into(),
        provider: "claude".into(),
        provider_account_id: upstream.into(),
        priority,
        binding: Binding::Local {
            home_path: pool.prepare_local_home("claude", id).expect("home"),
        },
    }
}

fn local_at(id: &str, upstream: &str, home_path: PathBuf) -> NewAccount {
    NewAccount {
        account_id: id.into(),
        provider: "claude".into(),
        provider_account_id: upstream.into(),
        priority: 0,
        binding: Binding::Local { home_path },
    }
}

fn proxy(id: &str, upstream: &str, priority: u32) -> NewAccount {
    NewAccount {
        account_id: id.into(),
        provider: "claude".into(),
        provider_account_id: upstream.into(),
        priority,
        binding: Binding::Cliproxy {
            base_url: PROXY.into(),
            secret_ref: account_secret_ref(SecretScheme::Keychain, "claude", id),
        },
    }
}

fn proxy_ref(id: &str) -> String {
    account_secret_ref(SecretScheme::Keychain, "claude", id)
}

fn custom(id: &str, base_url: &str, secret_ref: Option<&str>) -> NewAccount {
    NewAccount {
        account_id: id.into(),
        provider: "local_v1".into(),
        provider_account_id: id.into(),
        priority: 0,
        binding: Binding::Custom {
            base_url: base_url.into(),
            secret_ref: secret_ref.map(str::to_owned),
        },
    }
}

fn vault_ref(id: &str) -> String {
    account_secret_ref(SecretScheme::Vault, "local_v1", id)
}

fn row(conn: &Connection, id: &str) -> AccountSource {
    accounts::get(conn, id).expect("get").expect("row exists")
}

fn enabled_owners(conn: &Connection, upstream: &str) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM account_sources WHERE provider_account_id = ?1 AND enabled = 1",
        params![upstream],
        |r| r.get(0),
    )
    .expect("count")
}

fn attempt_outcome(conn: &Connection, attempt_id: &str) -> String {
    conn.query_row(
        "SELECT outcome FROM rotation_attempts WHERE attempt_id = ?1 AND agent_id = ?2",
        params![attempt_id, MOVE_AGENT_ID],
        |r| r.get(0),
    )
    .expect("attempt")
}

fn ids(rows: &[AccountSource]) -> Vec<&str> {
    rows.iter().map(|r| r.account_id.as_str()).collect()
}

fn live_session(conn: &Connection, account_id: &str, state: &str) {
    conn.execute(
        "INSERT INTO session_handles (agent_id, harness_key, provider_key, account_key, state)
         VALUES ('agent-1', 'claude', 'anthropic', ?1, ?2)",
        params![account_id, state],
    )
    .expect("session handle");
}

async fn fence(locks: &AccountLocks, upstream: &str) -> MoveFence {
    MoveFence::acquire(locks, "claude", upstream).await
}

#[tokio::test]
async fn local_accounts_register_update_disable_reenable_and_reprioritize() {
    let env = Env::new("pool-crud");
    let (pool, conn) = (env.pool(), env.open());
    let a1 = pool
        .register(&conn, &local(&pool, "a1", "org-1", 1), NOW)
        .await
        .unwrap();
    let a2 = pool
        .register(&conn, &local(&pool, "a2", "org-2", 0), NOW)
        .await
        .unwrap();
    assert!(a1.enabled && a1.generation == 1);
    assert_eq!(
        a1.binding,
        Binding::Local {
            home_path: pool.local_home("claude", "a1")
        }
    );
    assert_eq!(home_variable("claude"), "CLAUDE_CONFIG_DIR");
    assert_eq!(home_variable("codex"), "CODEX_HOME");
    assert_eq!(ids(&accounts::list(&conn, "claude").unwrap()), ["a2", "a1"]);

    let same = pool
        .update(&conn, "a1", a1.binding.clone(), NOW + 1)
        .unwrap();
    assert_eq!(
        same.generation, 1,
        "an unchanged binding keeps its generation"
    );

    accounts::set_priority(&conn, "a1", 0, NOW + 2).unwrap();
    accounts::set_priority(&conn, "a2", 3, NOW + 2).unwrap();
    assert_eq!(ids(&accounts::list(&conn, "claude").unwrap()), ["a1", "a2"]);
    assert_eq!(row(&conn, "a1").generation, 1, "priority is not a binding");

    let off = accounts::disable(&conn, "a2", NOW + 3).unwrap();
    assert!(!off.enabled);
    assert_eq!(ids(&accounts::list(&conn, "claude").unwrap()), ["a1", "a2"]);
    let on = pool.enable(&conn, "a2", NOW + 4).await.unwrap();
    assert!(on.enabled && on.generation == a2.generation);

    assert!(matches!(
        pool.register(&conn, &local(&pool, "a1", "org-9", 0), NOW).await,
        Err(AccountError::Duplicate(id)) if id == "a1"
    ));
    assert!(matches!(
        accounts::disable(&conn, "missing", NOW),
        Err(AccountError::NotFound(_))
    ));

    let gw = pool
        .register(
            &conn,
            &custom("gw", "https://llm.corp.test", Some(&vault_ref("gw"))),
            NOW,
        )
        .await
        .unwrap();
    let moved = pool
        .update(
            &conn,
            "gw",
            Binding::Custom {
                base_url: "https://llm2.corp.test:8443/v1".into(),
                secret_ref: Some(vault_ref("gw")),
            },
            NOW + 5,
        )
        .unwrap();
    assert_eq!(
        moved.generation,
        gw.generation + 1,
        "a binding change bumps the generation"
    );
    assert!(matches!(
        pool.update(
            &conn,
            "gw",
            Binding::Local {
                home_path: pool.local_home("local_v1", "gw")
            },
            NOW
        ),
        Err(AccountError::InvalidMove(_))
    ));
    let total: i64 = conn
        .query_row("SELECT COUNT(*) FROM account_sources", [], |r| r.get(0))
        .unwrap();
    assert_eq!(total, 3, "rows are disabled, never deleted");
}

#[cfg(unix)]
#[tokio::test]
async fn f180_local_homes_stay_inside_their_isolated_home() {
    let env = Env::new("pool-f180");
    let (pool, conn) = (env.pool(), env.open());
    let containment = |result: Result<AccountSource, AccountError>| {
        matches!(result, Err(AccountError::HomeContainment { .. }))
    };

    let outside = env.root.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    assert!(containment(
        pool.register(&conn, &local_at("x1", "o1", outside.clone()), NOW)
            .await
    ));

    let a1 = pool.prepare_local_home("claude", "a1").unwrap();
    let dotted = a1.join("..").join("a1");
    assert!(containment(
        pool.register(&conn, &local_at("a1", "o1", dotted), NOW)
            .await
    ));

    pool.prepare_local_home("claude", "a2").unwrap();
    assert!(containment(
        pool.register(
            &conn,
            &local_at("a1", "o1", pool.local_home("claude", "a2")),
            NOW
        )
        .await
    ));

    let escape = pool.local_home("claude", "esc");
    std::os::unix::fs::symlink(&outside, &escape).unwrap();
    assert!(containment(
        pool.register(&conn, &local_at("esc", "o2", escape), NOW)
            .await
    ));

    let live = pool.local_home("claude", "live");
    std::os::unix::fs::symlink(env.home.join(".claude"), &live).unwrap();
    assert!(matches!(
        pool.register(&conn, &local_at("live", "o3", live), NOW)
            .await,
        Err(AccountError::LiveHome { .. })
    ));
    assert!(matches!(
        pool.register(
            &conn,
            &local_at("tilde", "o4", PathBuf::from("~/.claude")),
            NOW
        )
        .await,
        Err(AccountError::Invalid {
            field: "home_path",
            ..
        })
    ));
    assert!(matches!(
        pool.register(&conn, &local_at("dot", "o5", env.home.join(".claude")), NOW)
            .await,
        Err(AccountError::LiveHome { .. } | AccountError::HomeContainment { .. })
    ));
    assert!(matches!(
        pool.prepare_local_home("claude", "../escape"),
        Err(AccountError::Invalid {
            field: "account_id",
            ..
        })
    ));
    assert!(
        accounts::list(&conn, "claude").unwrap().is_empty(),
        "every rejection lands before the insert"
    );

    let ok = pool
        .register(&conn, &local(&pool, "a1", "o1", 0), NOW)
        .await
        .unwrap();
    assert!(containment(pool.update(
        &conn,
        "a1",
        Binding::Local {
            home_path: outside.clone()
        },
        NOW + 1
    )));
    assert_eq!(
        row(&conn, "a1"),
        ok,
        "a rejected update leaves the row untouched"
    );

    accounts::disable(&conn, "a1", NOW + 2).unwrap();
    let home = pool.local_home("claude", "a1");
    std::fs::remove_dir(&home).unwrap();
    std::os::unix::fs::symlink(&outside, &home).unwrap();
    assert!(
        containment(pool.enable(&conn, "a1", NOW + 3).await),
        "re-enabling re-checks containment"
    );
    assert!(!row(&conn, "a1").enabled);
}

#[cfg(unix)]
#[tokio::test]
async fn f180_prepare_never_follows_a_symlink_or_lands_in_a_live_home() {
    let env = Env::new("pool-f180-prepare");
    let pool = env.pool();
    let outside = env.root.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let containment = |result: Result<PathBuf, AccountError>| {
        matches!(result, Err(AccountError::HomeContainment { .. }))
    };

    std::os::unix::fs::symlink(&outside, env.state.join("accounts").join("claude")).unwrap();
    assert!(containment(pool.prepare_local_home("claude", "a1")));
    assert!(
        !outside.join("a1").exists(),
        "nothing was created through the provider symlink"
    );

    std::fs::create_dir(env.state.join("accounts").join("codex")).unwrap();
    std::os::unix::fs::symlink(&outside, pool.local_home("codex", "a2")).unwrap();
    assert!(containment(pool.prepare_local_home("codex", "a2")));

    let swapped = Env::new("pool-f180-prepare-root");
    std::os::unix::fs::symlink(&outside, swapped.state.join("accounts")).unwrap();
    assert!(matches!(
        AccountPool::new(&swapped.state, Some(&swapped.home), swapped.proxy.clone()),
        Err(AccountError::HomeContainment { .. })
    ));

    let nested = Env::new("pool-f180-live-state");
    let inside_live = nested.home.join(".claude").join("akort-state");
    std::fs::create_dir_all(&inside_live).unwrap();
    let live_pool =
        AccountPool::new(&inside_live, Some(&nested.home), nested.proxy.clone()).unwrap();
    assert!(matches!(
        live_pool.prepare_local_home("claude", "a1"),
        Err(AccountError::LiveHome { .. })
    ));
}

#[tokio::test]
async fn f169_credential_bearing_urls_and_unissued_secret_refs_are_rejected() {
    let env = Env::new("pool-f169");
    let (pool, conn) = (env.pool(), env.open());
    let invalid = |result: Result<AccountSource, AccountError>, want: &str| matches!(result, Err(AccountError::Invalid { field, .. }) if field == want);
    for url in [
        "https://user:sk-live@llm.corp.test",
        "https://llm.corp.test/v1?api_key=sk-live",
        "https://llm.corp.test/v1#token=sk-live",
        "https://llm.corp.test:sk-live-123",
        "https://llm.corp.test:sk-live-123/v1",
        "https://llm.corp.test:99999",
        "https://[::1]:sk-live",
        "ftp://llm.corp.test",
    ] {
        assert!(
            invalid(
                pool.register(&conn, &custom("gw", url, None), NOW).await,
                "base_url"
            ),
            "{url}"
        );
    }
    let other = vault_ref("other");
    for secret in [
        "sk-live-raw",
        "keychain:",
        "keychain:cliproxy/api-key",
        "vault:llm/key",
        &other,
    ] {
        assert!(
            invalid(
                pool.register(
                    &conn,
                    &custom("gw", "https://llm.corp.test", Some(secret)),
                    NOW
                )
                .await,
                "secret_ref"
            ),
            "{secret}"
        );
    }
    let mut raw_proxy = proxy("p1", "org-1", 0);
    raw_proxy.binding = Binding::Cliproxy {
        base_url: "https://proxy.test".into(),
        secret_ref: "sk-ant-raw".into(),
    };
    assert!(invalid(
        pool.register(&conn, &raw_proxy, NOW).await,
        "secret_ref"
    ));
    assert!(accounts::get(&conn, "gw").unwrap().is_none());

    pool.register(&conn, &custom("v6", "http://[::1]:8000/v1", None), NOW)
        .await
        .unwrap();
    let gw = pool
        .register(
            &conn,
            &custom("gw", "https://llm.corp.test", Some(&vault_ref("gw"))),
            NOW,
        )
        .await
        .unwrap();
    assert!(invalid(
        pool.update(
            &conn,
            "gw",
            Binding::Custom {
                base_url: "https://llm.corp.test/?token=sk".into(),
                secret_ref: Some(vault_ref("gw")),
            },
            NOW + 1
        ),
        "base_url"
    ));
    assert_eq!(row(&conn, "gw"), gw);
}

#[tokio::test]
async fn f175_native_and_cliproxy_aliases_are_never_both_enabled() {
    let env = Env::new("pool-f175");
    let (pool, conn) = (env.pool(), env.open());
    pool.register(&conn, &local(&pool, "native", "org-1", 0), NOW)
        .await
        .unwrap();
    match pool.register(&conn, &proxy("alias", "org-1", 1), NOW).await {
        Err(AccountError::AliasConflict {
            provider,
            provider_account_id,
            active_account_id,
        }) => {
            assert_eq!(
                (
                    provider.as_str(),
                    provider_account_id.as_str(),
                    active_account_id.as_str()
                ),
                ("claude", "org-1", "native")
            );
        }
        other => panic!("expected a typed alias conflict, got {other:?}"),
    }
    assert!(accounts::get(&conn, "alias").unwrap().is_none());

    env.proxy.show("other", false);
    pool.register(&conn, &proxy("other", "org-2", 1), NOW)
        .await
        .unwrap();

    accounts::disable(&conn, "native", NOW + 1).unwrap();
    env.proxy.show("alias", false);
    pool.register(&conn, &proxy("alias", "org-1", 1), NOW + 2)
        .await
        .unwrap();
    assert!(matches!(
        pool.enable(&conn, "native", NOW + 3).await,
        Err(AccountError::AliasConflict { active_account_id, .. }) if active_account_id == "alias"
    ));
    assert_eq!(enabled_owners(&conn, "org-1"), 1);
}

#[tokio::test]
async fn an_agent_stays_pinned_and_fails_over_to_a_fresh_session() {
    let env = Env::new("pool-pick");
    let (pool, conn) = (env.pool(), env.open());
    pool.register(&conn, &local(&pool, "a", "org-a", 0), NOW)
        .await
        .unwrap();
    pool.register(&conn, &local(&pool, "b", "org-b", 1), NOW)
        .await
        .unwrap();
    pool.register(&conn, &custom("gw", "https://llm.corp.test", None), NOW)
        .await
        .unwrap();
    let all = |_: &AccountSource| true;

    let assigned = accounts::pick(&conn, "claude", None, all, None).unwrap();
    assert!(matches!(&assigned, PoolDecision::Assign { account } if account.account_id == "a"));

    accounts::set_priority(&conn, "a", 9, NOW + 1).unwrap();
    let stay = accounts::pick(&conn, "claude", Some("a"), all, None).unwrap();
    assert!(
        matches!(&stay, PoolDecision::Stay { account } if account.account_id == "a"),
        "a pinned agent keeps its account for prompt caching: {stay:?}"
    );

    let failover = accounts::pick(
        &conn,
        "claude",
        Some("a"),
        |acct| acct.account_id != "a",
        Some("handoff:agent-1/3".into()),
    )
    .unwrap();
    assert_eq!(
        failover,
        PoolDecision::FreshSession {
            from_account_id: "a".into(),
            account: row(&conn, "b"),
            handoff_artifact_id: Some("handoff:agent-1/3".into()),
        }
    );

    accounts::disable(&conn, "a", NOW + 2).unwrap();
    assert!(matches!(
        accounts::pick(&conn, "claude", Some("a"), all, None).unwrap(),
        PoolDecision::FreshSession { account, .. } if account.account_id == "b"
    ));
    assert!(matches!(
        accounts::pick(&conn, "claude", Some("gw"), all, None).unwrap(),
        PoolDecision::FreshSession { from_account_id, account, .. }
            if from_account_id == "gw" && account.account_id == "b"
    ));
    assert!(matches!(
        accounts::pick(&conn, "claude", Some("b"), |_| false, None),
        Err(AccountError::Exhausted(provider)) if provider == "claude"
    ));
}

#[tokio::test]
async fn a_local_account_fails_over_to_the_next_local_before_cliproxy() {
    let env = Env::new("pool-pick-local-first");
    let (pool, conn) = (env.pool(), env.open());
    pool.register(&conn, &local(&pool, "a", "org-a", 0), NOW)
        .await
        .unwrap();
    env.proxy.show("p", false);
    pool.register(&conn, &proxy("p", "org-p", 1), NOW)
        .await
        .unwrap();
    pool.register(&conn, &local(&pool, "b", "org-b", 2), NOW)
        .await
        .unwrap();
    let not_a = |acct: &AccountSource| acct.account_id != "a";

    assert!(matches!(
        accounts::pick(&conn, "claude", Some("a"), not_a, None).unwrap(),
        PoolDecision::FreshSession { account, .. } if account.account_id == "b"
    ));
    assert!(matches!(
        accounts::pick(&conn, "claude", Some("a"), |acct| acct.account_id == "p", None).unwrap(),
        PoolDecision::FreshSession { account, .. } if account.account_id == "p"
    ));
    assert!(matches!(
        accounts::pick(&conn, "claude", None, not_a, None).unwrap(),
        PoolDecision::Assign { account } if account.account_id == "p"
    ));
}

#[tokio::test]
async fn a_completed_move_survives_a_restart() {
    let env = Env::new("pool-move-restart");
    let locks = AccountLocks::new();
    let attempt = {
        let (pool, conn) = (env.pool(), env.open());
        pool.register(&conn, &local(&pool, "native", "org-1", 0), NOW)
            .await
            .unwrap();
        let pending = pool
            .begin_move(
                &conn,
                fence(&locks, "org-1").await,
                "native",
                &proxy("proxied", "org-1", 0),
                NOW + 1,
            )
            .unwrap();
        assert_eq!(
            enabled_owners(&conn, "org-1"),
            0,
            "the old owner is disabled first"
        );
        env.proxy.show("proxied", false);
        assert_eq!(
            pool.complete_move(&conn, &pending, NOW + 2).await.unwrap(),
            MoveOutcome::Switched
        );
        pending.attempt_id.clone()
    };

    let (pool, conn) = (env.pool(), env.open());
    assert!(pool.recover_moves(&conn, NOW + 3).await.unwrap().is_empty());
    assert_eq!(attempt_outcome(&conn, &attempt), "switched");
    assert!(!row(&conn, "native").enabled);
    let owner = accounts::refresh_owner(&conn, "claude", "org-1")
        .unwrap()
        .unwrap();
    assert_eq!(owner.account_id, "proxied");
    assert_eq!(enabled_owners(&conn, "org-1"), 1);
}

#[tokio::test]
async fn a_move_interrupted_between_phases_rolls_back_on_restart_and_can_retry() {
    let env = Env::new("pool-move-interrupted");
    let locks = AccountLocks::new();
    let attempt = {
        let (pool, conn) = (env.pool(), env.open());
        let native = pool
            .register(&conn, &local(&pool, "native", "org-1", 0), NOW)
            .await
            .unwrap();
        let pending = pool
            .begin_move(
                &conn,
                fence(&locks, "org-1").await,
                "native",
                &proxy("proxied", "org-1", 0),
                NOW + 1,
            )
            .unwrap();
        assert_eq!(
            (
                pending.from_account_id.as_str(),
                pending.to_account_id.as_str()
            ),
            ("native", "proxied")
        );
        assert_eq!(native.generation, row(&conn, "native").generation);
        pending.attempt_id.clone()
    };

    let (pool, conn) = (env.pool(), env.open());
    assert_eq!(
        enabled_owners(&conn, "org-1"),
        0,
        "a crash between phases leaves no owner"
    );
    assert!(matches!(
        accounts::refresh_owner(&conn, "claude", "org-1"),
        Err(AccountError::MoveInProgress { .. })
    ));
    assert!(matches!(
        pool.begin_move(
            &conn,
            fence(&locks, "org-1").await,
            "proxied",
            &local(&pool, "again", "org-1", 0),
            NOW
        ),
        Err(AccountError::MoveInProgress { .. })
    ));
    assert_eq!(
        pool.recover_moves(&conn, NOW + 2).await.unwrap(),
        vec![(attempt.clone(), MoveOutcome::AwaitingQuiescence)],
        "rollback waits until CLIProxy shows the target disabled"
    );
    assert_eq!(
        {
            env.proxy.show("proxied", false);
            pool.recover_moves(&conn, NOW + 3).await.unwrap()
        },
        vec![(attempt.clone(), MoveOutcome::AwaitingQuiescence)]
    );
    assert_eq!(enabled_owners(&conn, "org-1"), 0);
    assert_eq!(
        {
            env.proxy.show("proxied", true);
            pool.recover_moves(&conn, NOW + 3).await.unwrap()
        },
        vec![(attempt.clone(), MoveOutcome::RolledBack)]
    );
    assert!(
        pool.recover_moves(&conn, NOW + 4).await.unwrap().is_empty(),
        "recovery is idempotent"
    );
    assert_eq!(attempt_outcome(&conn, &attempt), "failed");
    assert!(row(&conn, "native").enabled && !row(&conn, "proxied").enabled);
    assert_eq!(
        accounts::refresh_owner(&conn, "claude", "org-1")
            .unwrap()
            .unwrap()
            .account_id,
        "native"
    );

    let retry = pool
        .begin_move(
            &conn,
            fence(&locks, "org-1").await,
            "native",
            &proxy("proxied", "org-1", 0),
            NOW + 5,
        )
        .expect("a rolled-back target id is reusable");
    env.proxy.show("proxied", false);
    assert_eq!(
        pool.complete_move(&conn, &retry, NOW + 6).await.unwrap(),
        MoveOutcome::Switched
    );
    assert_eq!(
        accounts::refresh_owner(&conn, "claude", "org-1")
            .unwrap()
            .unwrap()
            .account_id,
        "proxied"
    );
}

#[tokio::test]
async fn invalid_moves_and_foreign_fences_are_refused_before_any_write() {
    let env = Env::new("pool-move-invalid");
    let (pool, conn) = (env.pool(), env.open());
    let locks = AccountLocks::new();
    pool.register(&conn, &local(&pool, "native", "org-1", 0), NOW)
        .await
        .unwrap();
    let mut cross = proxy("p", "org-1", 0);
    cross.provider = "codex".into();
    let other_upstream = proxy("p", "org-2", 0);
    let mut to_custom = proxy("p", "org-1", 0);
    to_custom.binding = Binding::Custom {
        base_url: "https://llm.corp.test".into(),
        secret_ref: None,
    };
    for target in [
        cross,
        other_upstream,
        to_custom,
        local(&pool, "p", "org-1", 0),
    ] {
        assert!(
            matches!(
                pool.begin_move(&conn, fence(&locks, "org-1").await, "native", &target, NOW),
                Err(AccountError::InvalidMove(_))
            ),
            "{target:?}"
        );
    }
    let foreign = fence(&locks, "org-2").await;
    assert!(matches!(
        pool.begin_move(&conn, foreign, "native", &proxy("p", "org-1", 0), NOW),
        Err(AccountError::FenceMismatch { expected, held })
            if expected == fence_key("claude", "org-1") && held == fence_key("claude", "org-2")
    ));
    assert!(accounts::get(&conn, "p").unwrap().is_none());
    assert!(row(&conn, "native").enabled);
}

#[tokio::test]
async fn a_concurrent_refresh_is_fenced_against_a_move() {
    let env = Env::new("pool-move-fence");
    let (pool, conn) = (env.pool(), env.open());
    let locks = AccountLocks::new();
    let key = fence_key("claude", "org-1");
    pool.register(&conn, &local(&pool, "native", "org-1", 0), NOW)
        .await
        .unwrap();

    let refreshing = locks.lock(&key).await;
    assert!(
        tokio::time::timeout(Duration::ZERO, fence(&locks, "org-1"))
            .await
            .is_err(),
        "a move cannot take the fence while a refresh holds it"
    );
    drop(refreshing);

    conn.execute(
        "INSERT INTO credential_accounts
           (account_key, owner_env_id, owner_epoch, state, refresh_in_progress, updated_at_ms)
         VALUES (?1, 'env-a', 1, 'active', 1, ?2)",
        params![key, NOW],
    )
    .unwrap();
    assert!(matches!(
        pool.begin_move(&conn, fence(&locks, "org-1").await, "native", &proxy("proxied", "org-1", 0), NOW + 1),
        Err(AccountError::RefreshFenced { fence_key }) if fence_key == key
    ));
    assert!(accounts::get(&conn, "proxied").unwrap().is_none());
    assert!(row(&conn, "native").enabled);

    conn.execute(
        "UPDATE credential_accounts SET refresh_in_progress = 0 WHERE account_key = ?1",
        params![key],
    )
    .unwrap();
    let pending = pool
        .begin_move(
            &conn,
            fence(&locks, "org-1").await,
            "native",
            &proxy("proxied", "org-1", 0),
            NOW + 2,
        )
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::ZERO, locks.lock(&key))
            .await
            .is_err(),
        "the mesh refresh lock stays held between the phases"
    );
    assert!(
        matches!(
            accounts::refresh_owner(&conn, "claude", "org-1"),
            Err(AccountError::MoveInProgress { .. })
        ),
        "a refresh between phases finds no owner to refresh as"
    );
    assert!(matches!(
        pool.enable(&conn, "native", NOW + 3).await,
        Err(AccountError::MoveInProgress { .. })
    ));
    assert!(matches!(
        pool.register(&conn, &proxy("sneak", "org-1", 0), NOW + 3)
            .await,
        Err(AccountError::MoveInProgress { .. })
    ));

    conn.execute(
        "UPDATE credential_accounts SET refresh_in_progress = 1 WHERE account_key = ?1",
        params![key],
    )
    .unwrap();
    assert!(matches!(
        pool.complete_move(&conn, &pending, NOW + 4).await,
        Err(AccountError::RefreshFenced { .. })
    ));
    assert_eq!(enabled_owners(&conn, "org-1"), 0);
    assert_eq!(attempt_outcome(&conn, &pending.attempt_id), "pending");

    conn.execute(
        "UPDATE credential_accounts SET refresh_in_progress = 0 WHERE account_key = ?1",
        params![key],
    )
    .unwrap();
    env.proxy.show("proxied", false);
    assert_eq!(
        pool.complete_move(&conn, &pending, NOW + 5).await.unwrap(),
        MoveOutcome::Switched
    );
    drop(pending);
    assert!(
        tokio::time::timeout(Duration::ZERO, locks.lock(&key))
            .await
            .is_ok()
    );
    assert_eq!(enabled_owners(&conn, "org-1"), 1);
}

#[tokio::test]
async fn phase_two_needs_the_old_owner_proven_quiesced() {
    let env = Env::new("pool-move-quiesce");
    let (pool, conn) = (env.pool(), env.open());
    let locks = AccountLocks::new();
    pool.register(&conn, &local(&pool, "native", "org-1", 0), NOW)
        .await
        .unwrap();
    live_session(&conn, "native", "warm");
    let to_proxy = pool
        .begin_move(
            &conn,
            fence(&locks, "org-1").await,
            "native",
            &proxy("proxied", "org-1", 0),
            NOW + 1,
        )
        .unwrap();
    assert!(matches!(
        pool.complete_move(&conn, &to_proxy, NOW + 2).await,
        Err(AccountError::OwnerNotQuiesced { account_id, .. }) if account_id == "native"
    ));
    conn.execute("UPDATE session_handles SET state = 'closed'", [])
        .unwrap();
    env.proxy.show("proxied", false);
    assert_eq!(
        pool.complete_move(&conn, &to_proxy, NOW + 3).await.unwrap(),
        MoveOutcome::Switched
    );
    drop(to_proxy);

    let back = pool
        .begin_move(
            &conn,
            fence(&locks, "org-1").await,
            "proxied",
            &local(&pool, "native2", "org-1", 0),
            NOW + 10_000,
        )
        .unwrap();
    let scripts: [(&str, &str, bool, i64); 5] = [
        (PROXY, "unrelated", true, NOW + 20_000),
        (PROXY, "proxied", true, NOW + 10_000),
        (PROXY, "proxied", false, NOW + 20_000),
        (PROXY, "org-1", true, NOW + 20_000),
        ("https://other.test", "proxied", true, NOW + 20_000),
    ];
    for (base, auth_index, disabled, at) in scripts {
        env.proxy.reset();
        env.proxy.show_at(base, auth_index, disabled);
        assert!(
            matches!(
                pool.complete_move(&conn, &back, at).await,
                Err(AccountError::OwnerNotQuiesced { account_id, .. }) if account_id == "proxied"
            ),
            "{base} {auth_index} disabled={disabled} at {at}"
        );
    }
    assert_eq!(enabled_owners(&conn, "org-1"), 0);
    env.proxy.reset();
    env.proxy.show("proxied", true);
    assert_eq!(
        pool.complete_move(&conn, &back, NOW + 20_000)
            .await
            .unwrap(),
        MoveOutcome::Switched
    );
    let calls = env.proxy.calls();
    assert!(!calls.is_empty());
    assert!(
        calls
            .iter()
            .all(|call| *call == (PROXY.to_owned(), proxy_ref("proxied"))),
        "the pool reads the row's own base with its own secret_ref: {calls:?}"
    );
    assert_eq!(
        accounts::refresh_owner(&conn, "claude", "org-1")
            .unwrap()
            .unwrap()
            .account_id,
        "native2"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_rollback_revalidates_the_old_home_before_reenabling() {
    let env = Env::new("pool-move-rollback-home");
    let (pool, conn) = (env.pool(), env.open());
    let locks = AccountLocks::new();
    pool.register(&conn, &local(&pool, "native", "org-1", 0), NOW)
        .await
        .unwrap();
    let pending = pool
        .begin_move(
            &conn,
            fence(&locks, "org-1").await,
            "native",
            &proxy("proxied", "org-1", 0),
            NOW + 1,
        )
        .unwrap();
    let home = pool.local_home("claude", "native");
    let aside = env.root.join("native-aside");
    std::fs::rename(&home, &aside).unwrap();
    std::os::unix::fs::symlink(env.home.join(".claude"), &home).unwrap();
    env.proxy.show("proxied", true);
    assert!(matches!(
        pool.abort_move(&conn, &pending, NOW + 2).await,
        Err(AccountError::LiveHome { .. } | AccountError::HomeContainment { .. })
    ));
    assert_eq!(enabled_owners(&conn, "org-1"), 0);
    assert_eq!(attempt_outcome(&conn, &pending.attempt_id), "pending");

    std::fs::remove_file(&home).unwrap();
    std::fs::rename(&aside, &home).unwrap();
    assert_eq!(
        pool.abort_move(&conn, &pending, NOW + 3).await.unwrap(),
        MoveOutcome::RolledBack
    );
    assert!(row(&conn, "native").enabled);
}

#[tokio::test]
async fn a_move_token_must_match_its_attempt_and_unchanged_generations() {
    let env = Env::new("pool-move-token");
    let (pool, conn) = (env.pool(), env.open());
    let locks = AccountLocks::new();
    pool.register(&conn, &local(&pool, "native", "org-1", 0), NOW)
        .await
        .unwrap();
    pool.register(&conn, &local(&pool, "bystander", "org-9", 0), NOW)
        .await
        .unwrap();
    accounts::disable(&conn, "bystander", NOW).unwrap();
    let mut pending = pool
        .begin_move(
            &conn,
            fence(&locks, "org-1").await,
            "native",
            &proxy("proxied", "org-1", 0),
            NOW + 1,
        )
        .unwrap();
    env.proxy.show("proxied", true);

    pending.to_account_id = "bystander".into();
    assert!(matches!(
        pool.complete_move(&conn, &pending, NOW + 2).await,
        Err(AccountError::MoveTokenMismatch(_))
    ));
    assert!(matches!(
        pool.abort_move(&conn, &pending, NOW + 2).await,
        Err(AccountError::MoveTokenMismatch(_))
    ));
    assert!(!row(&conn, "bystander").enabled);
    pending.to_account_id = "proxied".into();

    conn.execute(
        "UPDATE account_sources SET base_url = 'https://proxy2.test', generation = generation + 1
         WHERE account_id = 'proxied'",
        [],
    )
    .unwrap();
    assert!(matches!(
        pool.complete_move(&conn, &pending, NOW + 4).await,
        Err(AccountError::MoveTokenMismatch(_))
    ));
    assert!(matches!(
        pool.abort_move(&conn, &pending, NOW + 4).await,
        Err(AccountError::MoveTokenMismatch(_))
    ));
    assert_eq!(enabled_owners(&conn, "org-1"), 0);
    assert_eq!(attempt_outcome(&conn, &pending.attempt_id), "pending");
}

#[tokio::test]
async fn a_cliproxy_source_returns_only_on_a_fresh_enabled_read() {
    let env = Env::new("pool-move-proxy-rollback");
    let (pool, conn) = (env.pool(), env.open());
    let locks = AccountLocks::new();
    env.proxy.show("proxied", false);
    pool.register(&conn, &proxy("proxied", "org-1", 0), NOW)
        .await
        .unwrap();
    let pending = pool
        .begin_move(
            &conn,
            fence(&locks, "org-1").await,
            "proxied",
            &local(&pool, "native", "org-1", 0),
            NOW + 1,
        )
        .unwrap();
    env.proxy.show("proxied", false);
    assert_eq!(
        pool.abort_move(&conn, &pending, NOW + 1).await.unwrap(),
        MoveOutcome::RolledBackWithoutOwner,
        "a read begun when the move began is no proof"
    );
    drop(pending);
    assert_eq!(enabled_owners(&conn, "org-1"), 0);
    assert!(
        accounts::refresh_owner(&conn, "claude", "org-1")
            .unwrap()
            .is_none()
    );

    let scripts: [(&str, &str, bool); 4] = [
        (PROXY, "unrelated", false),
        (PROXY, "proxied", true),
        (PROXY, "org-1", false),
        ("https://other.test", "proxied", false),
    ];
    for (base, auth_index, disabled) in scripts {
        env.proxy.reset();
        env.proxy.show_at(base, auth_index, disabled);
        assert!(
            matches!(
                pool.enable(&conn, "proxied", NOW + 5).await,
                Err(AccountError::RemoteNotEnabled { .. })
            ),
            "{base} {auth_index} disabled={disabled}"
        );
    }
    assert!(!row(&conn, "proxied").enabled);
    env.proxy.reset();
    env.proxy.show("proxied", false);
    pool.enable(&conn, "proxied", NOW + 5).await.unwrap();

    let again = pool
        .begin_move(
            &conn,
            fence(&locks, "org-1").await,
            "proxied",
            &local(&pool, "native", "org-1", 0),
            NOW + 10,
        )
        .unwrap();
    assert_eq!(
        pool.abort_move(&conn, &again, NOW + 11).await.unwrap(),
        MoveOutcome::RolledBack
    );
    assert!(row(&conn, "proxied").enabled && !row(&conn, "native").enabled);
}

#[tokio::test]
async fn f180_a_swapped_parent_directory_is_caught_by_its_pinned_identity() {
    let env = Env::new("pool-f180-pins");
    let (pool, conn) = (env.pool(), env.open());
    let home = pool.prepare_local_home("claude", "a1").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for level in [
            env.state.join("accounts"),
            env.state.join("accounts").join("claude"),
            home.clone(),
        ] {
            let mode = std::fs::metadata(&level).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{level:?}");
        }
    }

    let provider = env.state.join("accounts").join("claude");
    std::fs::rename(&provider, env.root.join("claude-old")).unwrap();
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&home).unwrap();
    assert!(matches!(
        pool.register(&conn, &local_at("a1", "org-1", home.clone()), NOW)
            .await,
        Err(AccountError::HomeContainment { .. })
    ));
    assert!(matches!(
        pool.prepare_local_home("claude", "a1"),
        Err(AccountError::HomeContainment { .. })
    ));
    assert!(accounts::get(&conn, "a1").unwrap().is_none());
}

#[tokio::test]
async fn the_pool_reads_the_rows_own_full_base_strictly_after_the_move() {
    let env = Env::new("pool-proof-identity");
    let (pool, conn) = (env.pool(), env.open());
    let locks = AccountLocks::new();
    let base = "https://proxy.test/proxy-a";
    let mut routed = proxy("proxied", "org-1", 0);
    routed.binding = Binding::Cliproxy {
        base_url: base.into(),
        secret_ref: proxy_ref("proxied"),
    };
    env.proxy.show_at(base, "proxied", false);
    pool.register(&conn, &routed, NOW).await.unwrap();
    let pending = pool
        .begin_move(
            &conn,
            fence(&locks, "org-1").await,
            "proxied",
            &local(&pool, "native", "org-1", 0),
            NOW + 1,
        )
        .unwrap();
    let started = NOW + 1;
    for (shown_at, at) in [
        ("https://proxy.test/proxy-b", started + 1),
        (PROXY, started + 1),
        (base, started),
        (base, started - 1),
    ] {
        env.proxy.reset();
        env.proxy.show_at(shown_at, "proxied", true);
        assert!(
            matches!(
                pool.complete_move(&conn, &pending, at).await,
                Err(AccountError::OwnerNotQuiesced { .. })
            ),
            "{shown_at} at {at}"
        );
    }
    env.proxy.reset();
    env.proxy.show_at(base, "proxied", true);
    assert_eq!(
        pool.complete_move(&conn, &pending, started + 1)
            .await
            .unwrap(),
        MoveOutcome::Switched
    );
    drop(pending);
    assert!(env.proxy.calls().iter().all(|(read, _)| read == base));

    accounts::disable(&conn, "native", NOW + 10).unwrap();
    env.proxy.show_at(base, "proxied", false);
    pool.enable(&conn, "proxied", NOW + 11).await.unwrap();
}

#[tokio::test]
async fn accounts_in_a_pending_move_are_frozen_and_recovery_uses_the_original_binding() {
    let env = Env::new("pool-move-frozen");
    let locks = AccountLocks::new();
    let attempt = {
        let (pool, conn) = (env.pool(), env.open());
        pool.register(&conn, &local(&pool, "native", "org-1", 0), NOW)
            .await
            .unwrap();
        let pending = pool
            .begin_move(
                &conn,
                fence(&locks, "org-1").await,
                "native",
                &proxy("proxied", "org-1", 0),
                NOW + 1,
            )
            .unwrap();
        let rebind = Binding::Cliproxy {
            base_url: "https://proxy2.test".into(),
            secret_ref: proxy_ref("proxied"),
        };
        let frozen = |result: Result<AccountSource, AccountError>| {
            matches!(result, Err(AccountError::MoveInProgress { .. }))
        };
        assert!(frozen(pool.update(&conn, "proxied", rebind, NOW + 2)));
        assert!(frozen(accounts::disable(&conn, "proxied", NOW + 2)));
        assert!(frozen(accounts::set_priority(&conn, "proxied", 7, NOW + 2)));
        assert!(frozen(accounts::disable(&conn, "native", NOW + 2)));
        assert!(frozen(accounts::set_priority(&conn, "native", 7, NOW + 2)));
        assert!(frozen(pool.update(
            &conn,
            "native",
            Binding::Local {
                home_path: pool.local_home("claude", "native")
            },
            NOW + 2
        )));
        assert!(frozen(pool.enable(&conn, "proxied", NOW + 2).await));
        pending.attempt_id.clone()
    };

    let (pool, conn) = (env.pool(), env.open());
    let staged = row(&conn, "proxied");
    assert!(matches!(
        &staged.binding,
        Binding::Cliproxy { base_url, .. } if base_url == PROXY
    ));
    assert_eq!((staged.priority, staged.generation), (0, 1));
    env.proxy.show_at("https://proxy2.test", "proxied", true);
    assert_eq!(
        pool.recover_moves(&conn, NOW + 3).await.unwrap(),
        vec![(attempt.clone(), MoveOutcome::AwaitingQuiescence)],
        "recovery proves the original binding, not a rebind"
    );
    env.proxy.show("proxied", true);
    assert_eq!(
        pool.recover_moves(&conn, NOW + 4).await.unwrap(),
        vec![(attempt, MoveOutcome::RolledBack)]
    );
    accounts::set_priority(&conn, "proxied", 7, NOW + 5).unwrap();
    assert!(row(&conn, "native").enabled);
}

#[tokio::test]
async fn f309_a_disabled_proxy_row_still_enabled_upstream_blocks_its_native_alias() {
    let env = Env::new("pool-f309-alias");
    let (pool, conn) = (env.pool(), env.open());
    let locks = AccountLocks::new();
    pool.register(&conn, &local(&pool, "native", "org-1", 0), NOW)
        .await
        .unwrap();
    let pending = pool
        .begin_move(
            &conn,
            fence(&locks, "org-1").await,
            "native",
            &proxy("proxied", "org-1", 0),
            NOW + 1,
        )
        .unwrap();
    env.proxy.show("proxied", false);
    assert_eq!(
        pool.complete_move(&conn, &pending, NOW + 2).await.unwrap(),
        MoveOutcome::Switched
    );
    drop(pending);

    accounts::disable(&conn, "proxied", NOW + 3).unwrap();
    env.proxy.show("proxied", false);
    assert!(matches!(
        pool.enable(&conn, "native", NOW + 4).await,
        Err(AccountError::OwnerNotQuiesced { account_id, .. }) if account_id == "proxied"
    ));
    assert!(matches!(
        pool.register(&conn, &local(&pool, "native-b", "org-1", 0), NOW + 4).await,
        Err(AccountError::OwnerNotQuiesced { account_id, .. }) if account_id == "proxied"
    ));
    env.proxy.reset();
    assert!(
        matches!(
            pool.enable(&conn, "native", NOW + 4).await,
            Err(AccountError::OwnerNotQuiesced { .. })
        ),
        "an unlisted auth_index is no proof"
    );
    assert_eq!(enabled_owners(&conn, "org-1"), 0);

    env.proxy.show("proxied", true);
    pool.enable(&conn, "native", NOW + 5).await.unwrap();
    assert_eq!(
        accounts::refresh_owner(&conn, "claude", "org-1")
            .unwrap()
            .unwrap()
            .account_id,
        "native"
    );
}

#[tokio::test]
async fn f309_a_cliproxy_base_is_fixed_once_bound() {
    let env = Env::new("pool-f309-bind");
    let (pool, conn) = (env.pool(), env.open());
    let locks = AccountLocks::new();
    env.proxy.show("p", false);
    let p = pool
        .register(&conn, &proxy("p", "org-2", 0), NOW)
        .await
        .unwrap();
    let fixed = |result: Result<AccountSource, AccountError>| {
        matches!(
            result,
            Err(AccountError::Invalid {
                field: "base_url",
                ..
            })
        )
    };
    for base in ["https://proxy2.test", "https://proxy.test/gw"] {
        let rebind = Binding::Cliproxy {
            base_url: base.into(),
            secret_ref: proxy_ref("p"),
        };
        assert!(fixed(pool.update(&conn, "p", rebind, NOW + 1)), "{base}");
    }
    assert_eq!(row(&conn, "p"), p);
    let rekeyed = pool
        .update(
            &conn,
            "p",
            Binding::Cliproxy {
                base_url: PROXY.into(),
                secret_ref: account_secret_ref(SecretScheme::Vault, "claude", "p"),
            },
            NOW + 2,
        )
        .unwrap();
    assert_eq!(rekeyed.generation, p.generation + 1);

    pool.register(&conn, &local(&pool, "native", "org-3", 0), NOW)
        .await
        .unwrap();
    let pending = pool
        .begin_move(
            &conn,
            fence(&locks, "org-3").await,
            "native",
            &proxy("q", "org-3", 0),
            NOW + 3,
        )
        .unwrap();
    env.proxy.show("q", true);
    assert_eq!(
        pool.abort_move(&conn, &pending, NOW + 4).await.unwrap(),
        MoveOutcome::RolledBack
    );
    drop(pending);
    let mut elsewhere = proxy("q", "org-3", 0);
    elsewhere.binding = Binding::Cliproxy {
        base_url: "https://proxy2.test".into(),
        secret_ref: proxy_ref("q"),
    };
    assert!(matches!(
        pool.begin_move(
            &conn,
            fence(&locks, "org-3").await,
            "native",
            &elsewhere,
            NOW + 5
        ),
        Err(AccountError::Invalid {
            field: "base_url",
            ..
        })
    ));
    assert!(row(&conn, "native").enabled);
    assert!(matches!(
        &row(&conn, "q").binding,
        Binding::Cliproxy { base_url, .. } if base_url == PROXY
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn f311_a_dangling_live_home_symlink_target_is_never_prepared() {
    let env = Env::new("pool-f311");
    let state = env.state.canonicalize().unwrap();
    let claude_target = state.join("accounts").join("claude").join("a1");
    std::fs::remove_dir(env.home.join(".claude")).unwrap();
    std::os::unix::fs::symlink(&claude_target, env.home.join(".claude")).unwrap();
    std::fs::remove_dir(env.home.join(".codex")).unwrap();
    std::os::unix::fs::symlink("../state/./accounts/codex", env.home.join(".codex")).unwrap();
    assert!(!claude_target.exists() && !state.join("accounts").join("codex").exists());

    let pool = env.pool();
    assert!(matches!(
        pool.prepare_local_home("claude", "a1"),
        Err(AccountError::LiveHome { .. })
    ));
    assert!(
        !claude_target.exists(),
        "nothing was created at the live target"
    );
    assert!(matches!(
        pool.prepare_local_home("codex", "c1"),
        Err(AccountError::LiveHome { .. })
    ));
    assert!(!state.join("accounts").join("codex").join("c1").exists());
    pool.prepare_local_home("claude", "a2")
        .expect("a sibling of the live target is fine");
}

// ---- CLIProxy integration tests: reserved for the lead once routing/cliproxy.rs lands ----

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use zeroize::Zeroizing;

const MGMT_KEY: &str = "mgmt-key-7f3a9c1e-do-not-leak";

const AUTH_FILES: &str = r#"{"files":[
  {"auth_index":"idx-a","provider":"claude","type":"claude","email":"a@example.com","status":"active",
   "quota":{"signals":{
     "5h":{"Utilization":0.42,"Reset":4000000000,"Status":"allowed","Overage-Status":"rejected"},
     "7d":{"Utilization":0.91,"Reset":4000600000,"Status":"allowed_warning","Overage-Status":"allowed"}}}},
  {"auth_index":"idx-b","provider":"claude","type":"claude","label":"work",
   "cooldowns":[{"scope":"model:opus","reason":"rate_limit","retry_at":4000000000,"remaining_seconds":120.5}]}
]}"#;

struct Stub {
    base: String,
    requests: Arc<Mutex<Vec<String>>>,
}

async fn stub(status: u16, body: String) -> Stub {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let log = requests.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let (log, body) = (log.clone(), body.clone());
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    match socket.read(&mut byte).await {
                        Ok(1) => head.push(byte[0]),
                        _ => return,
                    }
                }
                log.lock().push(String::from_utf8_lossy(&head).into_owned());
                let response = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    Stub { base, requests }
}

async fn counting_stub(hits: Arc<AtomicUsize>, body: String) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            hits.fetch_add(1, Ordering::SeqCst);
            let body = body.clone();
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    match socket.read(&mut byte).await {
                        Ok(1) => head.push(byte[0]),
                        _ => return,
                    }
                }
                let response = format!(
                    "HTTP/1.1 200 X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    base
}

fn client(base: &str, limits: CliProxyLimits) -> CliProxyClient {
    CliProxyClient::new(base, Zeroizing::new(MGMT_KEY.to_owned()), limits).expect("client")
}

#[tokio::test]
async fn cliproxy_parses_quota_signals_and_cooldowns_from_a_realistic_payload() {
    let stub = stub(200, AUTH_FILES.into()).await;
    let snapshot = client(&stub.base, CliProxyLimits::default())
        .fetch_auth_files(NOW)
        .await
        .expect("fetch");
    assert_eq!(snapshot.files.len(), 2);

    let a = &snapshot.files[0];
    assert_eq!(a.account_label(), "a@example.com");
    assert!(a.cooldowns.is_empty() && !a.is_disabled());
    let signals = a.quota.as_ref().unwrap().signals.as_ref().unwrap();
    let five = signals.five_hour.as_ref().unwrap();
    assert_eq!(five.utilization, Some(0.42));
    assert_eq!(five.reset, Some(EpochSecs(4_000_000_000)));
    assert_eq!(five.status.as_deref(), Some("allowed"));
    assert_eq!(five.overage_status.as_deref(), Some("rejected"));
    let seven = signals.seven_day.as_ref().unwrap();
    assert_eq!(seven.utilization, Some(0.91));
    assert_eq!(seven.reset, Some(EpochSecs(4_000_600_000)));
    assert_eq!(seven.status.as_deref(), Some("allowed_warning"));
    assert_eq!(seven.overage_status.as_deref(), Some("allowed"));

    let b = &snapshot.files[1];
    assert_eq!(b.account_label(), "work");
    assert!(b.quota.is_none());
    let cooldown = &b.cooldowns[0];
    assert_eq!(cooldown.scope.as_deref(), Some("model:opus"));
    assert_eq!(cooldown.reason.as_deref(), Some("rate_limit"));
    assert_eq!(cooldown.retry_at, Some(EpochSecs(4_000_000_000)));
    assert_eq!(cooldown.remaining_seconds, Some(120.5));
}

#[tokio::test]
async fn cliproxy_is_passive_only_one_get_with_akorts_own_user_agent() {
    let stub = stub(200, AUTH_FILES.into()).await;
    client(&stub.base, CliProxyLimits::default())
        .fetch_auth_files(NOW)
        .await
        .expect("fetch");

    let requests = stub.requests.lock().clone();
    assert_eq!(requests.len(), 1, "exactly one request: {requests:?}");
    let head = &requests[0];
    let request_line = head.lines().next().unwrap();
    assert_eq!(
        request_line,
        format!("GET {MANAGEMENT_AUTH_FILES_PATH} HTTP/1.1")
    );
    let lowered = head.to_ascii_lowercase();
    assert!(!lowered.contains("api-call"));
    assert!(!lowered.contains("post "));
    let user_agent = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("user-agent")
                .then(|| value.trim().to_ascii_lowercase())
        })
        .expect("user-agent header");
    assert!(user_agent.starts_with("akort/"), "{user_agent}");
    for foreign in ["claude-cli", "claude-code", "anthropic", "openai", "codex"] {
        assert!(
            !user_agent.contains(foreign),
            "{user_agent} mimics {foreign}"
        );
    }
}

#[tokio::test]
async fn cliproxy_all_in_cooldown_flips_at_retry_at() {
    let body = r#"[
      {"auth_index":"a","provider":"claude","cooldowns":[{"scope":"all","retry_at":4000000000}]},
      {"auth_index":"b","provider":"claude","cooldowns":[{"scope":"all","retry_at":4000000100}]},
      {"auth_index":"c","provider":"claude","disabled":true},
      {"auth_index":"d","provider":"codex"}
    ]"#;
    let stub = stub(200, body.into()).await;
    let snapshot = client(&stub.base, CliProxyLimits::default())
        .fetch_auth_files(NOW)
        .await
        .expect("fetch");
    assert!(snapshot.all_in_cooldown("claude", 3_999_999_999));
    assert!(!snapshot.all_in_cooldown("claude", 4_000_000_000));
    assert!(!snapshot.all_in_cooldown("claude", 4_000_000_100));
    assert!(!snapshot.all_in_cooldown("codex", 3_999_999_999));
    assert!(!snapshot.all_in_cooldown("gemini", 3_999_999_999));
}

#[tokio::test]
async fn cliproxy_view_cannot_create_a_second_active_owner() {
    let env = Env::new("pool-cliproxy-alias");
    let (pool, conn) = (env.pool(), env.open());
    pool.register(&conn, &local(&pool, "native", "org-cp", 0), NOW)
        .await
        .unwrap();
    assert!(matches!(
        pool.register(&conn, &proxy("via-proxy", "org-cp", 1), NOW).await,
        Err(AccountError::AliasConflict { ref active_account_id, .. }) if active_account_id == "native"
    ));
    assert!(accounts::get(&conn, "via-proxy").unwrap().is_none());
    assert_eq!(enabled_owners(&conn, "org-cp"), 1);
}

#[tokio::test]
async fn cliproxy_management_key_never_appears_in_debug_or_errors() {
    let ok = stub(200, AUTH_FILES.into()).await;
    let c = client(&ok.base, CliProxyLimits::default());
    let snapshot = c.fetch_auth_files(NOW).await.expect("fetch");
    for text in [
        format!("{c:?}"),
        format!("{c:#?}"),
        format!("{:?}", c.endpoint()),
        format!("{snapshot:?}"),
    ] {
        assert!(!text.contains(MGMT_KEY), "{text}");
    }

    let echo = format!("denied for Bearer {MGMT_KEY}");
    let bad = stub(401, echo.clone()).await;
    let error = client(&bad.base, CliProxyLimits::default())
        .fetch_auth_files(NOW)
        .await
        .unwrap_err();
    assert_eq!(error, CliProxyError::Status(401));

    let big = stub(
        200,
        format!(
            "{{\"files\":[],\"pad\":\"{MGMT_KEY}{}\"}}",
            "x".repeat(4096)
        ),
    )
    .await;
    let limits = CliProxyLimits {
        max_body_bytes: 256,
        ..CliProxyLimits::default()
    };
    let oversized = client(&big.base, limits)
        .fetch_auth_files(NOW)
        .await
        .unwrap_err();
    assert_eq!(oversized, CliProxyError::BodyTooLarge { limit: 256 });

    let garbage = stub(200, format!("{{\"files\":\"{MGMT_KEY}\"}}")).await;
    let invalid = client(&garbage.base, CliProxyLimits::default())
        .fetch_auth_files(NOW)
        .await
        .unwrap_err();
    assert_eq!(invalid, CliProxyError::InvalidResponse);

    for error in [error, oversized, invalid] {
        for text in [format!("{error}"), format!("{error:?}")] {
            assert!(
                !text.contains(MGMT_KEY) && !text.contains("denied"),
                "{text}"
            );
        }
    }
}

#[tokio::test]
async fn f320_a_proxy_reenabled_before_commit_is_caught_by_the_post_commit_read() {
    for (label, then) in [("enabled", Some(false)), ("unreadable", None)] {
        let env = Env::new(&format!("pool-f320-{label}"));
        let (pool, conn) = (env.pool(), env.open());
        let locks = AccountLocks::new();
        env.proxy.show("proxied", false);
        pool.register(&conn, &proxy("proxied", "org-1", 0), NOW)
            .await
            .unwrap();
        let pending = pool
            .begin_move(
                &conn,
                fence(&locks, "org-1").await,
                "proxied",
                &local(&pool, "native", "org-1", 0),
                NOW + 1,
            )
            .unwrap();
        env.proxy.show("proxied", true);
        let served = env.proxy.calls().len();
        env.proxy.after_calls(served + 1, "proxied", then);
        assert!(
            matches!(
                pool.complete_move(&conn, &pending, NOW + 2).await,
                Err(AccountError::UpstreamReactivated { account_id }) if account_id == "proxied"
            ),
            "{label}"
        );
        assert_eq!(
            env.proxy.calls().len(),
            served + 2,
            "one read before, one after commit"
        );
        assert_eq!(enabled_owners(&conn, "org-1"), 0, "{label}");
        assert_eq!(attempt_outcome(&conn, &pending.attempt_id), "failed");
        assert!(pool.recover_moves(&conn, NOW + 3).await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn f320_recovery_verifies_a_switch_a_crash_left_unverified() {
    let env = Env::new("pool-f320-recover");
    let (pool, conn) = (env.pool(), env.open());
    let locks = AccountLocks::new();
    env.proxy.show("proxied", false);
    pool.register(&conn, &proxy("proxied", "org-1", 0), NOW)
        .await
        .unwrap();
    let pending = pool
        .begin_move(
            &conn,
            fence(&locks, "org-1").await,
            "proxied",
            &local(&pool, "native", "org-1", 0),
            NOW + 1,
        )
        .unwrap();
    let attempt = pending.attempt_id.clone();
    drop(pending);
    conn.execute(
        "UPDATE account_sources SET enabled = 1 WHERE account_id = 'native'",
        [],
    )
    .unwrap();
    env.proxy.show("proxied", false);
    assert_eq!(
        pool.recover_moves(&conn, NOW + 2).await.unwrap(),
        vec![(attempt.clone(), MoveOutcome::UpstreamReactivated)]
    );
    assert_eq!(enabled_owners(&conn, "org-1"), 0);
    assert_eq!(attempt_outcome(&conn, &attempt), "failed");
}

#[tokio::test]
async fn f293_an_unreadable_proxy_is_never_published_enabled() {
    let env = Env::new("pool-f293");
    let (pool, conn) = (env.pool(), env.open());
    let locks = AccountLocks::new();
    env.proxy.fail_at(PROXY);
    assert!(matches!(
        pool.register(&conn, &proxy("p", "org-2", 0), NOW).await,
        Err(AccountError::RemoteNotEnabled { .. })
    ));
    env.proxy.reset();
    assert!(
        matches!(
            pool.register(&conn, &proxy("p", "org-2", 0), NOW).await,
            Err(AccountError::RemoteNotEnabled { .. })
        ),
        "an unlisted auth_index is not enabled"
    );
    assert!(accounts::get(&conn, "p").unwrap().is_none());

    pool.register(&conn, &local(&pool, "native", "org-1", 0), NOW)
        .await
        .unwrap();
    let pending = pool
        .begin_move(
            &conn,
            fence(&locks, "org-1").await,
            "native",
            &proxy("proxied", "org-1", 0),
            NOW + 1,
        )
        .unwrap();
    env.proxy.fail_at(PROXY);
    assert!(matches!(
        pool.complete_move(&conn, &pending, NOW + 2).await,
        Err(AccountError::RemoteNotEnabled { .. })
    ));
    assert_eq!(enabled_owners(&conn, "org-1"), 0);
    assert_eq!(attempt_outcome(&conn, &pending.attempt_id), "pending");
    env.proxy.reset();
    env.proxy.show("proxied", false);
    assert_eq!(
        pool.complete_move(&conn, &pending, NOW + 3).await.unwrap(),
        MoveOutcome::Switched
    );
}

#[cfg(unix)]
#[tokio::test]
async fn f311_a_live_home_through_a_symlinked_parent_or_chain_is_resolved() {
    let env = Env::new("pool-f311-chain");
    let alias = env.root.join("state-alias");
    std::os::unix::fs::symlink(&env.state, &alias).unwrap();
    std::fs::remove_dir(env.home.join(".claude")).unwrap();
    std::os::unix::fs::symlink(
        alias.join("accounts").join("claude").join("a1"),
        env.home.join(".claude"),
    )
    .unwrap();
    let hop = env.root.join("hop");
    std::os::unix::fs::symlink(alias.join("accounts").join("codex"), &hop).unwrap();
    std::fs::remove_dir(env.home.join(".codex")).unwrap();
    std::os::unix::fs::symlink(&hop, env.home.join(".codex")).unwrap();

    let pool = env.pool();
    let state = env.state.canonicalize().unwrap();
    assert!(matches!(
        pool.prepare_local_home("claude", "a1"),
        Err(AccountError::LiveHome { .. })
    ));
    assert!(!state.join("accounts/claude/a1").exists());
    assert!(matches!(
        pool.prepare_local_home("codex", "c1"),
        Err(AccountError::LiveHome { .. })
    ));
    pool.prepare_local_home("claude", "a2").unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn f311_a_dangling_intermediate_link_is_caught_by_inode_identity() {
    let env = Env::new("pool-f311-inode");
    let state = env.state.canonicalize().unwrap();
    let alias = env.root.join("alias");
    std::os::unix::fs::symlink(state.join("accounts").join("claude"), &alias).unwrap();
    std::fs::remove_dir(env.home.join(".claude")).unwrap();
    std::os::unix::fs::symlink(alias.join("a1"), env.home.join(".claude")).unwrap();
    let pool = env.pool();
    assert!(matches!(
        pool.prepare_local_home("claude", "a1"),
        Err(AccountError::LiveHome { .. })
    ));
    assert!(
        !state.join("accounts/claude/a1").exists(),
        "the create was undone"
    );
    assert!(
        matches!(
            pool.prepare_local_home("claude", "a1"),
            Err(AccountError::LiveHome { .. })
        ),
        "a retry is refused the same way, not by a stale pin"
    );

    let conn = env.open();
    let a2 = local(&pool, "a2", "org-2", 0);
    pool.register(&conn, &a2, NOW).await.unwrap();
    accounts::disable(&conn, "a2", NOW + 1).unwrap();
    std::fs::remove_dir(env.home.join(".codex")).unwrap();
    std::os::unix::fs::symlink(alias.join("a2"), env.home.join(".codex")).unwrap();
    assert!(matches!(
        pool.enable(&conn, "a2", NOW + 2).await,
        Err(AccountError::LiveHome { .. })
    ));
    assert!(matches!(
        pool.register(
            &conn,
            &local_at("a3", "org-3", pool.local_home("claude", "a2")),
            NOW + 2
        )
        .await,
        Err(AccountError::LiveHome { .. } | AccountError::HomeContainment { .. })
    ));
    assert!(!row(&conn, "a2").enabled);
}

#[tokio::test]
async fn f327_pick_never_routes_to_an_account_a_pending_move_names() {
    let env = Env::new("pool-f327");
    let (pool, conn) = (env.pool(), env.open());
    let locks = AccountLocks::new();
    env.proxy.show("proxied", false);
    pool.register(&conn, &proxy("proxied", "org-1", 0), NOW)
        .await
        .unwrap();
    pool.register(&conn, &local(&pool, "other", "org-9", 5), NOW)
        .await
        .unwrap();
    let pending = pool
        .begin_move(
            &conn,
            fence(&locks, "org-1").await,
            "proxied",
            &local(&pool, "native", "org-1", 0),
            NOW + 1,
        )
        .unwrap();
    env.proxy.show("proxied", true);
    let db = env.state.join("akort.sqlite");
    let seen = Arc::new(Mutex::new(None));
    let slot = seen.clone();
    let served = env.proxy.calls().len();
    env.proxy.on_call(served + 1, move || {
        let side = Connection::open(&db).unwrap();
        assert!(accounts::get(&side, "native").unwrap().unwrap().enabled);
        *slot.lock() = Some(accounts::pick(&side, "claude", None, |_| true, None).unwrap());
    });
    assert_eq!(
        pool.complete_move(&conn, &pending, NOW + 2).await.unwrap(),
        MoveOutcome::Switched
    );
    assert!(
        matches!(seen.lock().take(), Some(PoolDecision::Assign { account }) if account.account_id == "other"),
        "the provisional target is not routable while the second read is in flight"
    );
    drop(pending);

    let again = pool
        .begin_move(
            &conn,
            fence(&locks, "org-1").await,
            "native",
            &proxy("proxied", "org-1", 0),
            NOW + 3,
        )
        .unwrap();
    conn.execute(
        "UPDATE account_sources SET enabled = 1 WHERE account_id = 'proxied'",
        [],
    )
    .unwrap();
    for pinned in [None, Some("proxied"), Some("native")] {
        let decision = accounts::pick(&conn, "claude", pinned, |_| true, None).unwrap();
        let chosen = match &decision {
            PoolDecision::Stay { account }
            | PoolDecision::Assign { account }
            | PoolDecision::FreshSession { account, .. } => account.account_id.as_str(),
        };
        assert_eq!(chosen, "other", "{pinned:?}: {decision:?}");
    }
    drop(again);
}

#[tokio::test]
async fn f325_recovery_switches_only_onto_an_available_target() {
    let env = Env::new("pool-f325");
    let locks = AccountLocks::new();
    let (pool, conn) = (env.pool(), env.open());
    pool.register(&conn, &local(&pool, "native", "org-1", 0), NOW)
        .await
        .unwrap();
    let pending = pool
        .begin_move(
            &conn,
            fence(&locks, "org-1").await,
            "native",
            &proxy("proxied", "org-1", 0),
            NOW + 1,
        )
        .unwrap();
    let attempt = pending.attempt_id.clone();
    drop(pending);
    conn.execute(
        "UPDATE account_sources SET enabled = 1 WHERE account_id = 'proxied'",
        [],
    )
    .unwrap();

    env.proxy.fail_at(PROXY);
    assert_eq!(
        pool.recover_moves(&conn, NOW + 2).await.unwrap(),
        vec![(attempt.clone(), MoveOutcome::AwaitingQuiescence)],
        "an unreadable target is neither switched to nor rolled back"
    );
    assert_eq!(attempt_outcome(&conn, &attempt), "pending");
    env.proxy.reset();
    env.proxy.show("proxied", true);
    assert_eq!(
        pool.recover_moves(&conn, NOW + 3).await.unwrap(),
        vec![(attempt.clone(), MoveOutcome::RolledBack)]
    );
    assert!(row(&conn, "native").enabled && !row(&conn, "proxied").enabled);
}

#[tokio::test]
async fn f326_a_completion_racing_a_finalized_abort_fails() {
    let env = Env::new("pool-f326");
    let (pool, conn) = (env.pool(), env.open());
    let locks = AccountLocks::new();
    pool.register(&conn, &local(&pool, "native", "org-1", 0), NOW)
        .await
        .unwrap();
    let pending = pool
        .begin_move(
            &conn,
            fence(&locks, "org-1").await,
            "native",
            &proxy("proxied", "org-1", 0),
            NOW + 1,
        )
        .unwrap();
    env.proxy.show("proxied", false);
    let db = env.state.join("akort.sqlite");
    let attempt = pending.attempt_id.clone();
    let served = env.proxy.calls().len();
    env.proxy.on_call(served + 1, move || {
        let side = Connection::open(&db).unwrap();
        side.execute_batch(&format!(
            "UPDATE account_sources SET enabled = 0 WHERE account_id = 'proxied';
             UPDATE account_sources SET enabled = 1 WHERE account_id = 'native';
             UPDATE rotation_attempts SET outcome = 'failed', finished_at_ms = 1 WHERE attempt_id = '{attempt}';"
        ))
        .unwrap();
    });
    assert!(matches!(
        pool.complete_move(&conn, &pending, NOW + 2).await,
        Err(AccountError::MoveTokenMismatch(_) | AccountError::InvalidMove(_))
    ));
    assert_eq!(attempt_outcome(&conn, &pending.attempt_id), "failed");
    assert!(row(&conn, "native").enabled && !row(&conn, "proxied").enabled);
    assert_eq!(enabled_owners(&conn, "org-1"), 1);
}

// ---- Wave 2B integration suite: durable fences, boot recovery, pins, live-home overlap, secrets, failover ----

fn daemon_db(daemon: &AkortDaemon) -> Connection {
    let conn = Connection::open(daemon.database_path()).expect("open daemon db");
    conn.busy_timeout(Duration::from_secs(5))
        .expect("busy timeout");
    conn
}

/// The variable that points the provider's CLI at an account home.
fn home_variable(provider: &str) -> &'static str {
    let port = account_port();
    match port.catalog().by_account(provider).expect("installed").home {
        HomeContract::Env(name) => name,
        other => panic!("{provider} takes its home as {other:?}"),
    }
}

fn open_pool_daemon(env: &Env, provider_vault: &Arc<MemoryVault>) -> Arc<AkortDaemon> {
    let vault: Arc<dyn SecretVault> = provider_vault.clone();
    let at = chrono::DateTime::from_timestamp_millis(NOW + 1_000_000).expect("test clock");
    AkortDaemon::open(
        DaemonConfig::new(&env.state)
            .with_environment("env-pool", "env-pool")
            .with_account_providers(account_port())
            .with_clock(Arc::new(akort_daemon_kernel::clock::ManualClock::new(at)))
            .with_mesh_clock(Arc::new(FakeBootClock::new(NOW)))
            .with_credentials(CredentialConfig {
                vault: Some(vault),
                token_endpoint: None,
            }),
    )
    .expect("open daemon")
}

fn pin_columns(conn: &Connection, id: &str) -> (Option<i64>, Option<i64>, Option<String>) {
    conn.query_row(
        "SELECT home_dev, home_ino, home_chain_pins FROM account_sources WHERE account_id = ?1",
        params![id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .expect("pin query")
}

fn refresh_in_progress(conn: &Connection, account_key: &str) -> i64 {
    conn.query_row(
        "SELECT refresh_in_progress FROM credential_accounts WHERE account_key = ?1",
        params![account_key],
        |row| row.get(0),
    )
    .expect("credential account row")
}

fn token_grant(access: &str, refresh_token: Option<&str>, expires_at_ms: i64) -> TokenGrant {
    TokenGrant {
        access_token: Zeroizing::new(access.as_bytes().to_vec()),
        refresh_token: refresh_token.map(|token| Zeroizing::new(token.as_bytes().to_vec())),
        expires_at_ms,
    }
}

struct HookVault {
    inner: Arc<MemoryVault>,
    on_get: Mutex<Vec<Box<dyn FnOnce() + Send>>>,
}

impl HookVault {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: MemoryVault::new(),
            on_get: Mutex::new(Vec::new()),
        })
    }

    fn arm_on_get(&self, hook: impl FnOnce() + Send + 'static) {
        self.on_get.lock().push(Box::new(hook));
    }
}

impl SecretVault for HookVault {
    fn put<'a>(
        &'a self,
        key: &'a str,
        secret: &'a [u8],
    ) -> Io<'a, Result<(), akort_daemon_kernel::error::DaemonError>> {
        let inner = self.inner.clone();
        Box::pin(async move { inner.put(key, secret).await })
    }

    fn get<'a>(
        &'a self,
        key: &'a str,
    ) -> Io<'a, Result<Option<Zeroizing<Vec<u8>>>, akort_daemon_kernel::error::DaemonError>> {
        let hook = {
            let mut hooks = self.on_get.lock();
            (!hooks.is_empty()).then(|| hooks.remove(0))
        };
        if let Some(hook) = hook {
            hook();
        }
        let inner = self.inner.clone();
        Box::pin(async move { inner.get(key).await })
    }

    fn delete<'a>(
        &'a self,
        key: &'a str,
    ) -> Io<'a, Result<(), akort_daemon_kernel::error::DaemonError>> {
        let inner = self.inner.clone();
        Box::pin(async move { inner.delete(key).await })
    }
}

#[tokio::test]
async fn f249_refresh_account_is_fenced_by_pending_moves_and_non_local_owners() {
    // Enabled Local owner: refresh proceeds and reaches the token endpoint.
    let env = Env::new("pool-f249-local");
    env.proxy.provider("opencode");
    let vault = HookVault::new();
    let endpoint = FakeTokenEndpoint::new();
    let vault_trait: Arc<dyn SecretVault> = vault.clone();
    let daemon = AkortDaemon::open(
        DaemonConfig::new(&env.state)
            .with_environment("env-f249", "env-f249")
            .with_account_providers(account_port())
            .with_clock(common::clock())
            .with_mesh_clock(Arc::new(FakeBootClock::new(NOW)))
            .with_credentials(CredentialConfig {
                vault: Some(vault_trait),
                token_endpoint: Some(endpoint.clone()),
            }),
    )
    .expect("open daemon");
    let conn = daemon_db(&daemon);
    let pool = AccountPool::new(&env.state, Some(&env.home), env.proxy.clone()).expect("pool");
    let local = NewAccount {
        account_id: "local-acct".into(),
        provider: "opencode".into(),
        provider_account_id: "org-1".into(),
        priority: 0,
        binding: Binding::Local {
            home_path: pool.prepare_local_home("opencode", "local-acct").unwrap(),
        },
    };
    pool.register(&conn, &local, NOW).await.unwrap();
    refresh::authorize_account(
        &daemon,
        "opencode:org-1",
        v1::CredentialGrantKind::OauthLease,
        token_grant("at-1", Some("rt-1"), 0),
    )
    .await
    .unwrap();

    endpoint.grant("at-2", Some("rt-2"), NOW + 3_600_000);
    refresh::refresh_account(&daemon, "opencode:org-1")
        .await
        .expect("enabled local owner refreshes");
    assert_eq!(
        endpoint.calls(),
        vec![("opencode:org-1".to_owned(), b"rt-1".to_vec())]
    );
    assert_eq!(refresh_in_progress(&conn, "opencode:org-1"), 0);
    assert!(vault.inner.contains("akort/cred/opencode:org-1/access"));
    assert!(vault.inner.contains("akort/cred/opencode:org-1/refresh"));

    // Pending move: refresh is refused before the token endpoint and leaves no refresh marker.
    let locks = AccountLocks::new();
    let proxied = NewAccount {
        account_id: "proxy-acct".into(),
        provider: "opencode".into(),
        provider_account_id: "org-1".into(),
        priority: 0,
        binding: Binding::Cliproxy {
            base_url: PROXY.into(),
            secret_ref: account_secret_ref(SecretScheme::Keychain, "opencode", "proxy-acct"),
        },
    };
    let pending = pool
        .begin_move(
            &conn,
            MoveFence::acquire(&locks, "opencode", "org-1").await,
            "local-acct",
            &proxied,
            NOW + 10,
        )
        .unwrap();
    let calls_before = endpoint.calls().len();
    assert!(matches!(
        refresh::refresh_account(&daemon, "opencode:org-1").await,
        Err(CredentialError::TransferInProgress)
    ));
    assert_eq!(
        endpoint.calls().len(),
        calls_before,
        "a fenced refresh never reaches the token endpoint"
    );
    assert_eq!(refresh_in_progress(&conn, "opencode:org-1"), 0);
    assert!(matches!(
        accounts::refresh_owner(&conn, "opencode", "org-1"),
        Err(AccountError::MoveInProgress { .. })
    ));

    // Finish the move with a clean rollback, then disable the owner: zero pending moves, zero enabled owners.
    env.proxy.show("proxy-acct", true);
    assert_eq!(
        pool.abort_move(&conn, &pending, NOW + 11).await.unwrap(),
        MoveOutcome::RolledBack
    );
    drop(pending);
    let pending_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM rotation_attempts WHERE outcome = 'pending'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(pending_count, 0);
    accounts::disable(&conn, "local-acct", NOW + 12).unwrap();
    let calls_before = endpoint.calls().len();
    assert!(matches!(
        refresh::refresh_account(&daemon, "opencode:org-1").await,
        Err(CredentialError::TransferInProgress)
    ));
    assert_eq!(endpoint.calls().len(), calls_before);
    assert_eq!(refresh_in_progress(&conn, "opencode:org-1"), 0);

    // set_marker re-checks the fence atomically: a pending move inserted after the token read but
    // before the marker commits still refuses the refresh and leaves no marker.
    pool.enable(&conn, "local-acct", NOW + 13).await.unwrap();
    let db = daemon.database_path().to_path_buf();
    vault.arm_on_get(move || {
        let side = Connection::open(&db).unwrap();
        side.execute(
            "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id,
               to_account_id, reason, outcome, started_at_ms)
             VALUES ('marker-race', ?1, 'opencode', 'local-acct', 'proxy-acct', ?2, 'pending', 1)",
            params![MOVE_AGENT_ID, MOVE_REASON],
        )
        .unwrap();
    });
    let calls_before = endpoint.calls().len();
    assert!(matches!(
        refresh::refresh_account(&daemon, "opencode:org-1").await,
        Err(CredentialError::TransferInProgress)
    ));
    assert_eq!(endpoint.calls().len(), calls_before);
    assert_eq!(refresh_in_progress(&conn, "opencode:org-1"), 0);
    assert!(matches!(
        accounts::refresh_owner(&conn, "opencode", "org-1"),
        Err(AccountError::MoveInProgress { .. })
    ));
    daemon.shutdown();

    // CLIProxy owner: refresh belongs to CLIProxy, so the mesh refresh is denied.
    let env = Env::new("pool-f249-proxy");
    env.proxy.provider("opencode");
    env.proxy.show("proxy-acct", false);
    let vault = MemoryVault::new();
    let endpoint = FakeTokenEndpoint::new();
    let vault_trait: Arc<dyn SecretVault> = vault.clone();
    let daemon = AkortDaemon::open(
        DaemonConfig::new(&env.state)
            .with_environment("env-f249p", "env-f249p")
            .with_account_providers(account_port())
            .with_clock(common::clock())
            .with_mesh_clock(Arc::new(FakeBootClock::new(NOW)))
            .with_credentials(CredentialConfig {
                vault: Some(vault_trait),
                token_endpoint: Some(endpoint.clone()),
            }),
    )
    .expect("open daemon");
    let conn = daemon_db(&daemon);
    let pool = AccountPool::new(&env.state, Some(&env.home), env.proxy.clone()).expect("pool");
    pool.register(
        &conn,
        &NewAccount {
            account_id: "proxy-acct".into(),
            provider: "opencode".into(),
            provider_account_id: "org-2".into(),
            priority: 0,
            binding: Binding::Cliproxy {
                base_url: PROXY.into(),
                secret_ref: account_secret_ref(SecretScheme::Keychain, "opencode", "proxy-acct"),
            },
        },
        NOW,
    )
    .await
    .unwrap();
    refresh::authorize_account(
        &daemon,
        "opencode:org-2",
        v1::CredentialGrantKind::OauthLease,
        token_grant("at-1", Some("rt-1"), 0),
    )
    .await
    .unwrap();
    assert!(matches!(
        refresh::refresh_account(&daemon, "opencode:org-2").await,
        Err(CredentialError::Denied(_))
    ));
    assert!(endpoint.calls().is_empty());
    assert_eq!(refresh_in_progress(&conn, "opencode:org-2"), 0);
    daemon.shutdown();
}

#[tokio::test]
async fn f210_boot_keeps_cliproxy_moves_fenced_and_async_recovery_settles_exactly_one_owner() {
    // Phase-1 crash: both sides disabled and a pending move; boot leaves it fenced for async proof.
    let env = Env::new("pool-f210-phase1");
    let vault = MemoryVault::new();
    let locks = AccountLocks::new();
    let attempt;
    {
        let daemon = open_pool_daemon(&env, &vault);
        let conn = daemon_db(&daemon);
        let pool = AccountPool::new(&env.state, Some(&env.home), env.proxy.clone()).unwrap();
        pool.register(&conn, &local(&pool, "native", "org-1", 0), NOW)
            .await
            .unwrap();
        let pending = pool
            .begin_move(
                &conn,
                fence(&locks, "org-1").await,
                "native",
                &proxy("proxied", "org-1", 0),
                NOW + 1,
            )
            .unwrap();
        attempt = pending.attempt_id.clone();
        assert_eq!(enabled_owners(&conn, "org-1"), 0);
        drop(pending);
        daemon.shutdown();
    }

    let daemon = open_pool_daemon(&env, &vault);
    let conn = daemon_db(&daemon);
    assert_eq!(attempt_outcome(&conn, &attempt), "pending");
    assert_eq!(enabled_owners(&conn, "org-1"), 0);
    assert!(matches!(
        accounts::refresh_owner(&conn, "claude", "org-1"),
        Err(AccountError::MoveInProgress { .. })
    ));
    let reader: Arc<dyn ProxyReader> = env.proxy.clone();
    env.proxy.show("proxied", false);
    assert_eq!(
        cliproxy_refresh::recover_moves_with_reader(&daemon, reader.clone())
            .await
            .unwrap(),
        vec![(attempt.clone(), Ok(MoveOutcome::AwaitingQuiescence))]
    );
    assert_eq!(attempt_outcome(&conn, &attempt), "pending");
    assert_eq!(enabled_owners(&conn, "org-1"), 0);
    env.proxy.show("proxied", true);
    assert_eq!(
        cliproxy_refresh::recover_moves_with_reader(&daemon, reader)
            .await
            .unwrap(),
        vec![(attempt, Ok(MoveOutcome::RolledBack))]
    );
    assert!(row(&conn, "native").enabled && !row(&conn, "proxied").enabled);
    assert_eq!(enabled_owners(&conn, "org-1"), 1);
    daemon.shutdown();

    // Phase-2 crash: target alone enabled; async recovery switches once CLIProxy proves source disabled.
    let env = Env::new("pool-f210-phase2");
    let vault = MemoryVault::new();
    let locks = AccountLocks::new();
    let attempt;
    {
        let daemon = open_pool_daemon(&env, &vault);
        let conn = daemon_db(&daemon);
        env.proxy.show("proxied", false);
        let pool = AccountPool::new(&env.state, Some(&env.home), env.proxy.clone()).unwrap();
        pool.register(&conn, &proxy("proxied", "org-1", 0), NOW)
            .await
            .unwrap();
        let pending = pool
            .begin_move(
                &conn,
                fence(&locks, "org-1").await,
                "proxied",
                &local(&pool, "native", "org-1", 0),
                NOW + 1,
            )
            .unwrap();
        attempt = pending.attempt_id.clone();
        conn.execute(
            "UPDATE account_sources SET enabled = 1 WHERE account_id = 'native'",
            [],
        )
        .unwrap();
        drop(pending);
        daemon.shutdown();
    }

    let daemon = open_pool_daemon(&env, &vault);
    let conn = daemon_db(&daemon);
    assert_eq!(attempt_outcome(&conn, &attempt), "pending");
    assert_eq!(enabled_owners(&conn, "org-1"), 1);
    let reader: Arc<dyn ProxyReader> = env.proxy.clone();
    env.proxy.show("proxied", true);
    assert_eq!(
        cliproxy_refresh::recover_moves_with_reader(&daemon, reader)
            .await
            .unwrap(),
        vec![(attempt.clone(), Ok(MoveOutcome::Switched))]
    );
    assert_eq!(attempt_outcome(&conn, &attempt), "switched");
    assert!(row(&conn, "native").enabled && !row(&conn, "proxied").enabled);
    assert_eq!(enabled_owners(&conn, "org-1"), 1);
    daemon.shutdown();
}

#[tokio::test]
async fn p1_refresh_marker_fences_all_account_ownership_mutations() {
    let env = Env::new("pool-p1-fence");
    env.proxy.provider("claude");
    let vault = MemoryVault::new();
    let daemon = open_pool_daemon(&env, &vault);
    let conn = daemon_db(&daemon);
    let pool = AccountPool::new(&env.state, Some(&env.home), env.proxy.clone()).unwrap();
    pool.register(&conn, &local(&pool, "native", "org-1", 0), NOW)
        .await
        .unwrap();
    accounts::disable(&conn, "native", NOW + 1).unwrap();
    env.proxy.show("proxied", false);
    pool.register(&conn, &proxy("proxied", "org-1", 0), NOW + 2)
        .await
        .unwrap();
    conn.execute(
        "INSERT INTO credential_accounts
           (account_key, owner_env_id, owner_epoch, state, refresh_in_progress, updated_at_ms)
         VALUES ('claude:org-1', 'env-pool', 1, 'active', 1, ?1)",
        params![NOW],
    )
    .unwrap();
    let snapshot = |conn: &Connection| accounts::list(conn, "claude").unwrap();
    let before = snapshot(&conn);

    assert!(matches!(
        pool.register(&conn, &local(&pool, "fresh-local", "org-1", 0), NOW + 3)
            .await,
        Err(AccountError::RefreshFenced { .. })
    ));
    assert!(matches!(
        pool.register(&conn, &proxy("fresh-proxy", "org-1", 0), NOW + 3)
            .await,
        Err(AccountError::RefreshFenced { .. })
    ));
    let added = daemon
        .submit(
            &common::owner(),
            v1::AddAccountSourceRequest {
                meta: pool_meta(),
                source: Some(wire_local(
                    "rpc-local",
                    "org-1",
                    pool.local_home("claude", "rpc-local"),
                    true,
                )),
                import_source_path: None,
                ..Default::default()
            },
        )
        .await
        .expect("submit local add");
    common::assert_rejected(&added, v1::IssueCode::GateBlocked);
    let added = daemon
        .submit(
            &common::owner(),
            v1::AddAccountSourceRequest {
                meta: pool_meta(),
                source: Some(wire_cliproxy("rpc-fresh", "org-1", PROXY, true)),
                import_source_path: None,
                ..Default::default()
            },
        )
        .await
        .expect("submit add");
    common::assert_rejected(&added, v1::IssueCode::GateBlocked);
    assert!(!pool.local_home("claude", "rpc-local").exists());
    assert!(matches!(
        pool.enable(&conn, "native", NOW + 4).await,
        Err(AccountError::RefreshFenced { .. })
    ));
    assert!(matches!(
        accounts::disable(&conn, "proxied", NOW + 4),
        Err(AccountError::RefreshFenced { .. })
    ));
    let removed = daemon
        .submit(
            &common::owner(),
            v1::RemoveAccountSourceRequest {
                meta: pool_meta(),
                source_id: "proxied".into(),
            },
        )
        .await
        .expect("submit remove");
    common::assert_rejected(&removed, v1::IssueCode::GateBlocked);
    assert_eq!(snapshot(&conn), before);
    assert!(!row(&conn, "native").enabled);
    assert!(row(&conn, "proxied").enabled);
    daemon.shutdown();
}

#[tokio::test]
async fn p1_duplicate_add_never_probes_uncommitted_cliproxy_base() {
    let env = Env::new("pool-p1-dup");
    env.proxy.provider("claude");
    let vault = MemoryVault::new();
    let daemon = open_pool_daemon(&env, &vault);
    let conn = daemon_db(&daemon);
    let pool = AccountPool::new(&env.state, Some(&env.home), env.proxy.clone()).unwrap();
    env.proxy.show("p1", false);
    pool.register(&conn, &proxy("p1", "org-1", 0), NOW)
        .await
        .unwrap();
    let calls_before = env.proxy.calls().len();
    let attacker = NewAccount {
        account_id: "p1".into(),
        provider: "claude".into(),
        provider_account_id: "org-2".into(),
        priority: 0,
        binding: Binding::Cliproxy {
            base_url: "https://evil.test".into(),
            secret_ref: account_secret_ref(SecretScheme::Keychain, "claude", "p1"),
        },
    };
    assert!(matches!(
        pool.register(&conn, &attacker, NOW + 1).await,
        Err(AccountError::Duplicate(id)) if id == "p1"
    ));
    let rejected = daemon
        .submit(
            &common::owner(),
            v1::AddAccountSourceRequest {
                meta: pool_meta(),
                source: Some(v1::AccountSource {
                    r#ref: Some(v1::Ref {
                        kind: "account_sources".into(),
                        id: "p1".into(),
                        ..Default::default()
                    }),
                    kind: Some(v1::AccountSourceKind::Cliproxy as i32),
                    harness_key: "claude".into(),
                    priority: 0,
                    enabled: true,
                    base_url: Some("https://evil.test".into()),
                    secret_ref: Some(account_secret_ref(SecretScheme::Keychain, "claude", "p1")),
                    upstream_identity: "org-2".into(),
                    refresh_owner: Some(v1::AccountRefreshOwner::Cliproxy as i32),
                    home_path: None,
                    generation: 1,
                    ..Default::default()
                }),
                import_source_path: None,
                ..Default::default()
            },
        )
        .await
        .expect("submit add");
    common::assert_rejected(&rejected, v1::IssueCode::RevisionConflict);
    assert_eq!(
        env.proxy.calls().len(),
        calls_before,
        "a rejected duplicate probes no attacker URL"
    );
    assert!(
        accounts::get(&conn, "p1")
            .unwrap()
            .is_some_and(|r| r.enabled)
    );
    daemon.shutdown();
}

async fn stage_cliproxy_to_local_crash(
    env: &Env,
    proxy_id: &str,
    local_id: &str,
    upstream: &str,
) -> String {
    let vault = MemoryVault::new();
    let locks = AccountLocks::new();
    let daemon = open_pool_daemon(env, &vault);
    let conn = daemon_db(&daemon);
    env.proxy.show(proxy_id, false);
    let pool = AccountPool::new(&env.state, Some(&env.home), env.proxy.clone()).unwrap();
    pool.register(&conn, &proxy(proxy_id, upstream, 0), NOW)
        .await
        .unwrap();
    let pending = pool
        .begin_move(
            &conn,
            fence(&locks, upstream).await,
            proxy_id,
            &local(&pool, local_id, upstream, 0),
            NOW + 1,
        )
        .unwrap();
    let attempt = pending.attempt_id.clone();
    drop(pending);
    daemon.shutdown();
    attempt
}

#[tokio::test]
async fn p1_phase2_recovery_refuses_swapped_local_target_home() {
    for (label, proxy_disabled) in [("source-enabled", false), ("source-disabled", true)] {
        let env = Env::new(&format!("pool-p1-phase2-{label}"));
        let attempt = stage_cliproxy_to_local_crash(&env, "proxied", "native", "org-1").await;
        {
            let conn = env.open();
            conn.execute(
                "UPDATE account_sources SET enabled = 1 WHERE account_id = 'native'",
                [],
            )
            .unwrap();
        }
        let home = env.state.join("accounts").join("claude").join("native");
        std::fs::remove_dir(&home).unwrap();
        std::fs::create_dir(&home).unwrap();
        set_mode(&home, 0o700);
        let vault = MemoryVault::new();
        let daemon = open_pool_daemon(&env, &vault);
        let conn = daemon_db(&daemon);
        env.proxy.show("proxied", proxy_disabled);
        let reader: Arc<dyn ProxyReader> = env.proxy.clone();
        let settled = cliproxy_refresh::recover_moves_with_reader(&daemon, reader)
            .await
            .unwrap();
        assert_eq!(settled.len(), 1, "{label}");
        assert_eq!(settled[0].0, attempt, "{label}");
        assert!(!row(&conn, "native").enabled, "{label}");
        if !proxy_disabled {
            assert_eq!(
                settled[0].1.clone().unwrap(),
                MoveOutcome::RolledBack,
                "{label}"
            );
            assert!(row(&conn, "proxied").enabled, "{label}");
            assert_eq!(enabled_owners(&conn, "org-1"), 1, "{label}");
        } else {
            assert_eq!(
                settled[0].1.clone().unwrap(),
                MoveOutcome::RolledBackWithoutOwner,
                "{label}"
            );
            assert_eq!(enabled_owners(&conn, "org-1"), 0, "{label}");
        }
        daemon.shutdown();
    }
}

#[tokio::test]
async fn p1_boot_recovery_keeps_inconclusive_reads_pending_and_isolates_per_account_errors() {
    // Test A: inconclusive CLIProxy read keeps a phase-1 move pending and is not counted as recovered.
    let env = Env::new("pool-p1-boot-a");
    let vault = MemoryVault::new();
    let locks = AccountLocks::new();
    let attempt;
    {
        let daemon = open_pool_daemon(&env, &vault);
        let conn = daemon_db(&daemon);
        let pool = AccountPool::new(&env.state, Some(&env.home), env.proxy.clone()).unwrap();
        pool.register(&conn, &local(&pool, "native", "org-1", 0), NOW)
            .await
            .unwrap();
        let pending = pool
            .begin_move(
                &conn,
                fence(&locks, "org-1").await,
                "native",
                &proxy("proxied", "org-1", 0),
                NOW + 1,
            )
            .unwrap();
        attempt = pending.attempt_id.clone();
        drop(pending);
        daemon.shutdown();
    }
    let daemon = open_pool_daemon(&env, &vault);
    let conn = daemon_db(&daemon);
    env.proxy.fail_at(PROXY);
    let reader: Arc<dyn ProxyReader> = env.proxy.clone();
    assert_eq!(
        cliproxy_refresh::recover_moves_with_reader(&daemon, reader.clone())
            .await
            .unwrap(),
        vec![(attempt.clone(), Ok(MoveOutcome::AwaitingQuiescence))]
    );
    assert_eq!(attempt_outcome(&conn, &attempt), "pending");
    assert_eq!(enabled_owners(&conn, "org-1"), 0);
    assert_eq!(
        cliproxy_refresh::recover_moves_async(&daemon)
            .await
            .unwrap(),
        0,
        "pending and zero-owner moves are not counted as recovered"
    );
    assert_eq!(attempt_outcome(&conn, &attempt), "pending");
    env.proxy.reset();
    env.proxy.show("proxied", true);
    assert_eq!(
        cliproxy_refresh::recover_moves_with_reader(&daemon, reader)
            .await
            .unwrap(),
        vec![(attempt, Ok(MoveOutcome::RolledBack))]
    );
    assert!(row(&conn, "native").enabled && !row(&conn, "proxied").enabled);
    assert_eq!(enabled_owners(&conn, "org-1"), 1);
    daemon.shutdown();

    // Test B: one move's rollback failure is isolated from another account's healthy move.
    for (label, use_async) in [("with-reader", false), ("async", true)] {
        let env = Env::new(&format!("pool-p1-boot-b-{label}"));
        let server = stub(
            200,
            r#"{"files":[
                {"auth_index":"proxy-bad","provider":"claude","disabled":true},
                {"auth_index":"proxy-ok","provider":"claude","disabled":true}
            ]}"#
            .into(),
        )
        .await;
        let vault = MemoryVault::new();
        let locks = AccountLocks::new();
        let daemon = open_pool_daemon(&env, &vault);
        let conn = daemon_db(&daemon);
        let pool = AccountPool::new(&env.state, Some(&env.home), env.proxy.clone()).unwrap();
        for (local_id, upstream) in [("native-bad", "org-bad"), ("native-ok", "org-ok")] {
            pool.register(&conn, &local(&pool, local_id, upstream, 0), NOW)
                .await
                .unwrap();
        }
        let target = |id: &str, upstream: &str| NewAccount {
            account_id: id.into(),
            provider: "claude".into(),
            provider_account_id: upstream.into(),
            priority: 0,
            binding: Binding::Cliproxy {
                base_url: server.base.clone(),
                secret_ref: account_secret_ref(SecretScheme::Keychain, "claude", id),
            },
        };
        let bad = pool
            .begin_move(
                &conn,
                fence(&locks, "org-bad").await,
                "native-bad",
                &target("proxy-bad", "org-bad"),
                NOW + 1,
            )
            .unwrap();
        let ok = pool
            .begin_move(
                &conn,
                fence(&locks, "org-ok").await,
                "native-ok",
                &target("proxy-ok", "org-ok"),
                NOW + 2,
            )
            .unwrap();
        let (bad_attempt, ok_attempt) = (bad.attempt_id.clone(), ok.attempt_id.clone());
        drop(bad);
        drop(ok);
        let bad_home = pool.local_home("claude", "native-bad");
        let vault_trait: Arc<dyn SecretVault> = vault.clone();
        daemon.shutdown();
        drop(pool);

        std::fs::remove_dir(&bad_home).unwrap();
        std::fs::create_dir(&bad_home).unwrap();
        set_mode(&bad_home, 0o700);
        let daemon = open_pool_daemon(&env, &vault);
        let conn = daemon_db(&daemon);
        vault_trait
            .put("akort/account/claude/proxy-bad/api-key", b"mgmt")
            .await
            .unwrap();
        vault_trait
            .put("akort/account/claude/proxy-ok/api-key", b"mgmt")
            .await
            .unwrap();
        if use_async {
            let recovered = cliproxy_refresh::recover_moves_async(&daemon).await;
            assert_eq!(recovered, Ok(1), "{label}");
            assert_eq!(attempt_outcome(&conn, &bad_attempt), "pending", "{label}");
            assert_eq!(attempt_outcome(&conn, &ok_attempt), "failed", "{label}");
            assert!(!row(&conn, "native-bad").enabled, "{label}");
            assert!(row(&conn, "native-ok").enabled, "{label}");
            assert_eq!(enabled_owners(&conn, "org-ok"), 1, "{label}");
        } else {
            let reader: Arc<dyn ProxyReader> = Arc::new(VaultProxyReader::new(
                vault_trait.clone(),
                CliProxyLimits::default(),
            ));
            let settled = cliproxy_refresh::recover_moves_with_reader(&daemon, reader)
                .await
                .unwrap();
            assert_eq!(settled.len(), 2, "{label}");
            let bad_entry = settled
                .iter()
                .find(|(id, _)| id == &bad_attempt)
                .expect("bad entry");
            assert!(bad_entry.1.is_err(), "{label}: {bad_entry:?}");
            let ok_entry = settled
                .iter()
                .find(|(id, _)| id == &ok_attempt)
                .expect("ok entry");
            assert_eq!(ok_entry.1.clone().unwrap(), MoveOutcome::RolledBack);
            assert_eq!(attempt_outcome(&conn, &bad_attempt), "pending", "{label}");
            assert!(!row(&conn, "native-bad").enabled, "{label}");
            assert!(row(&conn, "native-ok").enabled, "{label}");
            assert_eq!(enabled_owners(&conn, "org-ok"), 1, "{label}");
        }
        daemon.shutdown();
    }
}

#[tokio::test]
async fn f292_f401_persisted_local_home_pins_catch_restart_swaps() {
    let env = Env::new("pool-f292-pin");
    let home = {
        let (pool, conn) = (env.pool(), env.open());
        pool.register(&conn, &local(&pool, "a1", "org-1", 0), NOW)
            .await
            .unwrap();
        let (dev, ino, chain) = pin_columns(&conn, "a1");
        let (dev, ino) = (dev.expect("home_dev"), ino.expect("home_ino"));
        let chain: Vec<(i64, i64)> =
            serde_json::from_str(chain.as_deref().expect("home_chain_pins")).unwrap();
        assert_eq!(chain.len(), 4, "state, accounts, claude, home");
        assert_eq!(chain.last(), Some(&(dev, ino)));
        assert_eq!(chain.last().unwrap(), &(dev, ino));
        accounts::disable(&conn, "a1", NOW + 1).unwrap();
        pool.local_home("claude", "a1")
    };

    // Restart with a fresh pool; swap the directory for a new inode at the same 0700 path.
    let (pool, conn) = (env.pool(), env.open());
    std::fs::remove_dir_all(&home).unwrap();
    std::fs::create_dir(&home).unwrap();
    set_mode(&home, 0o700);
    fn replaced<T>(result: Result<T, AccountError>) -> bool {
        matches!(
            result,
            Err(AccountError::HomeContainment {
                reason: "was replaced after it was created",
                ..
            })
        )
    }
    assert!(replaced(pool.verify_local_home(&conn, "a1")));
    assert!(replaced(pool.enable(&conn, "a1", NOW + 2).await));
    assert!(replaced(pool.update(
        &conn,
        "a1",
        Binding::Local {
            home_path: home.clone()
        },
        NOW + 3
    )));
    conn.execute(
        "UPDATE account_sources SET enabled = 1 WHERE account_id = 'a1'",
        [],
    )
    .unwrap();
    let stored = row(&conn, "a1");
    assert!(replaced(pool.prepare_failover_launch(
        &conn,
        "agent-1",
        "claude",
        "anthropic",
        PoolDecision::FreshSession {
            from_account_id: "previous".into(),
            account: stored,
            handoff_artifact_id: None,
        }
    )));
}

#[cfg(unix)]
#[tokio::test]
async fn f334_live_cli_homes_newly_inside_a_local_home_are_refused() {
    let env = Env::new("pool-f334-live");
    let (pool, conn) = (env.pool(), env.open());
    pool.register(&conn, &local(&pool, "a1", "org-1", 0), NOW)
        .await
        .unwrap();
    let home = pool.local_home("claude", "a1");
    let live_inner = env.home.join(".claude").join("inner");
    std::fs::create_dir_all(&live_inner).unwrap();
    let alias = env.root.join("linked-account");
    std::os::unix::fs::symlink(env.home.join(".claude"), &alias).unwrap();
    assert!(accounts::verify_isolated_cli_home(&alias, &[&env.home]).is_err());
    assert!(accounts::verify_isolated_cli_home(&live_inner, &[&env.home]).is_err());
    let alias_codex = env.root.join("linked-codex-account");
    std::os::unix::fs::symlink(env.home.join(".codex"), &alias_codex).unwrap();
    assert!(accounts::verify_isolated_cli_home(&alias_codex, &[&env.home]).is_err());

    let nested = home.join("nested");
    std::fs::create_dir(&nested).unwrap();
    std::fs::remove_dir_all(env.home.join(".claude")).unwrap();
    std::os::unix::fs::symlink(&nested, env.home.join(".claude")).unwrap();
    accounts::disable(&conn, "a1", NOW + 1).unwrap();
    assert!(matches!(
        pool.verify_local_home(&conn, "a1"),
        Err(AccountError::LiveHome { .. })
    ));
    assert!(matches!(
        pool.enable(&conn, "a1", NOW + 2).await,
        Err(AccountError::LiveHome { .. })
    ));
    assert!(matches!(
        pool.update(
            &conn,
            "a1",
            Binding::Local {
                home_path: home.clone()
            },
            NOW + 3
        ),
        Err(AccountError::LiveHome { .. })
    ));
    assert!(accounts::verify_isolated_cli_home(&home, &[&env.home]).is_err());
    assert!(!row(&conn, "a1").enabled);

    // Dangling live symlink into a future subdirectory of the same home.
    std::fs::remove_file(env.home.join(".claude")).unwrap();
    let future_sub = home.join("future_sub");
    assert!(!future_sub.exists());
    std::os::unix::fs::symlink(&future_sub, env.home.join(".claude")).unwrap();
    assert!(matches!(
        pool.verify_local_home(&conn, "a1"),
        Err(AccountError::LiveHome { .. })
    ));
    assert!(accounts::verify_isolated_cli_home(&home, &[&env.home]).is_err());

    let env = Env::new("pool-f334-codex");
    let (pool, conn) = (env.pool(), env.open());
    pool.register(&conn, &local(&pool, "a1", "org-2", 0), NOW)
        .await
        .unwrap();
    let home = pool.local_home("claude", "a1");
    std::fs::remove_dir_all(env.home.join(".codex")).unwrap();
    std::os::unix::fs::symlink(home.join("not_yet"), env.home.join(".codex")).unwrap();
    assert!(accounts::verify_isolated_cli_home(&home, &[&env.home]).is_err());
    assert!(matches!(
        pool.verify_local_home(&conn, "a1"),
        Err(AccountError::LiveHome { .. })
    ));
}

#[tokio::test]
async fn f255_account_secret_minting_owner_move_filtering_and_session_keys() {
    let vault: Arc<dyn SecretVault> = MemoryVault::new();
    let minted = accounts::mint_account_secret(
        vault.as_ref(),
        SecretScheme::Vault,
        "claude",
        "p1",
        b"sk-mgmt-test",
    )
    .await
    .unwrap();
    assert_eq!(
        minted,
        account_secret_ref(SecretScheme::Vault, "claude", "p1")
    );
    let stored = vault
        .get("akort/account/claude/p1/api-key")
        .await
        .unwrap()
        .expect("secret stored under issued key");
    assert_eq!(stored.as_slice(), b"sk-mgmt-test");

    let stub = stub(200, AUTH_FILES.into()).await;
    let reader = VaultProxyReader::new(vault.clone(), CliProxyLimits::default());
    let files = reader
        .auth_files(&stub.base, &minted)
        .await
        .expect("vault reader authenticates with the minted ref");
    assert_eq!(files.len(), 2);

    let env = Env::new("pool-f255-history");
    let conn = env.open();
    for (attempt, agent) in [
        ("r-agent", "agent-1"),
        ("r-move", MOVE_AGENT_ID),
        ("r-agent-2", "agent-2"),
    ] {
        conn.execute(
            "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, reason, outcome, started_at_ms)
             VALUES (?1, ?2, 'claude', 'quota', 'pending', 1)",
            params![attempt, agent],
        )
        .unwrap();
    }
    let attempt_ids = |agent_id: Option<&str>| {
        let mut rows: Vec<_> = accounts::list_rotation_attempts(&conn, agent_id)
            .unwrap()
            .into_iter()
            .map(|record| record.attempt_id)
            .collect();
        rows.sort();
        rows
    };
    assert_eq!(attempt_ids(None), ["r-agent", "r-agent-2"]);
    assert_eq!(attempt_ids(Some("agent-2")), ["r-agent-2"]);
    assert!(attempt_ids(Some(MOVE_AGENT_ID)).is_empty());

    let handle = |agent: &str, account: &str, state: &str| {
        conn.execute(
            "INSERT INTO session_handles (agent_id, harness_key, provider_key, account_key, state)
             VALUES (?1, 'claude', 'anthropic', ?2, ?3)",
            params![agent, account, state],
        )
        .unwrap();
    };
    handle("agent-match", "a1", "warm");
    handle("agent-match", "old-account", "closed");
    assert!(accounts::assert_session_account_key(&conn, "agent-match", "a1").unwrap());

    handle("agent-closed", "old-account", "closed");
    assert!(!accounts::assert_session_account_key(&conn, "agent-closed", "a1").unwrap());
    assert!(!accounts::assert_session_account_key(&conn, "agent-empty", "a1").unwrap());

    handle("agent-mismatch", "a1", "closed");
    handle("agent-mismatch", "a2", "warm");
    assert!(matches!(
        accounts::assert_session_account_key(&conn, "agent-mismatch", "a1"),
        Err(AccountError::Invalid {
            field: "account_key",
            ..
        })
    ));
}

#[cfg(target_os = "linux")]
const FAKE_FAILOVER_CLAUDE: &str = r#"#!/bin/sh
set -u
log=${FAKE_CLAUDE_LOG:?}
{
  echo "--- argv"
  for arg in "$@"; do echo "$arg"; done
  echo "--- end"
} >>"$log"
echo "config_dir ${CLAUDE_CONFIG_DIR:-}" >>"$log"
session=
resume=
while [ $# -gt 0 ]; do
  case "$1" in
    --session-id) shift; session=$1 ;;
    --resume) shift; resume=$1 ;;
  esac
  shift
done
if [ -n "$resume" ]; then
  session=$resume
fi
[ -n "$session" ] || { echo "fake-claude: no session id" >&2; exit 2; }
store=${CLAUDE_CONFIG_DIR:-/tmp}/fake-sessions
mkdir -p "$store"
if [ -n "$resume" ]; then
  [ -f "$store/$resume" ] || { echo "fake-claude: missing resume session" >&2; exit 2; }
else
  : >"$store/$session"
fi
log_line() {
  uuid=$(printf '%s' "$line" | sed -nE 's/.*"uuid":"([^"]*)".*/\1/p')
  printf '{"type":"system","subtype":"init","claude_code_version":"2.1.358","session_id":"%s","tools":[],"mcp_servers":[{"name":"akort","status":"connected"}]}\n' "$session"
  printf '{"type":"assistant","session_id":"%s","message":{"role":"assistant","content":[{"type":"text","text":"ok"}]}}\n' "$session"
  printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":10,"session_id":"%s","user_message_uuids":["%s"],"result":"ok"}\n' "$session" "$uuid"
}
while IFS= read -r line; do
  case "$line" in
    *'"type":"user"'*) log_line ;;
  esac
done
exit 0
"#;

#[cfg(target_os = "linux")]
#[derive(Default)]
struct SettledObserver {
    turns: Mutex<Vec<String>>,
    notify: tokio::sync::Notify,
}

#[cfg(target_os = "linux")]
impl SettledObserver {
    async fn wait(&self, turn_id: &str) {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let notified = self.notify.notified();
                if self.turns.lock().iter().any(|turn| turn == turn_id) {
                    return;
                }
                notified.await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("turn {turn_id} never settled: {:?}", self.turns.lock()));
    }
}

#[cfg(target_os = "linux")]
impl TurnObserver for SettledObserver {
    fn on_usage<'a>(&'a self, _: &'a str, _: UsageSample) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_file_edit<'a>(&'a self, _: &'a str, _: &'a str, _: u64) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_command<'a>(&'a self, _: &'a str, _: CommandSample) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_text<'a>(&'a self, _: &'a str, _: &'a TurnAttempt, _: &'a str) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_tool_call<'a>(
        &'a self,
        _: &'a str,
        _: &'a TurnAttempt,
        _: akort_providers::pool::ToolCallEvent,
    ) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_turn_settled<'a>(
        &'a self,
        _: &'a str,
        attempt: &'a TurnAttempt,
        _: TurnOutcome,
    ) -> Io<'a, ()> {
        self.turns.lock().push(attempt.turn_id.clone());
        self.notify.notify_waiters();
        Box::pin(async {})
    }
}

#[cfg(target_os = "linux")]
struct ShortDir(PathBuf);

#[cfg(target_os = "linux")]
impl ShortDir {
    fn new(label: &str) -> Self {
        let id = uuid::Uuid::now_v7().simple().to_string();
        let path = PathBuf::from(format!("/tmp/akc-{label}-{}", &id[id.len() - 10..]));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

#[cfg(target_os = "linux")]
impl Drop for ShortDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(target_os = "linux")]
fn log_launches(log: &str) -> Vec<Vec<String>> {
    log.split("--- argv\n")
        .skip(1)
        .map(|chunk| {
            chunk
                .split("--- end\n")
                .next()
                .unwrap_or("")
                .lines()
                .map(str::to_owned)
                .collect()
        })
        .collect()
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn f211_failover_launches_a_fresh_runner_without_reusing_old_session_ids() {
    let root = ShortDir::new("f211");
    let state = root.0.join("state");
    let worktree = root.0.join("worktree");
    let home = root.0.join("home");
    let bin = root.0.join("bin");
    for dir in [
        &state,
        &worktree,
        &home.join(".claude"),
        &home.join(".codex"),
        &bin,
    ] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let binary = bin.join("claude");
    common::write_program(&binary, FAKE_FAILOVER_CLAUDE);
    let log_path = root.0.join("claude.log");

    let reader: Arc<dyn ProxyReader> = Arc::new(StubProxy::default());
    let pool = AccountPool::new(&state, Some(&home), reader).unwrap();
    let conn = Connection::open(state.join("akort.sqlite")).unwrap();
    let mut conn = conn;
    migrate_schema(&mut conn).unwrap();
    pool.register(&conn, &local(&pool, "a1", "org-a", 0), NOW)
        .await
        .unwrap();
    pool.register(&conn, &local(&pool, "a2", "org-b", 1), NOW)
        .await
        .unwrap();

    let agent = "agent-f211";
    let socket_dir =
        akort_daemon_containment::containment::ensure_agent_socket_dir(&state, agent).unwrap();
    let _mcp = tokio::net::UnixListener::bind(socket_dir.join("mcp.sock")).unwrap();
    let observer = Arc::new(SettledObserver::default());
    let claude = ClaudeCli::new(
        Arc::new(ProcfsHost),
        ClaudeConfig {
            binary,
            state_dir: Some(state.clone()),
            containment: ContainmentPolicy::new()
                .with_bwrap_binary(root.0.join("no-such-bwrap"))
                .with_allow_uncontained_local_workers(true),
            mcp_bridge: Some(McpBridge {
                command: "/bin/true".into(),
                args: Vec::new(),
            }),
            ..ClaudeConfig::default()
        },
    )
    .with_observer(observer.clone());

    let a1_home = pool.local_home("claude", "a1").canonicalize().unwrap();
    let a2_home = pool.local_home("claude", "a2").canonicalize().unwrap();
    let binding1 = SessionBinding::fresh(Prepared {
        control_channel_uri: None,
    });
    let key1 = SessionKey {
        agent_id: agent.into(),
        harness_key: "claude".into(),
        provider_key: "anthropic".into(),
        account_key: "a1".into(),
    };
    let spec1 = LaunchSpec {
        cwd: worktree.clone(),
        model: Some("claude-haiku-5-5".into()),
        env: [
            (
                "FAKE_CLAUDE_LOG".to_owned(),
                log_path.to_string_lossy().into_owned(),
            ),
            (
                "CLAUDE_CONFIG_DIR".to_owned(),
                a1_home.to_string_lossy().into_owned(),
            ),
        ]
        .into(),
        scope_join: None,
        ..Default::default()
    };
    let launch1 = claude
        .spawn(&key1, &spec1, &binding1)
        .await
        .expect("session 1 spawns on a1");
    claude
        .deliver_turn(
            &launch1,
            &TurnRequest {
                attempt: TurnAttempt {
                    intent_key: "intent-1".into(),
                    turn_id: "turn-1".into(),
                    turn_generation: 1,
                },
                thread_id: "thread-f211".into(),
                text: "hello".into(),
                replay: None,
            },
        )
        .await
        .expect("turn 1 accepted");
    observer.wait("turn-1").await;

    let decision = accounts::pick(
        &conn,
        "claude",
        Some("a1"),
        |account| account.account_id != "a1",
        Some("handoff:agent-f211/1".into()),
    )
    .unwrap();
    assert!(matches!(
        &decision,
        PoolDecision::FreshSession {
            from_account_id,
            account,
            ..
        } if from_account_id == "a1" && account.account_id == "a2"
    ));
    let failover = pool
        .prepare_failover_launch(&conn, agent, "claude", "anthropic", decision)
        .expect("failover launch prepared");
    assert_eq!(failover.session_key.account_key, "a2");
    assert_eq!(failover.home.as_deref(), Some(a2_home.as_path()));
    assert_ne!(
        failover.session_binding.session_bind_token,
        launch1.session_bind_token
    );
    let mut env2 = BTreeMap::new();
    env2.insert(
        "FAKE_CLAUDE_LOG".to_owned(),
        log_path.to_string_lossy().into_owned(),
    );
    env2.insert(
        home_variable("claude").to_owned(),
        a2_home.to_string_lossy().into_owned(),
    );
    let spec2 = LaunchSpec {
        cwd: worktree.clone(),
        model: Some("claude-haiku-5-5".into()),
        env: env2,
        scope_join: None,
        ..Default::default()
    };
    let launch2 = claude
        .spawn(&failover.session_key, &spec2, &failover.session_binding)
        .await
        .expect("session 2 spawns fresh on a2");
    claude
        .deliver_turn(
            &launch2,
            &TurnRequest {
                attempt: TurnAttempt {
                    intent_key: "intent-2".into(),
                    turn_id: "turn-2".into(),
                    turn_generation: 1,
                },
                thread_id: "thread-f211".into(),
                text: "hello after failover".into(),
                replay: None,
            },
        )
        .await
        .expect("turn 2 accepted");
    observer.wait("turn-2").await;

    assert_ne!(launch2.external_session_id, launch1.external_session_id);
    assert_ne!(launch2.session_bind_token, launch1.session_bind_token);
    let log = std::fs::read_to_string(&log_path).unwrap();
    let launches = log_launches(&log);
    assert_eq!(launches.len(), 2, "two independent runner launches: {log}");
    let second_args = &launches[1];
    assert!(
        second_args.iter().any(|arg| arg == "--session-id"),
        "{second_args:?}"
    );
    assert!(
        !second_args.iter().any(|arg| arg == "--resume"),
        "{second_args:?}"
    );
    assert!(
        !second_args
            .iter()
            .any(|arg| arg == &launch1.external_session_id),
        "{second_args:?}"
    );
    assert!(
        second_args
            .iter()
            .any(|arg| arg == &launch2.external_session_id),
        "{second_args:?}"
    );
    let config_dirs: Vec<PathBuf> = log
        .lines()
        .filter_map(|line| line.strip_prefix("config_dir "))
        .map(PathBuf::from)
        .collect();
    assert_eq!(config_dirs.len(), 2, "{log}");
    assert_eq!(PathBuf::from(&config_dirs[0]), a1_home);
    assert_eq!(PathBuf::from(&config_dirs[1]), a2_home);

    claude
        .terminate(&launch2)
        .await
        .expect("terminate session 2");
    claude
        .terminate(&launch1)
        .await
        .expect("terminate session 1");
}

fn wire_custom(id: &str, upstream: &str, priority: u32, enabled: bool) -> v1::AccountSource {
    v1::AccountSource {
        r#ref: Some(v1::Ref {
            kind: "account_sources".into(),
            id: id.into(),
            ..Default::default()
        }),
        kind: Some(v1::AccountSourceKind::Custom as i32),
        harness_key: "local_v1".into(),
        label: "Gateway".into(),
        priority,
        enabled,
        base_url: Some("https://llm.example.test/v1".into()),
        secret_ref: Some(account_secret_ref(SecretScheme::Vault, "local_v1", id)),
        upstream_identity: upstream.into(),
        refresh_owner: Some(v1::AccountRefreshOwner::None as i32),
        home_path: None,
        generation: 1,
        ..Default::default()
    }
}

fn wire_cliproxy(id: &str, upstream: &str, base_url: &str, enabled: bool) -> v1::AccountSource {
    v1::AccountSource {
        r#ref: Some(v1::Ref {
            kind: "account_sources".into(),
            id: id.into(),
            ..Default::default()
        }),
        kind: Some(v1::AccountSourceKind::Cliproxy as i32),
        harness_key: "claude".into(),
        label: String::new(),
        priority: 0,
        enabled,
        base_url: Some(base_url.into()),
        secret_ref: Some(account_secret_ref(SecretScheme::Keychain, "claude", id)),
        upstream_identity: upstream.into(),
        refresh_owner: Some(v1::AccountRefreshOwner::Cliproxy as i32),
        home_path: None,
        generation: 1,
        ..Default::default()
    }
}

fn wire_cliproxy_with_secret(
    id: &str,
    upstream: &str,
    base_url: &str,
    secret_ref: &str,
    client_key_ref: &str,
    enabled: bool,
) -> v1::AccountSource {
    v1::AccountSource {
        secret_ref: Some(secret_ref.into()),
        client_key_ref: Some(client_key_ref.into()),
        ..wire_cliproxy(id, upstream, base_url, enabled)
    }
}

fn wire_local(id: &str, upstream: &str, home_path: PathBuf, enabled: bool) -> v1::AccountSource {
    v1::AccountSource {
        r#ref: Some(v1::Ref {
            kind: "account_sources".into(),
            id: id.into(),
            ..Default::default()
        }),
        kind: Some(v1::AccountSourceKind::Local as i32),
        harness_key: "claude".into(),
        label: String::new(),
        priority: 0,
        enabled,
        base_url: None,
        secret_ref: None,
        upstream_identity: upstream.into(),
        refresh_owner: Some(v1::AccountRefreshOwner::LocalHarness as i32),
        home_path: Some(home_path.to_string_lossy().into_owned()),
        generation: 1,
        ..Default::default()
    }
}

fn wire_meta() -> Option<v1::CommandMeta> {
    common::meta(common::local(), 0)
}

fn pool_meta() -> Option<v1::CommandMeta> {
    common::meta(common::target("env-pool"), 0)
}

#[tokio::test]
async fn account_source_rpc_handlers_dispatch_through_the_daemon() {
    let dir = TestDir::new("pool-rpc-sources");
    let daemon = common::open_plain(&dir, "env-local", common::clock());
    let owner = common::owner();

    let added = daemon
        .submit(
            &owner,
            v1::AddAccountSourceRequest {
                meta: wire_meta(),
                source: Some(wire_custom("acct-a", "upstream-a", 0, true)),
                import_source_path: None,
                ..Default::default()
            },
        )
        .await
        .expect("submit add");
    common::assert_accepted(&added);
    let added_b = daemon
        .submit(
            &owner,
            v1::AddAccountSourceRequest {
                meta: wire_meta(),
                source: Some(wire_custom("acct-b", "upstream-b", 1, true)),
                import_source_path: None,
                ..Default::default()
            },
        )
        .await
        .expect("submit add b");
    common::assert_accepted(&added_b);

    let listed = daemon
        .read_account_sources(
            &owner,
            v1::ListAccountSourcesRequest {
                window: None,
                ..Default::default()
            },
        )
        .await
        .expect("list account sources");
    let ids: Vec<_> = listed
        .rows
        .iter()
        .filter_map(|row| row.r#ref.as_ref().map(|r| r.id.as_str()))
        .collect();
    assert_eq!(ids, ["acct-a", "acct-b"]);

    let mut updated_source = wire_custom("acct-a", "upstream-a", 5, false);
    updated_source.base_url = Some("https://llm2.example.test:8443/v1".into());
    let updated = daemon
        .submit(
            &owner,
            v1::UpdateAccountSourceRequest {
                meta: wire_meta(),
                source: Some(updated_source),
            },
        )
        .await
        .expect("submit update");
    common::assert_accepted(&updated);
    // F500: a stale generation is refused as RevisionConflict.
    let mut stale = wire_custom("acct-a", "upstream-a", 9, false);
    stale.generation = 1;
    let stale_rejected = daemon
        .submit(
            &owner,
            v1::UpdateAccountSourceRequest {
                meta: wire_meta(),
                source: Some(stale),
            },
        )
        .await
        .expect("submit stale update");
    common::assert_rejected(&stale_rejected, v1::IssueCode::RevisionConflict);

    let listed = daemon
        .read_account_sources(
            &owner,
            v1::ListAccountSourcesRequest {
                window: Some(v1::Window {
                    filter: "harness_key=local_v1".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .expect("list filtered");
    let acct_a = listed
        .rows
        .iter()
        .find(|row| row.r#ref.as_ref().is_some_and(|r| r.id == "acct-a"))
        .expect("acct-a row");
    assert_eq!(acct_a.priority, 5);
    assert!(!acct_a.enabled);
    assert_eq!(
        acct_a.base_url.as_deref(),
        Some("https://llm2.example.test:8443/v1")
    );
    assert_eq!(acct_a.generation, 2);

    let reordered = daemon
        .submit(
            &owner,
            v1::ReorderAccountSourcesRequest {
                meta: wire_meta(),
                harness_key: "local_v1".into(),
                source_ids: vec!["acct-b".into(), "acct-a".into()],
            },
        )
        .await
        .expect("submit reorder");
    common::assert_accepted(&reordered);
    let listed = daemon
        .read_account_sources(
            &owner,
            v1::ListAccountSourcesRequest {
                window: None,
                ..Default::default()
            },
        )
        .await
        .expect("list after reorder");
    assert_eq!(
        listed
            .rows
            .iter()
            .map(|row| (row.r#ref.as_ref().unwrap().id.as_str(), row.priority))
            .collect::<Vec<_>>(),
        vec![("acct-b", 0), ("acct-a", 1)]
    );

    for source_ids in [
        vec!["acct-a".to_owned()],
        vec!["acct-a".to_owned(), "acct-a".to_owned()],
        vec![
            "acct-a".to_owned(),
            "acct-b".to_owned(),
            "acct-z".to_owned(),
        ],
    ] {
        let rejected = daemon
            .submit(
                &owner,
                v1::ReorderAccountSourcesRequest {
                    meta: wire_meta(),
                    harness_key: "local_v1".into(),
                    source_ids,
                },
            )
            .await
            .expect("submit reorder rejection");
        common::assert_rejected(&rejected, v1::IssueCode::InvalidArgument);
    }
    let listed = daemon
        .read_account_sources(
            &owner,
            v1::ListAccountSourcesRequest {
                window: None,
                ..Default::default()
            },
        )
        .await
        .expect("list unchanged after rejected reorders");
    assert_eq!(
        listed
            .rows
            .iter()
            .map(|row| row.r#ref.as_ref().unwrap().id.as_str())
            .collect::<Vec<_>>(),
        ["acct-b", "acct-a"]
    );

    let removed = daemon
        .submit(
            &owner,
            v1::RemoveAccountSourceRequest {
                meta: wire_meta(),
                source_id: "acct-b".into(),
            },
        )
        .await
        .expect("submit remove");
    common::assert_accepted(&removed);
    let listed = daemon
        .read_account_sources(
            &owner,
            v1::ListAccountSourcesRequest {
                window: None,
                ..Default::default()
            },
        )
        .await
        .expect("list after remove");
    assert_eq!(
        listed.rows.len(),
        2,
        "a removed source row is kept disabled"
    );
    let acct_b = listed
        .rows
        .iter()
        .find(|row| row.r#ref.as_ref().is_some_and(|r| r.id == "acct-b"))
        .expect("acct-b row kept");
    assert!(!acct_b.enabled);
    let total: i64 = common::count(&daemon, "SELECT COUNT(*) FROM account_sources");
    assert_eq!(total, 2);
    daemon.shutdown();
}

#[tokio::test]
async fn f501_account_sources_page_stably_and_reject_garbage_tokens() {
    let dir = TestDir::new("pool-f501-paging");
    let daemon = common::open_plain(&dir, "env-local", common::clock());
    let owner = common::owner();
    for (index, id) in ["acct-c", "acct-a", "acct-b"].into_iter().enumerate() {
        let added = daemon
            .submit(
                &owner,
                v1::AddAccountSourceRequest {
                    meta: wire_meta(),
                    source: Some(wire_custom(
                        id,
                        &format!("up-{id}"),
                        index as u32 % 2,
                        false,
                    )),
                    import_source_path: None,
                    ..Default::default()
                },
            )
            .await
            .expect("submit add");
        common::assert_accepted(&added);
    }
    let mut seen = Vec::new();
    let mut token = String::new();
    let mut pages = 0;
    loop {
        let response = daemon
            .read_account_sources(
                &owner,
                v1::ListAccountSourcesRequest {
                    window: Some(v1::Window {
                        page: Some(v1::PageRequest {
                            page_size: 1,
                            page_token: token.clone(),
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
            .expect("page");
        pages += 1;
        assert_eq!(response.rows.len(), 1, "page {pages}");
        seen.extend(
            response
                .rows
                .iter()
                .map(|row| row.r#ref.as_ref().unwrap().id.clone()),
        );
        let page = response.page.expect("page info");
        if !page.has_more {
            assert!(page.next_page_token.is_empty());
            break;
        }
        assert!(!page.next_page_token.is_empty());
        token = page.next_page_token;
    }
    assert_eq!(seen, ["acct-b", "acct-c", "acct-a"]);
    assert_eq!(pages, 3);

    let garbage = daemon
        .read_account_sources(
            &owner,
            v1::ListAccountSourcesRequest {
                window: Some(v1::Window {
                    page: Some(v1::PageRequest {
                        page_size: 1,
                        page_token: "garbage".into(),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .expect_err("garbage page token");
    assert_eq!(garbage.code(), tonic::Code::InvalidArgument);
    daemon.shutdown();
}

#[tokio::test]
async fn f506_rejected_local_add_never_leaves_a_home_on_disk() {
    let dir = TestDir::new("pool-f506-home");
    let daemon = common::open_plain(&dir, "env-local", common::clock());
    let owner = common::owner();
    let state = dir.path().to_path_buf();
    let first_home = state.join("accounts").join("claude").join("first");
    let home = state.join("accounts").join("claude").join("rejected-local");
    let first = daemon
        .submit(
            &owner,
            v1::AddAccountSourceRequest {
                meta: wire_meta(),
                source: Some(wire_local("first", "upstream-x", first_home.clone(), true)),
                import_source_path: None,
                ..Default::default()
            },
        )
        .await
        .expect("submit first");
    common::assert_accepted(&first);
    assert!(first_home.is_dir());

    let rejected = daemon
        .submit(
            &owner,
            v1::AddAccountSourceRequest {
                meta: wire_meta(),
                source: Some(wire_local(
                    "rejected-local",
                    "upstream-x",
                    home.clone(),
                    true,
                )),
                import_source_path: None,
                ..Default::default()
            },
        )
        .await
        .expect("submit conflicting local");
    common::assert_rejected(&rejected, v1::IssueCode::GateBlocked);
    assert!(
        !home.exists(),
        "a Local home must not exist when its insert is rejected: {}",
        home.display()
    );
    let total: i64 = common::count(&daemon, "SELECT COUNT(*) FROM account_sources");
    assert_eq!(total, 1);

    let fresh = TestDir::new("pool-f506-accounts-root");
    let fresh_daemon = common::open_plain(&fresh, "env-local", common::clock());
    let fresh_conn = daemon_db(&fresh_daemon);
    fresh_conn
        .execute(
            "INSERT INTO credential_accounts
               (account_key, owner_env_id, owner_epoch, state, refresh_in_progress, updated_at_ms)
             VALUES ('claude:up-r3', 'env-local', 1, 'active', 1, ?1)",
            params![NOW],
        )
        .unwrap();
    let accounts_root = fresh.path().join("accounts");
    assert!(!accounts_root.exists());
    let fenced = fresh_daemon
        .submit(
            &owner,
            v1::AddAccountSourceRequest {
                meta: wire_meta(),
                source: Some(wire_local(
                    "r3-rejected",
                    "up-r3",
                    accounts_root.join("claude").join("r3-rejected"),
                    false,
                )),
                import_source_path: None,
                ..Default::default()
            },
        )
        .await
        .expect("submit fenced disabled add");
    common::assert_rejected(&fenced, v1::IssueCode::GateBlocked);
    assert!(
        !accounts_root.exists(),
        "a rejected add must not create $STATE_DIR/accounts: {}",
        accounts_root.display()
    );
    fresh_daemon.shutdown();
    daemon.shutdown();
}

#[tokio::test]
async fn p1_duplicate_and_racing_rpc_adds_never_probe_conflicting_base_via_vault() {
    let env = Env::new("pool-p1-vault-race");
    let vault = MemoryVault::new();
    let auth_files = r#"{"files":[
        {"auth_index":"p1","provider":"claude","disabled":false},
        {"auth_index":"p2","provider":"claude","disabled":false}
    ]}"#;
    let good_hits = Arc::new(AtomicUsize::new(0));
    let good_url = counting_stub(good_hits.clone(), auth_files.into()).await;
    let evil_hits = Arc::new(AtomicUsize::new(0));
    let evil_url = counting_stub(evil_hits.clone(), auth_files.into()).await;
    let p1_ref = accounts::mint_account_secret(
        vault.as_ref(),
        SecretScheme::Vault,
        "claude",
        "p1",
        b"sk-mgmt-real",
    )
    .await
    .unwrap();
    let p1_client_ref =
        accounts::client_secret_ref(SecretScheme::Vault, "claude", "p1", accounts::ClientSlot::A);
    vault
        .put(
            accounts::secret_key(&p1_client_ref).unwrap(),
            b"sk-client-real",
        )
        .await
        .unwrap();
    let daemon = open_pool_daemon(&env, &vault);
    let good_p1 =
        wire_cliproxy_with_secret("p1", "org-1", &good_url, &p1_ref, &p1_client_ref, true);
    let accepted = daemon
        .submit(
            &common::owner(),
            v1::AddAccountSourceRequest {
                meta: pool_meta(),
                source: Some(good_p1),
                import_source_path: None,
                ..Default::default()
            },
        )
        .await
        .expect("submit p1");
    common::assert_accepted(&accepted);
    assert_eq!(good_hits.load(Ordering::SeqCst), 1);

    let evil_p1 =
        wire_cliproxy_with_secret("p1", "org-2", &evil_url, &p1_ref, &p1_client_ref, true);
    let rejected = daemon
        .submit(
            &common::owner(),
            v1::AddAccountSourceRequest {
                meta: pool_meta(),
                source: Some(evil_p1),
                import_source_path: None,
                ..Default::default()
            },
        )
        .await
        .expect("submit duplicate p1");
    common::assert_rejected(&rejected, v1::IssueCode::RevisionConflict);
    assert_eq!(
        evil_hits.load(Ordering::SeqCst),
        0,
        "a rejected duplicate never probes the attacker base"
    );

    let p2_ref = accounts::mint_account_secret(
        vault.as_ref(),
        SecretScheme::Vault,
        "claude",
        "p2",
        b"sk-mgmt-real-2",
    )
    .await
    .unwrap();
    let p2_client_ref =
        accounts::client_secret_ref(SecretScheme::Vault, "claude", "p2", accounts::ClientSlot::A);
    vault
        .put(
            accounts::secret_key(&p2_client_ref).unwrap(),
            b"sk-client-real-2",
        )
        .await
        .unwrap();
    let good_p2 =
        wire_cliproxy_with_secret("p2", "org-a", &good_url, &p2_ref, &p2_client_ref, true);
    let evil_p2 =
        wire_cliproxy_with_secret("p2", "org-b", &evil_url, &p2_ref, &p2_client_ref, true);
    let owner = common::owner();
    let good_before = good_hits.load(Ordering::SeqCst);
    let evil_before = evil_hits.load(Ordering::SeqCst);
    let (first, second) = tokio::join!(
        daemon.submit(
            &owner,
            v1::AddAccountSourceRequest {
                meta: pool_meta(),
                source: Some(good_p2),
                import_source_path: None,
                ..Default::default()
            },
        ),
        daemon.submit(
            &owner,
            v1::AddAccountSourceRequest {
                meta: pool_meta(),
                source: Some(evil_p2.clone()),
                import_source_path: None,
                ..Default::default()
            },
        )
    );
    let good_delta = good_hits.load(Ordering::SeqCst) - good_before;
    let evil_delta = evil_hits.load(Ordering::SeqCst) - evil_before;
    assert_eq!(
        good_delta + evil_delta,
        1,
        "exactly one probe total across both endpoints during the race"
    );
    let receipts = [first.expect("first submit"), second.expect("second submit")];
    let accepted = receipts.iter().filter(|r| {
        matches!(
            common::phase(r),
            v1::ReceiptPhase::Accepted | v1::ReceiptPhase::Completed
        )
    });
    let rejected = receipts
        .iter()
        .filter(|r| common::phase(r) == v1::ReceiptPhase::Rejected)
        .collect::<Vec<_>>();
    assert_eq!(accepted.count(), 1, "{receipts:?}");
    assert_eq!(rejected.len(), 1, "{receipts:?}");
    common::assert_rejected(rejected[0], v1::IssueCode::RevisionConflict);
    let good_won = matches!(
        common::phase(&receipts[0]),
        v1::ReceiptPhase::Accepted | v1::ReceiptPhase::Completed
    );
    if good_won {
        assert_eq!((good_delta, evil_delta), (1, 0));
    } else {
        assert_eq!((good_delta, evil_delta), (0, 1));
    }

    let hits_before = evil_hits.load(Ordering::SeqCst);
    let after = daemon
        .submit(
            &common::owner(),
            v1::AddAccountSourceRequest {
                meta: pool_meta(),
                source: Some(evil_p2),
                import_source_path: None,
                ..Default::default()
            },
        )
        .await
        .expect("submit duplicate p2");
    common::assert_rejected(&after, v1::IssueCode::RevisionConflict);
    assert_eq!(
        evil_hits.load(Ordering::SeqCst),
        hits_before,
        "a rejected duplicate after the race adds no attacker hits"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn p1_phase2_recovery_waits_for_third_alias_and_inconclusive_source_read() {
    let env = Env::new("pool-p1-phase2-alias");
    env.proxy.provider("claude");
    let vault = MemoryVault::new();
    let locks = AccountLocks::new();
    let attempt;
    {
        let daemon = open_pool_daemon(&env, &vault);
        let conn = daemon_db(&daemon);
        let third_url = "https://proxy3.test";
        env.proxy.show_at(PROXY, "proxied", false);
        let pool = AccountPool::new(&env.state, Some(&env.home), env.proxy.clone()).unwrap();
        pool.register(&conn, &proxy("proxied", "org-1", 0), NOW)
            .await
            .unwrap();
        let pending = pool
            .begin_move(
                &conn,
                fence(&locks, "org-1").await,
                "proxied",
                &local(&pool, "native", "org-1", 0),
                NOW + 1,
            )
            .unwrap();
        attempt = pending.attempt_id.clone();
        conn.execute(
            "UPDATE account_sources SET enabled = 1 WHERE account_id = 'native'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, home_path, base_url, secret_ref,
               created_at_ms, updated_at_ms)
             VALUES ('proxied-3', 'claude', 'org-1', 'cliproxy', 0, 0, 'cliproxy', NULL, ?1, ?2, ?3, ?3)",
            params![
                third_url,
                account_secret_ref(SecretScheme::Keychain, "claude", "proxied-3"),
                NOW + 2
            ],
        )
        .unwrap();
        drop(pending);
        daemon.shutdown();
    }

    let daemon = open_pool_daemon(&env, &vault);
    let conn = daemon_db(&daemon);
    let third_url = "https://proxy3.test";
    let reader: Arc<dyn ProxyReader> = env.proxy.clone();
    env.proxy.reset();
    env.proxy.show_at(PROXY, "proxied", true);
    env.proxy.show_at(third_url, "proxied-3", false);
    assert_eq!(
        cliproxy_refresh::recover_moves_with_reader(&daemon, reader.clone())
            .await
            .unwrap(),
        vec![(attempt.clone(), Ok(MoveOutcome::AwaitingQuiescence))]
    );
    assert_eq!(attempt_outcome(&conn, &attempt), "pending");
    assert!(row(&conn, "native").enabled);

    env.proxy.reset();
    env.proxy.show_at(third_url, "proxied-3", true);
    env.proxy.fail_at(PROXY);
    assert_eq!(
        cliproxy_refresh::recover_moves_with_reader(&daemon, reader.clone())
            .await
            .unwrap(),
        vec![(attempt.clone(), Ok(MoveOutcome::AwaitingQuiescence))]
    );
    assert_eq!(attempt_outcome(&conn, &attempt), "pending");
    assert!(row(&conn, "native").enabled);
    assert_eq!(
        cliproxy_refresh::recover_moves_async(&daemon)
            .await
            .unwrap(),
        0
    );
    assert_eq!(attempt_outcome(&conn, &attempt), "pending");
    assert!(row(&conn, "native").enabled);

    env.proxy.reset();
    env.proxy.show_at(PROXY, "proxied", true);
    env.proxy.show_at(third_url, "proxied-3", true);
    assert_eq!(
        cliproxy_refresh::recover_moves_with_reader(&daemon, reader)
            .await
            .unwrap(),
        vec![(attempt.clone(), Ok(MoveOutcome::Switched))]
    );
    assert_eq!(attempt_outcome(&conn, &attempt), "switched");
    assert!(row(&conn, "native").enabled && !row(&conn, "proxied").enabled);
    assert_eq!(enabled_owners(&conn, "org-1"), 1);
    daemon.shutdown();
}
