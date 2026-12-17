// SPDX-License-Identifier: AGPL-3.0-only
//! Wave 4B §3: the unified account pool over the real `account_sources` schema (0012).

mod common;

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use akort_daemon::Io;
use akort_daemon::mesh::refresh::AccountLocks;
use akort_daemon::routing::accounts::{
    self, AccountError, AccountPool, AccountSource, Binding, MOVE_AGENT_ID, MoveFence, MoveOutcome,
    NewAccount, PoolDecision, SecretScheme, account_secret_ref, fence_key, home_env,
};
use akort_daemon::routing::cliproxy::{AuthFile, ProxyReader};
use akort_daemon::storage::migrate_through;
use common::TestDir;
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
}

type Hook = Box<dyn FnOnce() + Send>;

impl StubProxy {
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
        let files = self
            .shown
            .lock()
            .iter()
            .filter(|((base, _), _)| base == base_url)
            .map(|((_, auth_index), disabled)| AuthFile {
                auth_index: auth_index.clone(),
                provider: "claude".into(),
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
        migrate_through(&mut conn, i64::MAX).expect("migrate");
        conn
    }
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
    assert_eq!(home_env("claude"), Some("CLAUDE_CONFIG_DIR"));
    assert_eq!(home_env("codex"), Some("CODEX_HOME"));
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
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let env = Env::new("pool-f180-pins");
    let (pool, conn) = (env.pool(), env.open());
    let home = pool.prepare_local_home("claude", "a1").unwrap();
    for level in [
        env.state.join("accounts"),
        env.state.join("accounts").join("claude"),
        home.clone(),
    ] {
        let mode = std::fs::metadata(&level).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "{level:?}");
    }

    let provider = env.state.join("accounts").join("claude");
    std::fs::rename(&provider, env.root.join("claude-old")).unwrap();
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&home)
        .unwrap();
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

use akort_daemon::routing::cliproxy::{
    CliProxyClient, CliProxyError, CliProxyLimits, EpochSecs, MANAGEMENT_AUTH_FILES_PATH,
};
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
