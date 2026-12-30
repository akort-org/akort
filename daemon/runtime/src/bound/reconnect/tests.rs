use std::path::PathBuf;

use akort_daemon_kernel::Io;
use rusqlite::params;

use super::*;
use crate::daemon::test_support::account_port::FakeAccountPort;
use crate::daemon::{Actor, Command, DaemonConfig};
use crate::error::Rejection;
use crate::routing::accounts::{
    LocalLoginOutcome, LocalLoginStatus, SourceBinding, claim_login, end_login, register_source,
    sync_routable_account_in_tx,
};
use crate::routing::cliproxy::{AuthFile, CliProxyError, ProxyReader, parse_auth_files};
use crate::storage::{Accepted, Tx};
use crate::test_support::TempDir;
use crate::v1::IssueCode;

const ID: &str = "work";
const AGAIN: &str = "sign in to this account again";

/// Answers every CLIProxy read with these files, or fails it.
struct Proxy(Option<Vec<AuthFile>>);

impl ProxyReader for Proxy {
    fn auth_files<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> Io<'a, Result<Vec<AuthFile>, CliProxyError>> {
        let files = self.0.clone().ok_or(CliProxyError::Transport);
        Box::pin(async move { files })
    }
}

struct Rig {
    daemon: Arc<AkortDaemon>,
    state: PathBuf,
    _dir: TempDir,
}

impl Rig {
    fn new() -> Self {
        Self::on(FakeAccountPort::new(Err("no CLI here".into())))
    }

    fn on(port: FakeAccountPort) -> Self {
        let dir = TempDir::new("reconnect-evidence");
        let state = std::fs::canonicalize(&dir.0).unwrap().join("state");
        let config = DaemonConfig::new(&state)
            .with_environment("env-local", "Local")
            .with_account_providers(Arc::new(port));
        Self {
            daemon: AkortDaemon::open(config).expect("open daemon"),
            state,
            _dir: dir,
        }
    }

    async fn host<R: Send + 'static>(
        &self,
        body: impl FnOnce(&mut Tx) -> Result<R, Rejection> + Send + 'static,
    ) -> Result<R, Rejection> {
        self.daemon.host(body).await.expect("host")
    }

    /// Adds an account that is on, disconnected and in an outage.
    async fn add(&self, provider: &'static str, id: &'static str, binding: SourceBinding<'static>) {
        let added = self.host(move |tx| {
            register_source(tx, provider, id, "", 0, binding).expect("register");
            disconnected(tx, id);
            Ok(())
        });
        added.await.expect("add the account");
    }

    async fn add_proxied(&self) {
        let added = self.host(|tx| {
            tx.sql
                .execute(
                    "INSERT INTO account_sources (account_id, provider, provider_account_id,
                       source_kind, priority, enabled, refresh_owner, base_url, secret_ref,
                       generation, created_at_ms, updated_at_ms)
                     VALUES (?1, 'claude', 'up', 'cliproxy', 0, 1, 'cliproxy',
                       'https://proxy.example', 'vault:claude/work', 1, 0, 0)",
                    params![ID],
                )
                .expect("insert the source");
            disconnected(tx, ID);
            Ok(())
        });
        added.await.expect("add the account");
    }

    fn login(&self, id: &str) -> PathBuf {
        self.state
            .join("accounts/claude")
            .join(id)
            .join("kept/first")
    }

    fn sign_in(&self, id: &str, text: &str) {
        let file = self.login(id);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }

    fn row(&self) -> (v1::Account, crate::state::AccountMeta) {
        self.daemon.read(|state| {
            let account = state.get::<v1::Account>(ID).cloned().expect("account");
            (account, state.internal.accounts[ID].clone())
        })
    }

    fn request(&self) -> v1::SetAccountStatusRequest {
        v1::SetAccountStatusRequest {
            harness_id: self.row().0.harness_key,
            account_id: ID.into(),
            status: Some(Status::AccountStatusActive as i32),
            drain_policy: Some(v1::AccountDrainPolicy::AccountDrainKeepPins as i32),
            idempotency_key: uuid::Uuid::now_v7().to_string(),
        }
    }

    /// The whole command, as a client sends it.
    async fn reconnect(&self) -> v1::Receipt {
        let sent = self.daemon.submit(&Actor::owner(), self.request()).await;
        sent.expect("submit")
    }

    async fn assert_refused(&self, code: IssueCode, reason: Option<&str>) {
        let before = self.row();
        let issue = self.reconnect().await.issue.expect("refused");
        assert_eq!(issue.code(), code, "{issue:?}");
        let provider = issue.provider.as_ref();
        assert_eq!(provider.map(|p| p.reason_code.as_str()), reason);
        assert_eq!(self.row(), before, "a refusal changes nothing");
    }

    async fn assert_reconnects(&self) {
        let receipt = self.reconnect().await;
        assert_eq!(receipt.phase(), v1::ReceiptPhase::Completed, "{receipt:?}");
        let (account, meta) = self.row();
        assert_eq!(account.status(), Status::AccountStatusActive);
        assert_eq!(account.health(), v1::AccountHealth::Unknown);
        assert_eq!(meta.outage_since_ms, None);
    }

    async fn assert_blocked_by(&self, holder: &str) {
        let before = self.row();
        let issue = self.reconnect().await.issue.expect("refused");
        assert_eq!(issue.code(), IssueCode::GateBlocked);
        assert_eq!(issue.blockers.expect("the blocker").id, holder);
        assert_eq!(self.row(), before, "a refusal changes nothing");
    }

    /// A sign-in into the account's home, as the writer claims it.
    fn sign_in_starts(&self) {
        let status = LocalLoginStatus {
            session_id: "s1".into(),
            source_id: ID.into(),
            provider: "claude".into(),
            isolated_home: PathBuf::new(),
            outcome: LocalLoginOutcome::Running,
        };
        assert!(claim_login(self.state.clone(), status));
    }

    /// The evidence with `files` at the proxy; `None` fails the read.
    async fn proxied(
        &self,
        files: Option<&str>,
    ) -> Result<Option<ReconnectEvidence>, AccountError> {
        let files = files.map(|json| parse_auth_files(json.as_bytes()).expect("auth files"));
        let pool = daemon_pool(&self.daemon, Arc::new(Proxy(files)), false).expect("pool");
        let collected = collect(&self.daemon, pool, ID).await;
        collected.map(|(evidence, _)| evidence)
    }
}

/// Mirrors the source of `id` into its account and disconnects that.
fn disconnected(tx: &mut Tx, id: &str) {
    let row = get(tx.sql, id).expect("read").expect("a source");
    sync_routable_account_in_tx(tx, &row);
    let mut account = tx.get::<v1::Account>(id).cloned().expect("account");
    account.status = Some(Status::AccountStatusDisconnected as i32);
    account.health = Some(v1::AccountHealth::Degraded as i32);
    tx.put(account);
    let meta = tx.internal().accounts.get_mut(id).expect("meta");
    meta.outage_since_ms = Some(1);
}

fn found(sign_in: SignIn) -> Option<ReconnectEvidence> {
    Some(ReconnectEvidence::Read {
        generation: 1,
        sign_in,
    })
}

#[tokio::test]
async fn a_local_account_reconnects_only_with_a_login_its_provider_accepts() {
    let rig = Rig::new();
    rig.add("claude", ID, SourceBinding::OwnHome).await;
    rig.assert_refused(IssueCode::GateBlocked, Some(AGAIN))
        .await;
    // The fake provider refuses an empty file.
    rig.sign_in(ID, "");
    rig.assert_refused(IssueCode::GateBlocked, Some(AGAIN))
        .await;
    rig.sign_in(ID, "key=me");
    rig.assert_reconnects().await;
}

#[tokio::test]
async fn a_missing_home_is_no_login_and_an_unreadable_one_is_an_error() {
    let rig = Rig::new();
    rig.add("claude", ID, SourceBinding::OwnHome).await;
    rig.sign_in(ID, "key=me");
    let file = rig.login(ID);
    let elsewhere = file.with_file_name("elsewhere");
    std::fs::rename(&file, &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &file).unwrap();
    rig.assert_refused(IssueCode::Unsupported, None).await;
    std::fs::remove_dir_all(rig.state.join("accounts/claude").join(ID)).unwrap();
    rig.assert_refused(IssueCode::GateBlocked, Some(AGAIN))
        .await;
}

#[tokio::test]
async fn a_login_that_another_account_holds_does_not_reconnect_this_one() {
    let rig = Rig::new();
    rig.add("claude", ID, SourceBinding::OwnHome).await;
    rig.add("claude", "other", SourceBinding::OwnHome).await;
    rig.sign_in(ID, "key=me");
    rig.sign_in("other", "key=me");
    rig.assert_blocked_by("other").await;
    let issue = rig.reconnect().await.issue.expect("refused");
    assert_eq!(issue.provider.expect("a reason").reason_code, AGAIN);
    rig.sign_in("other", "key=someone-else");
    rig.assert_reconnects().await;
}

#[tokio::test]
async fn an_unreadable_home_of_another_account_is_an_error_not_a_pass() {
    let rig = Rig::new();
    rig.add("claude", ID, SourceBinding::OwnHome).await;
    rig.add("claude", "other", SourceBinding::OwnHome).await;
    rig.sign_in(ID, "key=me");
    let other = rig.login("other");
    std::fs::create_dir_all(other.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(rig.login(ID), &other).unwrap();
    rig.assert_refused(IssueCode::Unsupported, None).await;
    // Its files name two people, so either could be this one.
    std::fs::remove_file(&other).unwrap();
    rig.sign_in("other", "key=one key=two");
    rig.assert_refused(IssueCode::Unsupported, None).await;
    std::fs::remove_dir_all(rig.state.join("accounts/claude/other")).unwrap();
    rig.assert_reconnects().await;
}

#[tokio::test]
async fn a_running_sign_in_blocks_the_reconnect_until_it_ends() {
    let rig = Rig::new();
    rig.add("claude", ID, SourceBinding::OwnHome).await;
    rig.sign_in(ID, "key=me");
    rig.sign_in_starts();
    rig.assert_blocked_by(ID).await;
    end_login(&rig.state, "s1", LocalLoginOutcome::Succeeded);
    rig.assert_reconnects().await;
}

#[tokio::test]
async fn a_sign_in_seen_only_by_the_transaction_blocks_the_reconnect() {
    let rig = Rig::new();
    rig.add("claude", ID, SourceBinding::OwnHome).await;
    rig.sign_in(ID, "key=me");
    let (request, owner) = (rig.request(), Actor::owner());
    let admission = request.admit(&rig.daemon, &owner);
    let admission = admission.expect("a reconnect is admitted").await;
    // No launch can get here while the admission lives; the transaction does not rely on that.
    rig.sign_in_starts();
    let before = rig.row();
    let refused = decide(&rig, request, Some(admission)).await.unwrap_err();
    assert_eq!(refused.code(), Some(IssueCode::GateBlocked));
    assert_eq!(refused.issue().blockers.as_ref().unwrap().id, ID);
    assert_eq!(rig.row(), before);
}

/// The whole sign-in, up to a login of another account in the home, waits until the reconnect is decided.
#[tokio::test]
async fn a_launch_during_the_reconnect_starts_only_after_its_decision() {
    let limit = std::time::Duration::from_secs(10);
    let script = "umask 077; mkdir -p \"$HOME/kept\"; echo key=them > \"$HOME/kept/first\"";
    let rig = Rig::on(FakeAccountPort::signing_in(script));
    rig.add("claude", ID, SourceBinding::OwnHome).await;
    rig.add("claude", "other", SourceBinding::OwnHome).await;
    rig.sign_in(ID, "key=me");
    rig.sign_in("other", "key=them");
    let owner = Actor::owner();
    let launch = v1::LaunchLocalAccountLoginRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: akort_proto::new_request_id(),
            target: Some(v1::Target {
                environment_id: "env-local".into(),
                ..Default::default()
            }),
            device_id: owner.device.clone(),
            ..Default::default()
        }),
        source_id: ID.into(),
        ..Default::default()
    };

    let request = rig.request();
    let admission = request.admit(&rig.daemon, &owner);
    let admission = admission.expect("a reconnect is admitted").await;
    let mut launched = Box::pin(rig.daemon.submit(&owner, launch));
    let short = std::time::Duration::from_millis(150);
    let early = tokio::time::timeout(short, launched.as_mut()).await;
    assert!(early.is_err(), "the launch waits for the account's lock");
    assert!(!login_pending(&rig.state, ID));
    assert_eq!(std::fs::read(rig.login(ID)).unwrap(), b"key=me");
    let decided = decide(&rig, request, Some(admission)).await;
    decided.expect("the login that was checked is still there");
    assert_eq!(rig.row().0.status(), Status::AccountStatusActive);

    let launched = tokio::time::timeout(limit, launched).await;
    let receipt = launched.expect("the lock is free").expect("launch");
    let session = receipt.result.expect("a session").id;
    let ended = crate::routing::accounts::wait_local_login(&rig.state, &session, limit).await;
    let ended = ended.expect("the session").outcome;
    assert_eq!(ended, LocalLoginOutcome::Succeeded);
    let left = rig.host(|tx| {
        disconnected(tx, ID);
        Ok(())
    });
    left.await.expect("disconnect");
    rig.assert_blocked_by("other").await;
}

#[tokio::test]
async fn an_endpoint_account_reconnects_while_its_endpoint_resolves() {
    let url = "https://gpu.example/v1";
    for (binding, resolves) in [
        (SourceBinding::Endpoint(url), true),
        (SourceBinding::KeyedEndpoint(url), false),
    ] {
        let rig = Rig::new();
        rig.add("local_v1", ID, binding).await;
        match resolves {
            true => rig.assert_reconnects().await,
            false => {
                rig.assert_refused(IssueCode::GateBlocked, Some(AGAIN))
                    .await
            }
        }
    }
}

#[tokio::test]
async fn a_proxied_account_needs_its_login_enabled_at_the_proxy() {
    let rig = Rig::new();
    rig.add_proxied().await;
    let on = r#"[{"auth_index":"work","provider":"claude"}]"#;
    let off = r#"[{"auth_index":"work","provider":"claude","disabled":true}]"#;
    let other = r#"[{"auth_index":"other","provider":"claude"}]"#;
    for (files, sign_in) in [
        (on, SignIn::Found),
        (off, SignIn::Missing),
        (other, SignIn::Missing),
    ] {
        let evidence = rig.proxied(Some(files)).await.expect("read");
        assert_eq!(evidence, found(sign_in), "{files}");
    }
    assert!(
        rig.proxied(None).await.is_err(),
        "a failed read proves nothing"
    );
    // This daemon has no vault, so its own reader fails.
    rig.assert_refused(IssueCode::Unsupported, None).await;
}

#[tokio::test]
async fn a_change_between_the_look_and_the_decision_is_a_conflict() {
    let rig = Rig::new();
    rig.add("claude", ID, SourceBinding::OwnHome).await;
    rig.sign_in(ID, "key=me");
    let request = rig.request();
    let owner = Actor::owner();
    let admission = request.admit(&rig.daemon, &owner);
    let admission = admission.expect("a reconnect is admitted").await;
    let moved = rig.host(|tx| {
        let sql = "UPDATE account_sources SET generation = generation + 1 WHERE account_id = ?1";
        assert_eq!(tx.sql.execute(sql, [ID]).expect("move"), 1);
        Ok(())
    });
    moved.await.expect("move the source on");
    let before = rig.row();
    let refused = decide(&rig, request, Some(admission)).await.unwrap_err();
    assert_eq!(refused.code(), Some(IssueCode::RevisionConflict));
    assert_eq!(rig.row(), before);
    rig.assert_reconnects().await;
}

#[tokio::test]
async fn an_account_disconnected_after_admission_is_never_passed_without_evidence() {
    let rig = Rig::new();
    rig.add("claude", ID, SourceBinding::OwnHome).await;
    rig.sign_in(ID, "key=me");
    rig.assert_reconnects().await;
    let request = rig.request();
    assert!(request.admit(&rig.daemon, &Actor::owner()).is_none());
    let left = rig.host(|tx| {
        disconnected(tx, ID);
        Ok(())
    });
    left.await.expect("disconnect");
    let before = rig.row();
    let refused = decide(&rig, request, None).await.unwrap_err();
    assert_eq!(refused.code(), Some(IssueCode::RevisionConflict));
    assert_eq!(rig.row(), before);
}

async fn decide(
    rig: &Rig,
    request: v1::SetAccountStatusRequest,
    admission: Option<crate::daemon::Admission>,
) -> Result<Accepted, Rejection> {
    let decided =
        rig.host(move |tx| v1::SetAccountStatusRequest::decide_admitted(tx, &request, admission));
    decided.await
}
