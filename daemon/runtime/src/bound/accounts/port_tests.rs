//! Imports, endpoints and sign-ins of a whole daemon on a fake provider port.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use super::*;
use crate::bound::login_code;
use crate::daemon::test_support::account_port::FakeAccountPort;
use crate::daemon::{Actor, DaemonConfig};
use crate::error::{Rejection, invalid};
use crate::fixture::ids;
use crate::routing::accounts::{admit_login, clear_local_login_config, set_local_login_config};
use crate::test_support::TempDir;

mod one_login;

const LIMIT: Duration = Duration::from_secs(10);
const ACCOUNT: &str = "claude-acct:00000000-0000-4000-8000-000000000001";
const OTHER: &str = "claude-acct:00000000-0000-4000-8000-000000000002";

struct Host {
    daemon: Arc<AkortDaemon>,
    state: PathBuf,
    user: PathBuf,
    _dir: TempDir,
}

impl Host {
    fn new(port: FakeAccountPort) -> Self {
        let dir = TempDir::new("account-port");
        let root = std::fs::canonicalize(&dir.0).unwrap();
        let (state, user) = (root.join("state"), root.join("user"));
        std::fs::create_dir_all(&user).unwrap();
        Self {
            daemon: Self::open(&state, &user, port),
            state,
            user,
            _dir: dir,
        }
    }

    fn open(state: &Path, user: &Path, port: FakeAccountPort) -> Arc<AkortDaemon> {
        let config = DaemonConfig::new(state)
            .with_environment(ids::ENV_LOCAL, "Local")
            .with_account_providers(Arc::new(port))
            .with_user_home(Some(user.to_path_buf()));
        AkortDaemon::open(config).expect("open daemon")
    }

    fn receipt(&self) -> LoginReceipt {
        let accepted = v1::Receipt {
            phase: Some(v1::ReceiptPhase::Accepted as i32),
            ..Default::default()
        };
        LoginReceipt::new(Arc::downgrade(&self.daemon), &Actor::owner(), &accepted)
    }

    fn home(&self, id: &str) -> PathBuf {
        self.state.join("accounts/claude").join(id)
    }

    /// A login folder of the user's own CLI.
    fn login(&self, name: &str, first: &str, second: &str) -> PathBuf {
        let folder = self.user.join(name);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("first"), first).unwrap();
        std::fs::write(folder.join("second"), second).unwrap();
        folder
    }

    async fn add(&self, request: v1::AddAccountSourceRequest) -> v1::Receipt {
        let added = self.daemon.submit(&Actor::owner(), request).await;
        added.expect("submit add")
    }

    async fn row(&self, id: &str) -> Option<AccountSource> {
        let id = id.to_owned();
        let row = writer_read(&self.daemon, move |sql| get(sql, &id)).await;
        row.expect("read the account")
    }

    fn target(&self, provider: &str, name: Option<&str>) -> LoginTarget {
        LoginTarget {
            state_dir: self.state.clone(),
            database: self.daemon.database_path().to_path_buf(),
            source_id: String::new(),
            provider: provider.into(),
            named: name.map(|name| NamedLogin::new(&self.daemon, provider, name).unwrap()),
            providers: Arc::clone(self.daemon.account_providers()),
            user_home: self.daemon.user_home().map(Path::to_path_buf),
        }
    }

    async fn sign_in(&self, name: &str) -> (LocalLoginOutcome, LoginEnd) {
        let receipt = self.receipt();
        let status = LocalLoginStatus {
            session_id: "s1".into(),
            source_id: String::new(),
            provider: "claude".into(),
            isolated_home: PathBuf::new(),
            outcome: LocalLoginOutcome::Running,
        };
        let target = self.target("claude", Some(name));
        let request_id = akort_proto::new_request_id();
        let code = LoginCode::open(
            &self.state,
            &Actor::owner(),
            &request_id,
            "s1",
            None,
            self.daemon.shutdown_receiver(),
        );
        let code = Arc::new(code);
        let login = finish_local_login(self.state.clone(), target, status, Some(receipt), code);
        tokio::time::timeout(LIMIT, login).await.expect("bounded")
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        clear_local_login_config(&self.state);
        self.daemon.shutdown();
    }
}

fn port() -> FakeAccountPort {
    FakeAccountPort::signing_in("exit 0")
}

fn meta() -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        client_request_id: akort_proto::new_request_id(),
        target: Some(v1::Target {
            environment_id: ids::ENV_LOCAL.into(),
            ..Default::default()
        }),
        expected_revision: 0,
        device_id: Actor::owner().device,
    })
}

fn add_request(provider: &str, id: &str, import: Option<&Path>) -> v1::AddAccountSourceRequest {
    v1::AddAccountSourceRequest {
        meta: meta(),
        source: Some(v1::AccountSource {
            r#ref: Some(v1::Ref {
                kind: "account_sources".into(),
                id: id.into(),
                ..Default::default()
            }),
            kind: Some(v1::AccountSourceKind::Local as i32),
            harness_key: provider.into(),
            enabled: true,
            upstream_identity: format!("local:{provider}:{id}"),
            refresh_owner: Some(v1::AccountRefreshOwner::LocalHarness as i32),
            generation: 1,
            ..Default::default()
        }),
        import_source_path: import.map(|path| path.to_str().unwrap().to_owned()),
        ..Default::default()
    }
}

fn endpoint_request(provider: &str, id: &str) -> v1::AddAccountSourceRequest {
    let mut request = add_request(provider, id, None);
    let source = request.source.as_mut().unwrap();
    source.kind = Some(v1::AccountSourceKind::Custom as i32);
    source.base_url = Some("http://127.0.0.1:9".into());
    source.refresh_owner = Some(v1::AccountRefreshOwner::None as i32);
    request
}

fn is_rejected(receipt: &v1::Receipt) -> bool {
    receipt.phase == Some(v1::ReceiptPhase::Rejected as i32)
}

fn reason<T>(prepared: Result<T, LocalLoginOutcome>) -> String {
    match prepared {
        Err(LocalLoginOutcome::Refused { reason }) => reason.into_owned(),
        Err(other) => panic!("not a refusal: {other:?}"),
        Ok(_) => panic!("the sign-in was not refused"),
    }
}

#[tokio::test]
async fn boot_installs_the_ports_catalog() {
    let mut host = Host::new(port());
    let keys = |daemon: &AkortDaemon| {
        daemon.read(|state| {
            let entries = state.providers.entries().iter();
            entries
                .map(|entry| entry.meta.account_key)
                .collect::<Vec<_>>()
        })
    };
    let installed = ["claude", "opencode", "local_v1"];
    assert_eq!(keys(&host.daemon), installed);
    host.daemon.shutdown();
    host.daemon = Host::open(&host.state, &host.user, port());
    assert_eq!(
        keys(&host.daemon),
        installed,
        "also over an existing ledger"
    );
    assert_eq!(host.daemon.user_home(), Some(host.user.as_path()));
}

#[tokio::test]
async fn an_import_copies_every_login_file_and_stores_the_identity_they_prove() {
    let host = Host::new(port());
    let text = format!("key={ACCOUNT}");
    let source = host.login(".claude", &text, &text);
    let added = host.add(add_request("claude", "a1", Some(&source))).await;
    assert_eq!(added.phase, Some(v1::ReceiptPhase::Completed as i32));
    assert_eq!(host.row("a1").await.unwrap().provider_account_id, ACCOUNT);
    for file in ["first", "second"] {
        let copied = std::fs::read_to_string(host.home("a1").join("kept").join(file)).unwrap();
        assert_eq!(copied, text);
        assert_eq!(std::fs::read_to_string(source.join(file)).unwrap(), text);
    }

    let again = host.add(add_request("claude", "a2", Some(&source))).await;
    assert!(is_rejected(&again), "the same login under a second name");
    assert_eq!(again.issue.unwrap().blockers.unwrap().id, "a1");
    assert!(!host.home("a2").exists());
}

#[tokio::test]
async fn an_import_whose_files_name_two_accounts_is_refused() {
    let host = Host::new(port());
    let (first, second) = (format!("key={ACCOUNT}"), format!("key={OTHER}"));
    let source = host.login(".claude", &first, &second);
    assert!(is_rejected(
        &host.add(add_request("claude", "a1", Some(&source))).await
    ));
    assert!(host.row("a1").await.is_none());
    assert!(!host.home("a1").exists());
}

#[tokio::test]
async fn an_import_undone_by_a_later_step_leaves_no_file_and_no_home() {
    let host = Host::new(port());
    let source = host.login(".claude", "token", "token");
    let request = add_request("claude", "a1", Some(&source));
    let admitted = admit_add_account_source(&host.daemon, &Actor::owner(), &request).await;
    let copied = host.home("a1").join("kept/second");
    let undone: Result<(), Rejection> = host
        .daemon
        .host(move |tx| {
            add_account_source(tx, &request, admitted)?;
            assert!(copied.is_file(), "written before the later step");
            Err(invalid())
        })
        .await
        .unwrap();
    assert!(undone.is_err());
    assert!(host.row("a1").await.is_none());
    assert!(!host.home("a1").exists());
}

#[tokio::test]
async fn a_failed_copy_keeps_the_login_that_was_already_in_the_home() {
    let host = Host::new(port());
    let source = host.login(".claude", "token", "token");
    let pool = daemon_pool(&host.daemon, daemon_reader(&host.daemon), true).unwrap();
    let home = pool.prepare_local_home("claude", "a1").unwrap();
    let kept = home.join("kept");
    std::fs::create_dir(&kept).unwrap();
    std::fs::set_permissions(&kept, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    std::fs::write(kept.join("second"), "older").unwrap();
    assert!(is_rejected(
        &host.add(add_request("claude", "a1", Some(&source))).await
    ));
    assert_eq!(
        std::fs::read_to_string(kept.join("second")).unwrap(),
        "older"
    );
    assert!(!kept.join("first").exists());
    assert!(host.row("a1").await.is_none());
}

#[tokio::test]
async fn a_custom_account_needs_a_provider_that_takes_an_endpoint() {
    let host = Host::new(port());
    for provider in ["claude", "opencode", "codex"] {
        let refused = host.add(endpoint_request(provider, "e1")).await;
        assert!(is_rejected(&refused), "{provider}");
        assert!(host.row("e1").await.is_none());
    }
    let added = host.add(endpoint_request("local_v1", "e1")).await;
    assert_eq!(added.phase, Some(v1::ReceiptPhase::Completed as i32));
}

#[tokio::test]
async fn a_sign_in_without_a_hook_is_refused_before_any_home() {
    let host = Host::new(port());
    for name in [None, Some("Work")] {
        let prepared = prepare_login(&host.target("opencode", name), "s1", None);
        assert_eq!(reason(prepared), NO_CLI_LOGIN);
    }
    assert!(!host.state.join("accounts").exists());

    let login = |provider: &str| v1::LaunchLocalAccountLoginRequest {
        meta: meta(),
        provider_key: provider.into(),
        account_name: Some("Work".into()),
        ..Default::default()
    };
    let refused = host.daemon.submit(&Actor::owner(), login("opencode")).await;
    let issue = refused.unwrap().issue.expect("refused");
    assert_eq!(issue.code, Some(v1::IssueCode::Unsupported as i32));

    let command = LocalLoginCommand {
        binary: "/bin/true".into(),
        args: Vec::new(),
    };
    let config = LocalLoginConfig {
        commands: BTreeMap::from([("opencode".to_owned(), command.clone())]),
        timeout: LIMIT,
    };
    set_local_login_config(&host.state, config.clone());
    let prepared = prepare_login(&host.target("opencode", None), "s1", Some(&config));
    let prepared = prepared.unwrap_or_else(|_| panic!("an override decides alone"));
    assert_eq!(prepared.command, command);
    let refused = prepare_login(&host.target("claude", None), "s1", Some(&config));
    assert_eq!(reason(refused), NO_CLI_LOGIN);
}

#[tokio::test]
async fn a_sign_in_whose_cli_cannot_run_says_why_and_leaves_no_home() {
    let host = Host::new(FakeAccountPort::new(Err("no CLI on this machine".into())));
    let prepared = prepare_login(&host.target("claude", None), "s1", None);
    assert_eq!(reason(prepared), "no CLI on this machine");
    assert!(!host.home("s1").exists());

    let (outcome, end) = host.sign_in("Work").await;
    assert_eq!(reason::<()>(Err(outcome)), "no CLI on this machine");
    assert!(matches!(end, LoginEnd::Failed(_)));
    assert!(!host.home("claude-work").exists());
}

#[tokio::test]
async fn a_signed_in_home_is_added_unless_its_files_name_two_accounts() {
    let script = format!(
        "umask 077; mkdir \"$HOME/kept\"; echo key={ACCOUNT} > \"$HOME/kept/first\"; echo key={OTHER} > \"$HOME/kept/second\""
    );
    let host = Host::new(FakeAccountPort::signing_in(&script));
    let (outcome, end) = host.sign_in("Work").await;
    assert!(reason::<()>(Err(outcome)).contains("name two accounts"));
    assert!(matches!(end, LoginEnd::Refused(_)));
    assert!(!host.home("claude-work").exists());
    assert!(host.row("claude-work").await.is_none());

    let script =
        format!("umask 077; mkdir \"$HOME/kept\"; echo key={ACCOUNT} > \"$HOME/kept/first\"");
    let host = Host::new(FakeAccountPort::signing_in(&script));
    let (outcome, end) = host.sign_in("Work").await;
    assert_eq!(outcome, LocalLoginOutcome::Succeeded);
    assert!(matches!(end, LoginEnd::Settled));
    let row = host.row("claude-work").await.unwrap();
    assert_eq!(row.provider_account_id, ACCOUNT);
}

/// Leaves `name=text` in the home of `id`, as an unfinished sign-in would.
fn leave(host: &Host, id: &str, name: &str, text: &str) {
    let pool = daemon_pool(&host.daemon, daemon_reader(&host.daemon), true).unwrap();
    let kept = pool.create_local_home("claude", id).unwrap().0.join("kept");
    std::fs::create_dir_all(&kept).unwrap();
    std::fs::set_permissions(&kept, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    std::fs::write(kept.join(name), text).unwrap();
}

#[tokio::test]
async fn a_conflict_with_a_leftover_file_removes_the_folder_so_a_retry_works() {
    let script =
        format!("umask 077; mkdir -p \"$HOME/kept\"; echo key={ACCOUNT} > \"$HOME/kept/first\"");
    let host = Host::new(FakeAccountPort::signing_in(&script));
    leave(&host, "claude-work", "second", &format!("key={OTHER}"));
    let (outcome, end) = host.sign_in("Work").await;
    assert!(reason::<()>(Err(outcome)).contains("name two accounts"));
    assert!(matches!(end, LoginEnd::Refused(_)));
    assert!(!host.home("claude-work").exists());

    let (outcome, _) = host.sign_in("Work").await;
    assert_eq!(outcome, LocalLoginOutcome::Succeeded);
    let row = host.row("claude-work").await.unwrap();
    assert_eq!(row.provider_account_id, ACCOUNT);
}

#[tokio::test]
async fn a_conflict_never_removes_the_home_of_an_account() {
    for leftover in [false, true] {
        let host = Host::new(port());
        if leftover {
            leave(&host, "claude-work", "first", "token");
        }
        let prepared = prepare_login(&host.target("claude", Some("Work")), "s1", None);
        let named = prepared.ok().and_then(|login| login.named).unwrap();
        // The running sign-in would refuse this add; here it slips in between.
        let added = host.add(add_request("claude", "claude-work", None)).await;
        assert_eq!(added.phase, Some(v1::ReceiptPhase::Completed as i32));
        leave(&host, "claude-work", "first", &format!("key={ACCOUNT}"));
        leave(&host, "claude-work", "second", &format!("key={OTHER}"));

        let settled = named.settle(LocalLoginOutcome::Succeeded, host.receipt());
        let (outcome, _) = tokio::time::timeout(LIMIT, settled).await.unwrap();
        assert!(reason::<()>(Err(outcome)).contains("name two accounts"));
        assert!(host.home("claude-work").join("kept/second").is_file());
        assert!(host.row("claude-work").await.is_some());
    }
}

#[tokio::test]
async fn no_home_is_made_below_a_live_cli_folder_of_the_given_user_home() {
    let host = Host::new(port());
    let mut target = host.target("claude", None);
    target.state_dir = host.user.join(".codex/state");
    std::fs::create_dir_all(&target.state_dir).unwrap();
    assert_eq!(
        reason(prepare_login(&target, "s1", None)),
        "isolated home unavailable"
    );
    assert!(!target.state_dir.join("accounts/claude/s1").exists());
}

/// The state its starter sees of a sign-in that waits as `claude-work`.
fn seen(host: &Host, id: &str) -> v1::AccountLoginState {
    let answer = login_code::answer(&host.state, &Actor::owner(), id, None);
    answer.expect("a pasted-code sign-in").state()
}

#[tokio::test]
async fn a_launch_that_will_be_refused_ends_no_waiting_sign_in() {
    use v1::AccountLoginState::{Finishing, Starting};

    let host = Host::new(port());
    let waiting = akort_proto::new_request_id();
    let status = LocalLoginStatus {
        session_id: "waiting".into(),
        source_id: "claude-work".into(),
        provider: "claude".into(),
        isolated_home: PathBuf::new(),
        outcome: LocalLoginOutcome::Running,
    };
    assert!(claim_login(host.state.clone(), status));
    let (owner, stop) = (Actor::owner(), host.daemon.shutdown_receiver());
    let account = Some("claude-work");
    let code = LoginCode::open(&host.state, &owner, &waiting, "waiting", account, stop);
    code.link_hosts(Some(LoginStyle::PasteCode { url_hosts: &[] }));
    let launch = || v1::LaunchLocalAccountLoginRequest {
        meta: meta(),
        provider_key: "claude".into(),
        account_name: Some("Work".into()),
        ..Default::default()
    };

    let long_profile = v1::LaunchLocalAccountLoginRequest {
        login_profile: Some("p".repeat(4096)),
        ..launch()
    };
    let bad_callback = v1::LaunchLocalAccountLoginRequest {
        callback_uri: Some("ftp://elsewhere".into()),
        ..launch()
    };
    for bad in [long_profile, bad_callback] {
        let refused = host.daemon.submit(&owner, bad).await.unwrap();
        let code = refused.issue.expect("refused").code();
        assert_eq!(code, v1::IssueCode::InvalidArgument);
        assert_eq!(seen(&host, &waiting), Starting);
    }

    // Past the check at the door, as when the update begins right behind it.
    host.daemon.set_draining_for_update(true);
    drop(admit_login(&host.daemon, &owner, &launch()).await);
    assert_eq!(seen(&host, &waiting), Starting);
    host.daemon.set_draining_for_update(false);

    let nothing = LocalLoginConfig {
        commands: BTreeMap::new(),
        timeout: LIMIT,
    };
    set_local_login_config(&host.state, nothing);
    let refused = host.daemon.submit(&owner, launch()).await.unwrap();
    let issue = refused.issue.expect("refused").code();
    assert_eq!(issue, v1::IssueCode::Unsupported);
    assert_eq!(seen(&host, &waiting), Starting);
    clear_local_login_config(&host.state);

    let good = launch();
    let ends = async {
        while seen(&host, &waiting) == Starting {
            tokio::task::yield_now().await;
        }
        assert_eq!(seen(&host, &waiting), Finishing);
        drop(code);
    };
    let both = async { tokio::join!(admit_login(&host.daemon, &owner, &good), ends) };
    tokio::time::timeout(LIMIT, both).await.expect("replaced");
}

#[tokio::test]
async fn signing_in_again_through_a_browser_answers_like_an_unknown_one_and_settles_its_receipt() {
    let host = Host::new(FakeAccountPort::signing_in("sleep 0.2"));
    let added = host.add(add_request("claude", "a1", None)).await;
    assert_eq!(added.phase, Some(v1::ReceiptPhase::Completed as i32));
    let request = v1::LaunchLocalAccountLoginRequest {
        meta: meta(),
        source_id: "a1".into(),
        ..Default::default()
    };
    let id = request.meta.as_ref().unwrap().client_request_id.clone();
    let accepted = host
        .daemon
        .submit(&Actor::owner(), request.clone())
        .await
        .unwrap();
    let session = accepted.result.expect("a session").id;
    let ask = || login_code::answer(&host.state, &Actor::owner(), &id, None).unwrap_err();
    let ended = async {
        loop {
            assert_eq!(ask().message(), login_code::NOT_YOURS);
            let status = crate::routing::accounts::local_login_status(&host.state, &session);
            if status.unwrap().outcome != LocalLoginOutcome::Running {
                return;
            }
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(LIMIT, ended).await.expect("it ends");
    assert_eq!(ask().message(), login_code::NOT_YOURS);
    // Its CLI saved no login, and the client that asked learns that.
    let settled = async {
        loop {
            let replay = host.daemon.submit(&Actor::owner(), request.clone()).await;
            let phase = replay.unwrap().phase();
            if phase != v1::ReceiptPhase::Accepted {
                return phase;
            }
            tokio::task::yield_now().await;
        }
    };
    let settled = tokio::time::timeout(LIMIT, settled).await;
    assert_eq!(settled.expect("it settles"), v1::ReceiptPhase::Failed);
}
