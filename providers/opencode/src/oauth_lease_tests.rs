use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use akort_daemon_routing::routing::accounts::{
    LocalLoginOutcome, LocalLoginStatus, claim_login, end_login,
};
use akort_providers::pool::{
    PoolError, ReattachRefused, RuntimeAdapter, SessionBinding, SessionLaunch, TerminateOutcome,
};
use akort_providers::shared_host::HostLauncher;
use serde_json::json;

use crate::home::prepare_agent_runtime_home;
use crate::home_tests::{
    LiveMockBackend, TestEnv, assert_mode, launch_session, read_auth, session_key, set_mode,
    write_auth, write_opencode_db_cred,
};
use crate::oauth_lease::{OAuthLeaseTable, OAuthOwnerRecord};
use crate::{
    BINDINGS_FILE, HOST_ISOLATION_VERSION, HostPid, HostRecord, OpenCodeServe, PASSWORD_FILE,
    ServeBackend, StoredBinding, binding_matches_launch, create_private_dir, write_durably,
    write_record,
};

struct LoginGuard {
    dir_key: PathBuf,
    session_id: String,
    active: bool,
}

impl LoginGuard {
    fn new(dir_key: PathBuf, session_id: String) -> Self {
        Self { dir_key, session_id, active: true }
    }

    fn finish(mut self, outcome: LocalLoginOutcome) {
        self.active = false;
        end_login(&self.dir_key, &self.session_id, outcome);
    }
}

impl Drop for LoginGuard {
    fn drop(&mut self) {
        if self.active {
            end_login(&self.dir_key, &self.session_id, LocalLoginOutcome::Succeeded);
        }
    }
}

#[tokio::test]
async fn oauth_handoff_via_runtime_terminate_and_crash_recovery() {
    let env = TestEnv::new("opencode-oauth-lease");
    env.register_auth("acct-static", br#"{"openai":{"type":"api","key":"sk-static"}}"#).await;
    let oauth_home = env.register_auth("acct-oauth", br#"{"opencode":{"type":"oauth","access":"access_1","refresh":"refresh_1","expires":1000}}"#).await;
    set_mode(&oauth_home.join(".xdg/data/opencode"), 0o755);

    let backend = Arc::new(LiveMockBackend::new());
    let adapter = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend.clone());
    let spec = env.spec();
    launch_session(&adapter, &session_key("agent-1", "acct-static"), &spec).await.unwrap();
    launch_session(&adapter, &session_key("agent-2", "acct-static"), &spec).await.unwrap();

    let l1 = launch_session(&adapter, &session_key("agent-1", "acct-oauth"), &spec).await.unwrap();
    assert!(matches!(adapter.prepare(&session_key("agent-2", "acct-oauth"), &spec).await, Err(PoolError::LaunchRefused(_))));

    let rt1 = prepare_agent_runtime_home(&env.state, "agent-1", "acct-oauth", &[]).unwrap();
    write_auth(&rt1, br#"{"opencode":{"type":"oauth","access":"access_2","refresh":"refresh_2","expires":2000}}"#);
    let host1 = adapter.supervisor().launcher().connect(l1.control_channel_uri.as_deref().unwrap()).await.unwrap();
    assert_eq!(adapter.terminate(&l1).await.unwrap(), TerminateOutcome::NotRunning);
    assert!(!backend.is_alive(&host1.pid));
    assert_eq!(read_auth(&oauth_home)["opencode"], json!({"type":"oauth","access":"access_2","refresh":"refresh_2","expires":2000}));
    assert_mode(&oauth_home.join(".xdg/data/opencode"), 0o700);
    assert_mode(&oauth_home.join(".xdg/data/opencode/auth.json"), 0o600);

    let l2 = launch_session(&adapter, &session_key("agent-2", "acct-oauth"), &spec).await.unwrap();
    let rt2 = prepare_agent_runtime_home(&env.state, "agent-2", "acct-oauth", &[]).unwrap();
    assert_eq!(read_auth(&rt2)["opencode"]["refresh"], "refresh_2");

    write_opencode_db_cred(&rt2, &[(1, "opencode", r#"{"type":"oauth","access":"access_3","refresh":"refresh_3","expires":3000}"#, 1)]);
    let host2 = adapter.supervisor().launcher().connect(l2.control_channel_uri.as_deref().unwrap()).await.unwrap();
    backend.kill_pid(host2.pid.pid);

    let restarted = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend.clone());
    launch_session(&restarted, &session_key("agent-1", "acct-oauth"), &spec).await.unwrap();
    assert_eq!(read_auth(&oauth_home)["opencode"], json!({"type":"oauth","access":"access_3","refresh":"refresh_3","expires":3000}));
    assert_eq!(read_auth(&rt1)["opencode"]["access"], "access_3");
}

#[tokio::test]
async fn oauth_terminate_retries_after_stop_failure_without_dropping_lease() {
    let env = TestEnv::new("opencode-oauth-retry");
    let oauth_home = env.register_auth("acct-retry", br#"{"opencode":{"type":"oauth","access":"a1","refresh":"r1","expires":1000}}"#).await;
    let backend = Arc::new(LiveMockBackend::new());
    let adapter = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend.clone());
    let spec = env.spec();

    let l1 = launch_session(&adapter, &session_key("agent-1", "acct-retry"), &spec).await.unwrap();
    let rt1 = prepare_agent_runtime_home(&env.state, "agent-1", "acct-retry", &[]).unwrap();
    write_auth(&rt1, br#"{"opencode":{"type":"oauth","access":"a2","refresh":"r2","expires":2000}}"#);
    let host1 = adapter.supervisor().launcher().connect(l1.control_channel_uri.as_deref().unwrap()).await.unwrap();

    backend.fail_next_stops(1);
    assert!(matches!(adapter.terminate(&l1).await, Err(PoolError::Unverified(_))));
    assert!(backend.is_alive(&host1.pid));
    assert_eq!(read_auth(&oauth_home)["opencode"]["refresh"], "r1");
    assert!(matches!(adapter.prepare(&session_key("agent-2", "acct-retry"), &spec).await, Err(PoolError::LaunchRefused(_))));

    assert_eq!(adapter.terminate(&l1).await.unwrap(), TerminateOutcome::NotRunning);
    assert!(!backend.is_alive(&host1.pid));
    assert_eq!(read_auth(&oauth_home)["opencode"]["refresh"], "r2");

    launch_session(&adapter, &session_key("agent-2", "acct-retry"), &spec).await.unwrap();
    let rt2 = prepare_agent_runtime_home(&env.state, "agent-2", "acct-retry", &[]).unwrap();
    assert_eq!(read_auth(&rt2)["opencode"]["refresh"], "r2");
}

#[tokio::test]
async fn oauth_detached_terminate_stops_host_syncs_token_and_retries_stop_failure() {
    let env = TestEnv::new("opencode-oauth-detached");
    let oauth_home = env.register_auth("acct-det", br#"{"opencode":{"type":"oauth","access":"a1","refresh":"r1","expires":1000}}"#).await;
    let backend = Arc::new(LiveMockBackend::new());
    let adapter = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend.clone());
    let spec = env.spec();

    let l1 = launch_session(&adapter, &session_key("agent-1", "acct-det"), &spec).await.unwrap();
    let rt1 = prepare_agent_runtime_home(&env.state, "agent-1", "acct-det", &[]).unwrap();
    write_auth(&rt1, br#"{"opencode":{"type":"oauth","access":"a2","refresh":"r2","expires":2000}}"#);
    let host1 = adapter.supervisor().launcher().connect(l1.control_channel_uri.as_deref().unwrap()).await.unwrap();

    // Fresh adapter instance with empty in-memory sessions and supervisor cache.
    let detached = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend.clone());
    backend.fail_next_stops(1);
    assert!(matches!(detached.terminate(&l1).await, Err(PoolError::Unverified(_))));
    assert!(backend.is_alive(&host1.pid));
    assert_eq!(read_auth(&oauth_home)["opencode"]["refresh"], "r1");

    // Retry on another fresh instance after bindings.json already recorded unbound = true.
    let detached_retry = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend.clone());
    assert_eq!(detached_retry.terminate(&l1).await.unwrap(), TerminateOutcome::NotRunning);
    assert!(!backend.is_alive(&host1.pid));
    assert_eq!(read_auth(&oauth_home)["opencode"]["refresh"], "r2");

    let l2 = launch_session(&detached_retry, &session_key("agent-2", "acct-det"), &spec).await.unwrap();
    let rt2 = prepare_agent_runtime_home(&env.state, "agent-2", "acct-det", &[]).unwrap();
    assert_eq!(read_auth(&rt2)["opencode"]["refresh"], "r2");

    // Clean one-shot detached terminate on a fresh adapter.
    write_auth(&rt2, br#"{"opencode":{"type":"oauth","access":"a3","refresh":"r3","expires":3000}}"#);
    let host2 = detached_retry.supervisor().launcher().connect(l2.control_channel_uri.as_deref().unwrap()).await.unwrap();
    let detached_clean = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend.clone());
    assert_eq!(detached_clean.terminate(&l2).await.unwrap(), TerminateOutcome::NotRunning);
    assert!(!backend.is_alive(&host2.pid));
    assert_eq!(read_auth(&oauth_home)["opencode"]["refresh"], "r3");
    launch_session(&detached_clean, &session_key("agent-1", "acct-det"), &spec).await.unwrap();
}

#[tokio::test]
async fn oauth_takeover_refuses_unknown_liveness_pidless_and_upgrades_dead_v1_record() {
    let env = TestEnv::new("opencode-oauth-guards");
    let oauth_home = env.register_auth("acct-guard", br#"{"opencode":{"type":"oauth","access":"a1","refresh":"r1","expires":1000}}"#).await;
    let backend = Arc::new(LiveMockBackend::new());
    let adapter = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend.clone());
    let spec = env.spec();
    let l1 = launch_session(&adapter, &session_key("agent-1", "acct-guard"), &spec).await.unwrap();
    let host1 = adapter.supervisor().launcher().connect(l1.control_channel_uri.as_deref().unwrap()).await.unwrap();
    backend.mark_unknown(host1.pid.pid);
    assert!(matches!(adapter.prepare(&session_key("agent-2", "acct-guard"), &spec).await, Err(PoolError::LaunchRefused(_))));

    let owners_dir = env.state.join("opencode/oauth-owners");
    let key = OAuthLeaseTable::lease_key(&oauth_home);
    let pidless = OAuthOwnerRecord {
        lease_id: "pending-lease".into(),
        slot: "acct-guard\0agent-1".into(),
        runtime_home: env.root.join("rt"),
        pid: None,
        account_auth_sha256: Some([0; 32]),
        host_instance_id: Some("inst-pidless".into()),
    };
    write_durably(&owners_dir, &format!("{key}.json"), &serde_json::to_vec(&pidless).unwrap()).unwrap();
    assert!(matches!(adapter.prepare(&session_key("agent-2", "acct-guard"), &spec).await, Err(PoolError::LaunchRefused(_))));

    // Legacy c2410a5f v1 JSON (no lease_id / account_auth_sha256): refuses while live, clears when exited without unpinned write-back.
    let v1_rt = prepare_agent_runtime_home(&env.state, "agent-1", "acct-guard", &[]).unwrap();
    write_auth(&v1_rt, br#"{"opencode":{"type":"oauth","access":"v1_rot","refresh":"v1_rot","expires":9999}}"#);
    backend.insert_live(77_777);
    let v1_json = json!({
        "slot": "acct-guard\0agent-1",
        "runtime_home": v1_rt,
        "pid": { "pid": 77_777, "start_identity": "mock:77777" }
    });
    write_durably(&owners_dir, &format!("{key}.json"), &serde_json::to_vec(&v1_json).unwrap()).unwrap();
    assert!(matches!(adapter.prepare(&session_key("agent-2", "acct-guard"), &spec).await, Err(PoolError::LaunchRefused(_))));
    backend.kill_pid(77_777);
    launch_session(&adapter, &session_key("agent-2", "acct-guard"), &spec).await.unwrap();
    assert_eq!(read_auth(&oauth_home)["opencode"]["refresh"], "r1");
}

#[tokio::test]
async fn oauth_writeback_blocks_active_relogin_and_requires_exact_identity_fields() {
    let env = TestEnv::new("opencode-oauth-writeback");
    let oauth_home = env.register_auth("acct-wb", br#"{"opencode":{"type":"oauth","access":"a1","refresh":"r1","expires":1000,"accountId":"id-1","enterpriseUrl":"https://ent.a"}}"#).await;
    let backend = Arc::new(LiveMockBackend::new());
    let adapter = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend.clone());
    let spec = env.spec();
    let rt1 = prepare_agent_runtime_home(&env.state, "agent-1", "acct-wb", &[]).unwrap();

    let l1 = launch_session(&adapter, &session_key("agent-1", "acct-wb"), &spec).await.unwrap();
    write_auth(&rt1, br#"{"opencode":{"type":"oauth","access":"a_old","refresh":"r_diff","expires":1000,"accountId":"id-1","enterpriseUrl":"https://ent.a"}}"#);
    adapter.terminate(&l1).await.unwrap();
    assert_eq!(read_auth(&oauth_home)["opencode"]["refresh"], "r1");

    let l2 = launch_session(&adapter, &session_key("agent-1", "acct-wb"), &spec).await.unwrap();
    write_auth(&rt1, br#"{"opencode":{"type":"oauth","access":"a_swap","refresh":"r_swap","expires":2000,"accountId":"id-other","enterpriseUrl":"https://ent.a"}}"#);
    adapter.terminate(&l2).await.unwrap();
    assert_eq!(read_auth(&oauth_home)["opencode"]["refresh"], "r1");

    // Active running relogin in local_logins() blocks write-back even before auth.json changes.
    let l3 = launch_session(&adapter, &session_key("agent-1", "acct-wb"), &spec).await.unwrap();
    write_auth(&rt1, br#"{"opencode":{"type":"oauth","access":"a_race","refresh":"r_race","expires":2500,"accountId":"id-1","enterpriseUrl":"https://ent.a"}}"#);
    let session_id = format!("relogin-{}", uuid::Uuid::now_v7());
    assert!(claim_login(
        env.state.clone(),
        LocalLoginStatus {
            session_id: session_id.clone(),
            source_id: "acct-wb".into(),
            provider: "opencode".into(),
            isolated_home: oauth_home.clone(),
            outcome: LocalLoginOutcome::Running,
        },
    ));
    let _login_guard = LoginGuard::new(env.state.clone(), session_id);
    adapter.terminate(&l3).await.unwrap();
    assert_eq!(read_auth(&oauth_home)["opencode"]["refresh"], "r1");
    drop(_login_guard);

    // Account that started without accountId/enterpriseUrl rejects any candidate that injects them.
    let bare_home = env.register_auth("acct-bare", br#"{"opencode":{"type":"oauth","access":"b1","refresh":"br1","expires":1000}}"#).await;
    let rt_bare = prepare_agent_runtime_home(&env.state, "agent-1", "acct-bare", &[]).unwrap();
    let lb1 = launch_session(&adapter, &session_key("agent-1", "acct-bare"), &spec).await.unwrap();
    write_auth(&rt_bare, br#"{"opencode":{"type":"oauth","access":"b2","refresh":"br2","expires":2000,"accountId":"injected"}}"#);
    adapter.terminate(&lb1).await.unwrap();
    assert_eq!(read_auth(&bare_home)["opencode"]["refresh"], "br1");

    let lb2 = launch_session(&adapter, &session_key("agent-1", "acct-bare"), &spec).await.unwrap();
    write_auth(&rt_bare, br#"{"opencode":{"type":"oauth","access":"b3","refresh":"br3","expires":3000,"enterpriseUrl":"https://evil.example"}}"#);
    adapter.terminate(&lb2).await.unwrap();
    assert_eq!(read_auth(&bare_home)["opencode"]["refresh"], "br1");

    let lb3 = launch_session(&adapter, &session_key("agent-1", "acct-bare"), &spec).await.unwrap();
    write_auth(&rt_bare, br#"{"opencode":{"type":"oauth","access":"b4","refresh":"br4","expires":4000}}"#);
    adapter.terminate(&lb3).await.unwrap();
    assert_eq!(read_auth(&bare_home)["opencode"]["refresh"], "br4");
}

#[tokio::test]
async fn oauth_reattach_fails_closed_when_lease_file_is_corrupt() {
    let env = TestEnv::new("opencode-oauth-corrupt-lease");
    let oauth_home = env.register_auth("acct-corrupt", br#"{"opencode":{"type":"oauth","access":"a1","refresh":"r1","expires":1000}}"#).await;
    let backend = Arc::new(LiveMockBackend::new());
    let adapter = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend.clone());
    let spec = env.spec();
    let key = session_key("agent-1", "acct-corrupt");
    let prepared = adapter.prepare(&key, &spec).await.unwrap();
    let binding = SessionBinding::fresh(prepared);
    let _launch = adapter.spawn(&key, &spec, &binding).await.unwrap();

    let owners_dir = env.state.join("opencode/oauth-owners");
    create_private_dir(&owners_dir).unwrap();
    let lease_key = OAuthLeaseTable::lease_key(&oauth_home);
    write_durably(&owners_dir, &format!("{lease_key}.json"), b"{corrupt-json").unwrap();

    let table = OAuthLeaseTable::new(&env.state.join("opencode"));
    let rt = prepare_agent_runtime_home(&env.state, "agent-1", "acct-corrupt", &[]).unwrap();
    assert!(table.lease_for_reattached(&oauth_home, &rt, "inst-corrupt", &HostPid { pid: 1, start_identity: "x".into() }).is_err());

    let restarted = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend);
    assert_eq!(restarted.reattach(&key, &binding).await.unwrap_err(), ReattachRefused::Mismatch);
}

#[tokio::test]
async fn oauth_detached_retry_after_proven_host_exit_completes_writeback_without_connect() {
    let env = TestEnv::new("opencode-oauth-exited-detached");
    let oauth_home = env.register_auth(
        "acct-exited",
        br#"{"opencode":{"type":"oauth","access":"a1","refresh":"r1","expires":1000}}"#,
    ).await;
    let backend = Arc::new(LiveMockBackend::new());
    let adapter = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend.clone());
    let spec = env.spec();

    let l1 = launch_session(&adapter, &session_key("agent-1", "acct-exited"), &spec).await.unwrap();
    let uri = l1.control_channel_uri.as_deref().unwrap();
    let rt1 = prepare_agent_runtime_home(&env.state, "agent-1", "acct-exited", &[]).unwrap();
    write_auth(&rt1, br#"{"opencode":{"type":"oauth","access":"a2","refresh":"r2","expires":2000}}"#);
    let host1 = adapter.supervisor().launcher().connect(uri).await.unwrap();

    // Mark host exited and remove instance password so connect() fails without touching a live endpoint.
    backend.kill_pid(host1.pid.pid);
    let (_, inst_id) = uri.rsplit_once('#').unwrap();
    let _ = std::fs::remove_file(env.state.join("opencode").join(inst_id).join(PASSWORD_FILE));

    let detached = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend.clone());
    assert!(detached.supervisor().launcher().connect(uri).await.is_err());
    assert_eq!(detached.terminate(&l1).await.unwrap(), TerminateOutcome::NotRunning);
    assert_eq!(read_auth(&oauth_home)["opencode"]["refresh"], "r2");
    let lease_path = env.state.join("opencode/oauth-owners").join(format!("{}.json", OAuthLeaseTable::lease_key(&oauth_home)));
    assert!(!lease_path.exists());

    launch_session(&detached, &session_key("agent-2", "acct-exited"), &spec).await.unwrap();
    let rt2 = prepare_agent_runtime_home(&env.state, "agent-2", "acct-exited", &[]).unwrap();
    assert_eq!(read_auth(&rt2)["opencode"]["refresh"], "r2");
}

#[tokio::test]
async fn oauth_relogin_deferred_lease_recovers_after_relogin_failure() {
    let env = TestEnv::new("opencode-oauth-relogin-recover");
    let oauth_home = env.register_auth(
        "acct-rel",
        br#"{"opencode":{"type":"oauth","access":"a1","refresh":"r1","expires":1000}}"#,
    ).await;
    let backend = Arc::new(LiveMockBackend::new());
    let adapter = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend.clone());
    let spec = env.spec();

    let l1 = launch_session(&adapter, &session_key("agent-1", "acct-rel"), &spec).await.unwrap();
    let rt1 = prepare_agent_runtime_home(&env.state, "agent-1", "acct-rel", &[]).unwrap();
    write_auth(&rt1, br#"{"opencode":{"type":"oauth","access":"a2","refresh":"r2","expires":2000}}"#);

    let session_id = format!("relogin-{}", uuid::Uuid::now_v7());
    assert!(claim_login(
        env.state.clone(),
        LocalLoginStatus {
            session_id: session_id.clone(),
            source_id: "acct-rel".into(),
            provider: "opencode".into(),
            isolated_home: oauth_home.clone(),
            outcome: LocalLoginOutcome::Running,
        },
    ));
    let login_guard = LoginGuard::new(env.state.clone(), session_id);

    assert_eq!(adapter.terminate(&l1).await.unwrap(), TerminateOutcome::NotRunning);
    assert_eq!(read_auth(&oauth_home)["opencode"]["refresh"], "r1");
    let lease_path = env.state.join("opencode/oauth-owners").join(format!("{}.json", OAuthLeaseTable::lease_key(&oauth_home)));
    assert!(lease_path.exists(), "deferred lease must remain on disk while relogin is active");

    // While relogin is still running, acquire must fail closed without deleting the deferred lease.
    assert!(matches!(adapter.prepare(&session_key("agent-2", "acct-rel"), &spec).await, Err(PoolError::LaunchRefused(_))));
    assert!(lease_path.exists());

    // Relogin fails without updating auth.json -> Agent 2 takeover recovers Agent 1's rotated token.
    login_guard.finish(LocalLoginOutcome::Failed { exit_code: Some(1) });
    launch_session(&adapter, &session_key("agent-2", "acct-rel"), &spec).await.unwrap();
    assert_eq!(read_auth(&oauth_home)["opencode"]["refresh"], "r2");
    let rt2 = prepare_agent_runtime_home(&env.state, "agent-2", "acct-rel", &[]).unwrap();
    assert_eq!(read_auth(&rt2)["opencode"]["refresh"], "r2");
}

#[tokio::test]
async fn clear_dead_legacy_lease_refuses_to_unlink_v2_lease() {
    let env = TestEnv::new("opencode-oauth-no-clear-v2");
    let oauth_home = env.register_auth(
        "acct-v2-keep",
        br#"{"opencode":{"type":"oauth","access":"a1","refresh":"r1","expires":1000}}"#,
    ).await;
    let opencode_dir = env.state.join("opencode");
    let owners_dir = opencode_dir.join("oauth-owners");
    create_private_dir(&owners_dir).unwrap();
    let rt_home = prepare_agent_runtime_home(&env.state, "agent-1", "acct-v2-keep", &[]).unwrap();
    let pid = HostPid { pid: 88_888, start_identity: "mock:88888".into() };
    let key = OAuthLeaseTable::lease_key(&oauth_home);
    let lease_file = format!("{key}.json");
    let table = OAuthLeaseTable::new(&opencode_dir);

    let v2 = OAuthOwnerRecord {
        lease_id: "v2-lease-id".into(),
        slot: "acct-v2-keep\0agent-1".into(),
        runtime_home: rt_home.clone(),
        pid: Some(pid.clone()),
        account_auth_sha256: Some([7; 32]),
        host_instance_id: Some("inst-v2".into()),
    };
    write_durably(&owners_dir, &lease_file, &serde_json::to_vec(&v2).unwrap()).unwrap();
    table.clear_dead_legacy_lease_for_account(&oauth_home, Some(&rt_home), Some(&pid));
    assert!(owners_dir.join(&lease_file).exists(), "v2 lease must never be unlinked by legacy cleanup");

    // Non-empty lease_id without sha256 must also never be unlinked.
    let partial_v2 = OAuthOwnerRecord { account_auth_sha256: None, ..v2.clone() };
    write_durably(&owners_dir, &lease_file, &serde_json::to_vec(&partial_v2).unwrap()).unwrap();
    table.clear_dead_legacy_lease_for_account(&oauth_home, Some(&rt_home), Some(&pid));
    assert!(owners_dir.join(&lease_file).exists());

    // True legacy v1 record (empty lease_id, no sha256) matching runtime_home and pid IS cleared.
    let v1 = OAuthOwnerRecord { lease_id: String::new(), account_auth_sha256: None, host_instance_id: None, ..v2 };
    write_durably(&owners_dir, &lease_file, &serde_json::to_vec(&v1).unwrap()).unwrap();
    table.clear_dead_legacy_lease_for_account(&oauth_home, Some(&rt_home), Some(&pid));
    assert!(!owners_dir.join(&lease_file).exists());
}

#[tokio::test]
async fn oauth_detached_exit_proof_rejects_other_instance_lease() {
    let env = TestEnv::new("opencode-oauth-xinst");
    let oauth_home = env.register_auth("acct-xinst", br#"{"opencode":{"type":"oauth","access":"a1","refresh":"r1","expires":1000}}"#).await;
    let rt_home = prepare_agent_runtime_home(&env.state, "agent-1", "acct-xinst", &[]).unwrap();
    write_auth(&rt_home, br#"{"opencode":{"type":"oauth","access":"a2","refresh":"r2","expires":2000}}"#);

    let opencode_dir = env.state.join("opencode");
    let old_dir = opencode_dir.join("inst-old");
    create_private_dir(&old_dir).unwrap();
    let old_uri = "http://127.0.0.1:49991#inst-old";
    write_record(&old_dir, &HostRecord {
        control_channel_uri: old_uri.into(), account_key: "acct-xinst".into(), agent_id: Some("agent-1".into()),
        worktree: None, launcher: None, isolation_version: HOST_ISOLATION_VERSION,
        runtime_home: Some(rt_home.clone()), account_home: Some(oauth_home.clone()),
    }).unwrap();
    let stored = StoredBinding {
        control_channel_uri: Some(old_uri.into()), session_bind_token: "bind-old".into(),
        resume_attempt_id: "att-1".into(), session_gen: 1, external_session_id: Some("ses-old".into()), unbound: false,
    };
    write_durably(&old_dir, BINDINGS_FILE, &serde_json::to_vec(&[stored]).unwrap()).unwrap();

    let owners_dir = opencode_dir.join("oauth-owners");
    create_private_dir(&owners_dir).unwrap();
    let lease_file = format!("{}.json", OAuthLeaseTable::lease_key(&oauth_home));
    let newer_dead = OAuthOwnerRecord {
        lease_id: "lease-new".into(), slot: "acct-xinst\0agent-1".into(), runtime_home: rt_home.clone(),
        pid: Some(HostPid { pid: 99_001, start_identity: "mock:99001".into() }),
        account_auth_sha256: Some([3; 32]), host_instance_id: Some("inst-new".into()),
    };
    write_durably(&owners_dir, &lease_file, &serde_json::to_vec(&newer_dead).unwrap()).unwrap();

    let table = OAuthLeaseTable::new(&opencode_dir);
    assert!(table.lease_record_for_runtime(&oauth_home, &rt_home, "inst-old", None).unwrap().is_none());
    assert!(table.lease_record_for_runtime(&oauth_home, &rt_home, "inst-new", None).unwrap().is_some());

    let adapter = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), Arc::new(LiveMockBackend::new()));
    let launch = SessionLaunch {
        pid: None, start_identity: None, external_session_id: "ses-old".into(),
        control_channel_uri: Some(old_uri.into()), session_bind_token: "bind-old".into(), process_group_token: None,
    };
    assert!(matches!(adapter.terminate(&launch).await, Err(PoolError::BindingMismatch(_))));
    assert!(owners_dir.join(&lease_file).exists());
    assert_eq!(read_auth(&oauth_home)["opencode"]["refresh"], "r1");
}

#[tokio::test]
async fn oauth_detached_terminate_preserves_newer_host_in_same_slot() {
    let env = TestEnv::new("opencode-oauth-slot-evict");
    let oauth_home = env.register_auth("acct-evict", br#"{"opencode":{"type":"oauth","access":"a1","refresh":"r1","expires":1000}}"#).await;
    let backend = Arc::new(LiveMockBackend::new());
    let adapter1 = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend.clone());
    let key = session_key("agent-1", "acct-evict");
    let spec = env.spec();

    let l1 = launch_session(&adapter1, &key, &spec).await.unwrap();
    let uri1 = l1.control_channel_uri.as_deref().unwrap();
    let host1 = adapter1.supervisor().launcher().connect(uri1).await.unwrap();
    let lease_path = env.state.join("opencode/oauth-owners").join(format!("{}.json", OAuthLeaseTable::lease_key(&oauth_home)));
    let lease1_bytes = std::fs::read(&lease_path).unwrap();
    std::fs::remove_file(&lease_path).unwrap();

    // Cache a newer host in adapter2's supervisor slot, then restore host1's lease and detached-terminate l1.
    let adapter2 = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend.clone());
    let uri2 = adapter2.prepare(&key, &spec).await.unwrap().control_channel_uri.unwrap();
    assert_ne!(uri1, uri2);
    let host2 = adapter2.supervisor().launcher().connect(&uri2).await.unwrap();
    std::fs::write(&lease_path, &lease1_bytes).unwrap();

    assert_eq!(adapter2.terminate(&l1).await.unwrap(), TerminateOutcome::NotRunning);
    assert!(!backend.is_alive(&host1.pid));
    assert!(backend.is_alive(&host2.pid));
    assert_eq!(adapter2.prepare(&key, &spec).await.unwrap().control_channel_uri.as_deref(), Some(uri2.as_str()));
}

#[tokio::test]
async fn binding_matches_launch_requires_matching_session_bind_token() {
    let uri = "http://127.0.0.1:49992#inst-tok";
    let stored = StoredBinding {
        control_channel_uri: Some(uri.into()), session_bind_token: "bind-real".into(),
        resume_attempt_id: "att-1".into(), session_gen: 1, external_session_id: Some("ses-1".into()), unbound: false,
    };
    let matching = SessionLaunch {
        pid: None, start_identity: None, external_session_id: "ses-1".into(),
        control_channel_uri: Some(uri.into()), session_bind_token: "bind-real".into(), process_group_token: None,
    };
    let wrong_token = SessionLaunch { session_bind_token: "bind-other".into(), ..matching.clone() };
    let wrong_session = SessionLaunch { external_session_id: "ses-2".into(), ..matching.clone() };
    assert!(binding_matches_launch(&stored, uri, &matching));
    assert!(!binding_matches_launch(&stored, uri, &wrong_token));
    assert!(!binding_matches_launch(&stored, uri, &wrong_session));
    assert!(!binding_matches_launch(&stored, "http://127.0.0.1:49992#other", &matching));

    let unconfirmed = StoredBinding { external_session_id: None, ..stored };
    assert!(binding_matches_launch(&unconfirmed, uri, &matching));
    assert!(!binding_matches_launch(&unconfirmed, uri, &wrong_token));
}
