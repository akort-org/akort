use super::test_support::Dir;
#[cfg(unix)]
use super::test_support::{PROXY, Shown, local};
#[cfg(unix)]
use super::tests::fence_refresh;
use super::tests::proxied;
use super::*;

#[cfg(unix)]
#[test]
fn p1_an_inconclusive_cliproxy_read_keeps_a_recovered_rollback_pending() {
    let dir = Dir::new();
    let conn = dir.db();
    let pool = dir.pool(Arc::new(Shown::default()));
    let native = local(&pool, "native");
    let (binding, pin) = pool.checked_binding(&native).unwrap();
    let source = NewAccount {
        provider_account_id: "org-native".into(),
        ..proxied("proxied", "org-native")
    };
    insert(&conn, &source, &source.binding, None, false, 1).unwrap();
    insert(&conn, &native, &binding, pin.as_ref(), false, 1).unwrap();
    conn.execute(
        "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id,
               to_account_id, reason, outcome, started_at_ms)
             VALUES ('m1', ?1, 'claude', 'proxied', 'native', ?2, 'pending', 1)",
        params![MOVE_AGENT_ID, MOVE_REASON],
    )
    .unwrap();
    let row = pending_moves(&conn).unwrap().remove(0);
    let inconclusive = ProxyReads([("proxied".into(), Err("unreachable"))].into());
    assert_eq!(
        pool.settle_recovered(&conn, &row, &inconclusive, 5)
            .unwrap(),
        Some(MoveOutcome::AwaitingQuiescence)
    );
    assert!(still_pending(&conn, "m1").unwrap());
    assert!(!get(&conn, "native").unwrap().unwrap().enabled);
    let snapshot = |disabled| {
        let file = AuthFile {
            auth_index: "proxied".into(),
            provider: "claude".into(),
            email: None,
            label: None,
            status: None,
            disabled,
            quota: None,
            cooldowns: Vec::new(),
        };
        let read = AuthFileSnapshot::new(proxy_origin(PROXY).unwrap(), 6, vec![file]);
        ProxyReads([("proxied".into(), Ok(read))].into())
    };
    assert_eq!(
        pool.settle_recovered(&conn, &row, &snapshot(true), 6)
            .unwrap(),
        Some(MoveOutcome::RolledBackWithoutOwner)
    );
    assert!(!still_pending(&conn, "m1").unwrap());
}

#[cfg(unix)]
#[test]
fn p1_a_recovered_switch_onto_a_replaced_local_home_rolls_back_and_disables_it() {
    let dir = Dir::new();
    let conn = dir.db();
    let pool = dir.pool(Arc::new(Shown::default()));
    let native = local(&pool, "native");
    let (binding, pin) = pool.checked_binding(&native).unwrap();
    let source = NewAccount {
        provider_account_id: "org-native".into(),
        ..proxied("proxied", "org-native")
    };
    insert(&conn, &source, &source.binding, None, false, 1).unwrap();
    insert(&conn, &native, &binding, pin.as_ref(), true, 1).unwrap();
    conn.execute(
        "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id,
               to_account_id, reason, outcome, started_at_ms)
             VALUES ('m1', ?1, 'claude', 'proxied', 'native', ?2, 'pending', 1)",
        params![MOVE_AGENT_ID, MOVE_REASON],
    )
    .unwrap();
    let home = pool.local_home("claude", "native");
    std::fs::remove_dir(&home).unwrap();
    drop(pool);
    let pool = dir.pool(Arc::new(Shown::default()));
    pool.prepare_local_home("claude", "native").unwrap();
    let row = pending_moves(&conn).unwrap().remove(0);
    assert_eq!(
        pool.settle_recovered(&conn, &row, &ProxyReads::none(), 5)
            .unwrap(),
        Some(MoveOutcome::AwaitingQuiescence),
        "the replaced target is refused, and the source is not yet proven enabled upstream"
    );
    assert!(!get(&conn, "native").unwrap().unwrap().enabled);
    assert!(still_pending(&conn, "m1").unwrap());
}

#[cfg(unix)]
#[tokio::test]
async fn p1_launch_home_resolution_holds_account_homes_to_their_chain_and_pin() {
    use std::os::unix::fs::PermissionsExt;
    let dir = Dir::new();
    let state = dir.0.join("state");
    let user = dir.0.join("home");
    let pool = dir.pool(Arc::new(Shown::default()));
    let home = pool.prepare_local_home("claude", "a1").unwrap();
    let resolve = |explicit: Option<&Path>, key: &str| {
        resolve_and_verify_launch_home(&state, "claude", key, explicit, &[&user])
    };
    assert_eq!(resolve(None, "a1"), Ok(Some(home.clone())));
    assert_eq!(resolve(Some(&home), "a1"), Ok(Some(home.clone())));
    assert_eq!(resolve(None, "absent"), Ok(None));
    assert!(resolve(Some(Path::new("relative/home")), "a1").is_err());
    assert!(resolve(Some(&home.join("../a1")), "a1").is_err());
    assert!(resolve(Some(&pool.local_home("claude", "a1").join("sub")), "a1").is_err());

    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o750)).unwrap();
    assert!(resolve(None, "a1").is_err());
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();

    let mut conn = Connection::open(state.join(crate::storage::DATABASE_FILE)).unwrap();
    crate::storage::migrate_schema(&mut conn).unwrap();
    pool.register(&conn, &local(&pool, "a1"), 1).await.unwrap();
    assert_eq!(resolve(None, "a1"), Ok(Some(home.clone())));
    std::fs::remove_dir(&home).unwrap();
    std::fs::create_dir(&home).unwrap();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        resolve(None, "a1").unwrap_err().contains("replaced"),
        "the persisted pin catches a swapped home"
    );
    assert!(resolve(Some(&home), "a1").is_err());
}

#[cfg(unix)]
fn shown_at(started_at_ms: i64, shown: &[(&str, bool)]) -> ProxyReads {
    let files: Vec<_> = shown
        .iter()
        .map(|&(auth_index, disabled)| AuthFile {
            auth_index: auth_index.into(),
            provider: "claude".into(),
            email: None,
            label: None,
            status: None,
            disabled,
            quota: None,
            cooldowns: Vec::new(),
        })
        .collect();
    let reads = shown.iter().map(|&(id, _)| {
        let snapshot =
            AuthFileSnapshot::new(proxy_origin(PROXY).unwrap(), started_at_ms, files.clone());
        (id.to_owned(), Ok(snapshot))
    });
    ProxyReads(reads.collect())
}

#[cfg(unix)]
/// A pending CLIProxy -> Local move whose Local target `native` is already enabled, plus `extra` disabled aliases.
fn switched_target(dir: &Dir, conn: &Connection, extra: &[&str]) -> (AccountPool, PendingRow) {
    let pool = dir.pool(Arc::new(Shown::default()));
    let native = local(&pool, "native");
    let (binding, pin) = pool.checked_binding(&native).unwrap();
    for id in std::iter::once(&"proxied").chain(extra) {
        let alias = proxied(id, "org-native");
        insert(conn, &alias, &alias.binding, None, false, 1).unwrap();
    }
    insert(conn, &native, &binding, pin.as_ref(), true, 1).unwrap();
    conn.execute(
        "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id,
               to_account_id, reason, outcome, started_at_ms)
             VALUES ('m1', ?1, 'claude', 'proxied', 'native', ?2, 'pending', 1)",
        params![MOVE_AGENT_ID, MOVE_REASON],
    )
    .unwrap();
    let row = pending_moves(conn).unwrap().remove(0);
    (pool, row)
}

#[cfg(unix)]
#[test]
fn p1_a_disabled_first_source_is_refused_under_the_refresh_fence() {
    let dir = Dir::new();
    let conn = dir.db();
    let pool = dir.pool(Arc::new(Shown::default()));
    fence_refresh(&conn, "org-p1", true);
    assert!(matches!(
        pool.insert_checked(
            &conn,
            &proxied("p1", "org-p1"),
            false,
            &ProxyReads::none(),
            1
        ),
        Err(AccountError::RefreshFenced { .. })
    ));
    assert!(get(&conn, "p1").unwrap().is_none());
    fence_refresh(&conn, "org-p1", false);
    pool.insert_checked(
        &conn,
        &proxied("p1", "org-p1"),
        false,
        &ProxyReads::none(),
        1,
    )
    .unwrap();
}

#[cfg(unix)]
#[test]
fn p1_a_recovered_switch_waits_for_every_third_alias_to_be_quiesced() {
    let dir = Dir::new();
    let conn = dir.db();
    let (pool, row) = switched_target(&dir, &conn, &["third"]);
    let unproven = shown_at(6, &[("proxied", true)]);
    assert_eq!(
        pool.settle_recovered(&conn, &row, &unproven, 6).unwrap(),
        Some(MoveOutcome::AwaitingQuiescence)
    );
    assert!(still_pending(&conn, "m1").unwrap());
    assert!(get(&conn, "native").unwrap().unwrap().enabled);
    let enabled = shown_at(6, &[("proxied", true), ("third", false)]);
    assert_eq!(
        pool.settle_recovered(&conn, &row, &enabled, 6).unwrap(),
        Some(MoveOutcome::AwaitingQuiescence)
    );
    assert!(get(&conn, "native").unwrap().unwrap().enabled);
    let quiesced = shown_at(6, &[("proxied", true), ("third", true)]);
    assert_eq!(
        pool.settle_recovered(&conn, &row, &quiesced, 6).unwrap(),
        Some(MoveOutcome::Switched)
    );
    assert!(!still_pending(&conn, "m1").unwrap());
}

#[cfg(unix)]
#[test]
fn p1_an_inconclusive_phase_two_read_keeps_a_recovered_switch_pending() {
    let dir = Dir::new();
    let conn = dir.db();
    let (pool, row) = switched_target(&dir, &conn, &[]);
    let unreachable = ProxyReads([("proxied".into(), Err("unreachable"))].into());
    assert_eq!(
        pool.settle_recovered(&conn, &row, &unreachable, 5).unwrap(),
        Some(MoveOutcome::AwaitingQuiescence)
    );
    assert!(still_pending(&conn, "m1").unwrap());
    assert!(get(&conn, "native").unwrap().unwrap().enabled);
    assert_eq!(
        pool.settle_recovered(&conn, &row, &shown_at(6, &[("proxied", false)]), 6)
            .unwrap(),
        Some(MoveOutcome::UpstreamReactivated)
    );
    assert!(!still_pending(&conn, "m1").unwrap());
    assert!(!get(&conn, "native").unwrap().unwrap().enabled);
}

#[cfg(unix)]
#[tokio::test]
async fn p1_a_launch_home_must_be_the_sessions_enabled_unmoving_account() {
    let dir = Dir::new();
    let state = dir.0.join("state");
    let user = dir.0.join("home");
    let pool = dir.pool(Arc::new(Shown::default()));
    let mut conn = Connection::open(state.join(crate::storage::DATABASE_FILE)).unwrap();
    crate::storage::migrate_schema(&mut conn).unwrap();
    let resolve = |explicit: Option<&Path>, key: &str| {
        resolve_and_verify_launch_home(&state, "claude", key, explicit, &[&user])
    };
    for id in ["a", "b"] {
        pool.register(&conn, &local(&pool, id), 1).await.unwrap();
    }
    let (home_a, home_b) = (
        pool.local_home("claude", "a"),
        pool.local_home("claude", "b"),
    );
    assert_eq!(resolve(None, "a"), Ok(Some(home_a.clone())));
    assert_eq!(resolve(Some(&home_a), "a"), Ok(Some(home_a.clone())));
    assert!(
        resolve(Some(&home_b), "a")
            .unwrap_err()
            .contains("not the registered Local home")
    );

    disable(&conn, "b", 2).unwrap();
    assert!(resolve(None, "b").unwrap_err().contains("disabled"));
    assert!(
        resolve(Some(&home_b), "b")
            .unwrap_err()
            .contains("disabled")
    );

    conn.execute(
        "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id,
               to_account_id, reason, outcome, started_at_ms)
             VALUES ('m1', ?1, 'claude', 'a', 'b', ?2, 'pending', 1)",
        params![MOVE_AGENT_ID, MOVE_REASON],
    )
    .unwrap();
    assert!(resolve(None, "a").unwrap_err().contains("move is pending"));
    assert!(
        resolve(Some(&home_a), "a")
            .unwrap_err()
            .contains("move is pending")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn p1_a_registered_account_refuses_an_explicit_or_cached_home_outside_its_binding() {
    let dir = Dir::new();
    let state = dir.0.join("state");
    let user = dir.0.join("home");
    let pool = dir.pool(Arc::new(Shown::default()));
    let cached = state.join("codex/inst-1/codex-home");
    std::fs::create_dir_all(&cached).unwrap();
    let resolve = |explicit: Option<&Path>, key: &str| {
        resolve_and_verify_launch_home(&state, "claude", key, explicit, &[&user])
    };
    let home_a = pool.prepare_local_home("claude", "a").unwrap();
    let mut conn = Connection::open(state.join(crate::storage::DATABASE_FILE)).unwrap();
    crate::storage::migrate_schema(&mut conn).unwrap();
    for id in ["a", "b", "c"] {
        pool.register(&conn, &local(&pool, id), 1).await.unwrap();
    }
    assert!(
        resolve(Some(&cached), "a")
            .unwrap_err()
            .contains("not the registered Local home")
    );
    assert_eq!(resolve(Some(&home_a), "a"), Ok(Some(home_a.clone())));

    disable(&conn, "b", 2).unwrap();
    assert!(
        resolve(Some(&cached), "b")
            .unwrap_err()
            .contains("disabled")
    );

    conn.execute(
        "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id,
               to_account_id, reason, outcome, started_at_ms)
             VALUES ('m1', ?1, 'claude', 'c', 'a', ?2, 'pending', 1)",
        params![MOVE_AGENT_ID, MOVE_REASON],
    )
    .unwrap();
    assert!(
        resolve(Some(&cached), "c")
            .unwrap_err()
            .contains("move is pending")
    );

    let proxy = proxied("p", "org-p");
    insert(&conn, &proxy, &proxy.binding, None, true, 1).unwrap();
    assert_eq!(resolve(None, "p"), Ok(None));
    assert_eq!(resolve(Some(&cached), "p"), Ok(Some(cached.clone())));
    let refused = resolve(Some(&home_a), "p").unwrap_err();
    assert!(refused.contains("has no Local binding"), "{refused}");
}

#[cfg(unix)]
#[test]
fn p2_admission_neither_creates_nor_tightens_the_accounts_root() {
    let dir = Dir::new();
    let state = dir.0.join("state");
    let pool = AccountPool::open(
        &state,
        Some(&dir.0.join("home")),
        Arc::new(Shown::default()),
        false,
    )
    .unwrap();
    let account = NewAccount {
        binding: Binding::Local {
            home_path: pool.local_home("claude", "a1"),
        },
        ..proxied("a1", "org-a1")
    };
    assert!(pool.wants_new_local_home(&account));
    pool.check_new_local_home(&account).unwrap();
    assert!(std::fs::symlink_metadata(state.join("accounts")).is_err());
    std::os::unix::fs::symlink(dir.0.join("home"), state.join("accounts")).unwrap();
    assert!(pool.check_new_local_home(&account).is_err());
}

#[test]
fn p2_account_sources_page_in_stable_order_with_scoped_tokens() {
    let dir = Dir::new();
    let conn = dir.db();
    for (index, id) in ["c", "a", "b"].into_iter().enumerate() {
        let account = NewAccount {
            priority: index as u32 % 2,
            ..proxied(id, &format!("org-{id}"))
        };
        insert(&conn, &account, &account.binding, None, false, 1).unwrap();
    }
    let list = |token: &str, filter: &str| {
        list_account_sources(
            &conn,
            &v1::ListAccountSourcesRequest {
                window: Some(v1::Window {
                    filter: filter.into(),
                    page: Some(v1::PageRequest {
                        page_size: 2,
                        page_token: token.into(),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
    };
    let ids = |rows: &[v1::AccountSource]| {
        rows.iter()
            .map(|row| row.r#ref.as_ref().unwrap().id.clone())
            .collect::<Vec<_>>()
    };
    let first = list("", "").unwrap();
    let page = first.page.clone().unwrap();
    assert_eq!(ids(&first.rows), ["b", "c"], "priority, then account_id");
    assert!(page.has_more);
    assert_eq!(page.total_count_hint, Some(3));
    let second = list(&page.next_page_token, "").unwrap();
    assert_eq!(ids(&second.rows), ["a"]);
    assert!(!second.page.unwrap().has_more);
    assert!(list(&page.next_page_token, "harness_key=claude").is_err());
    assert!(list("garbage", "").is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn f502_labels_validate_round_trip_and_step_the_generation_once() {
    let dir = Dir::new();
    let conn = dir.db();
    let pool = dir.pool(Arc::new(Shown::default()));
    pool.register(&conn, &local(&pool, "a1"), 1).await.unwrap();
    assert_eq!(get(&conn, "a1").unwrap().unwrap().label, "");
    let renamed = set_label(&conn, "a1", "Work Claude", 2).unwrap();
    assert_eq!(
        (renamed.label.as_str(), renamed.generation),
        ("Work Claude", 2)
    );
    assert_eq!(
        set_label(&conn, "a1", "Work Claude", 3).unwrap().generation,
        2
    );
    assert_eq!(to_wire(&renamed).label, "Work Claude");
    for bad in ["x".repeat(257), "bad\nlabel".to_owned()] {
        assert!(matches!(
            set_label(&conn, "a1", &bad, 4),
            Err(AccountError::Invalid { field: "label", .. })
        ));
    }
    assert!(validate_label(&"x".repeat(256)).is_ok());
    assert_eq!(get(&conn, "a1").unwrap().unwrap().label, "Work Claude");
}

#[test]
fn provider_and_harness_keys_map_both_ways() {
    assert_eq!(harness_for_provider("local_v1"), "local-v1");
    assert_eq!(provider_for_harness("local-v1"), "local_v1");
    for key in ["claude", "codex", "antigravity", "opencode"] {
        assert_eq!(provider_for_harness(harness_for_provider(key)), key);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn p1_1_a_replayed_login_hook_claims_its_session_once() {
    let key = PathBuf::from("/nonexistent/akort-claim-test");
    let status = |outcome| LocalLoginStatus {
        session_id: "c1".into(),
        source_id: "c1".into(),
        provider: "claude".into(),
        isolated_home: PathBuf::new(),
        outcome,
    };
    assert!(claim_login(key.clone(), status(LocalLoginOutcome::Running)));
    update_login(&key, status(LocalLoginOutcome::Succeeded));
    assert!(!claim_login(
        key.clone(),
        status(LocalLoginOutcome::Running)
    ));
    assert_eq!(
        local_login_status(&key, "c1").map(|status| status.outcome),
        Some(LocalLoginOutcome::Succeeded)
    );
}

#[test]
fn sign_ins_count_per_provider_and_state_dir_from_the_moment_they_are_claimed() {
    let (here, there) = (PathBuf::from("/here"), PathBuf::from("/there"));
    let mut logins = LocalLogins::default();
    let mut claim = |dir: &Path, session: &str, account: &str, provider: &str| {
        let status = LocalLoginStatus {
            session_id: session.into(),
            source_id: account.into(),
            provider: provider.into(),
            isolated_home: PathBuf::new(),
            outcome: LocalLoginOutcome::Running,
        };
        let key = (dir.to_path_buf(), session.to_owned());
        assert!(logins.claim(key.clone(), status));
        let running = logins.of_provider(&here, "claude");
        logins.statuses.get_mut(&key).unwrap().outcome = LocalLoginOutcome::Succeeded;
        (running, logins.of_provider(&here, "claude"))
    };
    let seen = |claimed, running, account: Option<&str>| ProviderSignIns {
        claimed,
        running,
        account: account.map(str::to_owned),
    };
    let none = seen(0, false, None);
    assert_eq!(
        claim(&there, "s1", "a", "claude"),
        (none.clone(), none.clone())
    );
    assert_eq!(claim(&here, "s2", "b", "codex"), (none.clone(), none));
    let ended = seen(1, false, Some("a"));
    assert_eq!(
        claim(&here, "s3", "a", "claude"),
        (seen(1, true, Some("a")), ended)
    );
    // Of an unknown provider, so possibly of this one.
    assert_eq!(claim(&here, "s4", "c", "").0, seen(2, true, Some("c")));
    // A first sign-in without a name.
    assert_eq!(claim(&here, "s5", "s5", "claude").0, seen(3, true, None));
}

#[test]
fn p2_11_login_statuses_evict_only_settled_sessions_oldest_first() {
    let status = |id: usize, outcome| LocalLoginStatus {
        session_id: id.to_string(),
        source_id: id.to_string(),
        provider: "claude".into(),
        isolated_home: PathBuf::new(),
        outcome,
    };
    let key = |id: usize| (PathBuf::from("/s"), id.to_string());
    let mut logins = LocalLogins::default();
    for id in 0..MAX_LOCAL_LOGIN_ENTRIES {
        let outcome = match id {
            3 | 7 => LocalLoginOutcome::Succeeded,
            _ => LocalLoginOutcome::Running,
        };
        assert!(logins.claim(key(id), status(id, outcome)));
    }
    let next = MAX_LOCAL_LOGIN_ENTRIES;
    assert!(logins.claim(key(next), status(next, LocalLoginOutcome::Running)));
    assert!(!logins.statuses.contains_key(&key(3)));
    assert!(logins.statuses.contains_key(&key(7)));
    assert!(logins.claim(key(next + 1), status(next + 1, LocalLoginOutcome::Running)));
    assert!(!logins.statuses.contains_key(&key(7)));
    assert!(!logins.claim(key(next + 2), status(next + 2, LocalLoginOutcome::Running)));
    assert_eq!(logins.statuses.len(), MAX_LOCAL_LOGIN_ENTRIES);
    assert_eq!(logins.order.len(), MAX_LOCAL_LOGIN_ENTRIES);
}

#[cfg(unix)]
#[tokio::test]
async fn p1_6_wait_local_login_wakes_on_the_terminal_status() {
    let state = PathBuf::from("/nonexistent/akort-wait-test");
    let running = LocalLoginStatus {
        session_id: "w1".into(),
        source_id: "w1".into(),
        provider: "claude".into(),
        isolated_home: PathBuf::new(),
        outcome: LocalLoginOutcome::Running,
    };
    assert!(claim_login(state.clone(), running.clone()));
    let pending = wait_local_login(&state, "w1", Duration::from_millis(50)).await;
    assert_eq!(pending.unwrap().outcome, LocalLoginOutcome::Running);
    let waiter = tokio::spawn({
        let state = state.clone();
        async move { wait_local_login(&state, "w1", Duration::from_secs(20)).await }
    });
    tokio::task::yield_now().await;
    update_login(
        &state,
        LocalLoginStatus {
            outcome: LocalLoginOutcome::Succeeded,
            ..running
        },
    );
    let done = tokio::time::timeout(Duration::from_secs(20), waiter)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.unwrap().outcome, LocalLoginOutcome::Succeeded);
}
