// SPDX-License-Identifier: AGPL-3.0-only
//! A served daemon whose Antigravity sign-in is a fake CLI script that prints a link and reads a code.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use akort_accounts::account_name::named_account;
use akort_daemon_harness::adapters::acp::KeyringIsolation;
use akort_daemon_harness::adapters::acp::provider::AntigravityProvider;
use akort_daemon_harness::provider_wiring::AccountPort;
use akort_daemon_kernel::identity::Actor;
use akort_daemon_kernel::login_files::LocalLoginCommand;
use akort_daemon_routing::routing::accounts::{self, LocalLoginConfig, LocalLoginOutcome};
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_proto::v1;
use akort_providers::provider::ProviderSettings;
use akort_providers::registry::ProviderRegistry;
use akort_rpc::v1::environment_service_client::EnvironmentServiceClient;
use tonic::service::interceptor::InterceptedService;
use tonic::transport::Channel;
use tonic::{Code, Status};

use crate::common::{self, OwnerAuth, TestDir, assert_accepted, clock, local, meta, owner};

pub const PROVIDER: &str = "antigravity";
pub const LIMIT: Duration = Duration::from_secs(10);
pub const LINK: &str =
    "https://accounts.google.com/o/oauth2/auth?client_id=c&state=LinkStateToken91&code_challenge=x";
pub const CODE: &str = "4/0AbPastedCode-77_z";

pub const NOT_YOURS: &str = "No sign-in that you started on this device is waiting for a code.";
pub const TOO_EARLY: &str =
    "This sign-in has not shown its link yet. Open the link first, then send the code.";
pub const CODE_USED: &str =
    "This sign-in takes only one code and is finishing now. If it fails, start again.";
pub const ALREADY_ENDED: &str = "This sign-in has already ended. Start again.";

/// `$LOGIN` holds the files of a good login; `save` puts them where the real CLI does.
const PRELUDE: &str = r#"save() { mkdir -p "$HOME/antigravity-acp" && cp "$LOGIN"/* "$HOME/antigravity-acp/"; }
show() { printf 'Open this page:\n\n  %s\n\nPaste the code: ' "$LINK"; }
"#;

/// Shows the link, takes `CODE` and nothing after it, and repeats the code on both outputs.
pub const SIGNS_IN: &str = r#"show
IFS= read -r code || exit 9
! IFS= read -r more || exit 8
echo "got $code"; echo "got $code" >&2
[ "$code" = "$CODE" ] || exit 1
save"#;

pub struct Launched {
    pub request: v1::LaunchLocalAccountLoginRequest,
    pub session: String,
}

impl Launched {
    pub fn id(&self) -> &str {
        &self.request.meta.as_ref().unwrap().client_request_id
    }
}

pub struct Host {
    pub daemon: Arc<AkortDaemon>,
    pub state: PathBuf,
    client: EnvironmentServiceClient<InterceptedService<Channel, OwnerAuth>>,
    tools: TestDir,
    dir: TestDir,
}

impl Host {
    pub async fn new(name: &str) -> Self {
        let (dir, tools) = (TestDir::new(name), TestDir::new("pasted-tools"));
        let daemon = open(dir.path());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(akort_daemon_runtime::server::serve_with_shutdown(
            listener,
            daemon.clone(),
            std::future::pending(),
        ));
        let channel = Channel::from_shared(format!("http://{addr}")).unwrap();
        let channel = channel.connect().await.unwrap();
        let auth = common::owner_auth(&daemon);
        Self {
            state: std::fs::canonicalize(dir.path()).unwrap(),
            client: EnvironmentServiceClient::with_interceptor(channel, auth),
            daemon,
            tools,
            dir,
        }
    }

    /// The next daemon on the same ledger; only direct calls reach it.
    pub fn restart(&mut self) {
        self.daemon = open(self.dir.path());
    }

    pub fn home(&self, name: &str) -> PathBuf {
        let id = named_account(PROVIDER, name).unwrap().account_id;
        self.home_of(&id)
    }

    pub fn home_of(&self, id: &str) -> PathBuf {
        self.state.join("accounts").join(PROVIDER).join(id)
    }

    /// The next sign-ins run `script`, which can save a login of `email`.
    pub fn cli_runs(&self, script: &str, email: &str, limit: Duration) {
        let own = self.tools.path().join(uuid::Uuid::now_v7().to_string());
        let login = own.join("login");
        let token = uuid::Uuid::now_v7();
        std::fs::create_dir_all(&login).unwrap();
        let body = format!(
            r#"{{"token":{{"access_token":"a-{token}","refresh_token":"r-{email}","token_type":"Bearer","expiry":"2030-01-01T00:00:00Z"}},"auth_method":"consumer","id_token_email":"{email}"}}"#
        );
        let file = login.join("antigravity-oauth-token");
        std::fs::write(&file, body).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let cli = own.join("cli");
        let body = format!(
            "#!/bin/sh\nLOGIN='{}'\nLINK='{LINK}'\nCODE='{CODE}'\n{PRELUDE}{script}\n",
            login.display()
        );
        common::write_program(&cli, body);
        self.cli_is(cli, limit);
    }

    pub fn cli_is(&self, binary: PathBuf, limit: Duration) {
        let command = LocalLoginCommand {
            binary,
            args: Vec::new(),
        };
        let config = LocalLoginConfig {
            commands: [(PROVIDER.to_owned(), command)].into(),
            timeout: limit,
        };
        accounts::set_local_login_config(self.daemon.state_dir(), config);
    }

    pub async fn start(&self, name: &str) -> Launched {
        self.launch(v1::LaunchLocalAccountLoginRequest {
            provider_key: PROVIDER.into(),
            account_name: Some(name.into()),
            ..Default::default()
        })
        .await
    }

    /// What a sign-in as `name` is answered when `actor` asks for it.
    pub async fn start_as(&self, actor: &Actor, name: &str) -> v1::Receipt {
        let mut meta = meta(local(), 0);
        meta.as_mut().unwrap().device_id = actor.device.clone();
        let request = v1::LaunchLocalAccountLoginRequest {
            meta,
            provider_key: PROVIDER.into(),
            account_name: Some(name.into()),
            ..Default::default()
        };
        self.daemon.submit(actor, request).await.unwrap()
    }

    pub async fn launch(&self, request: v1::LaunchLocalAccountLoginRequest) -> Launched {
        let request = v1::LaunchLocalAccountLoginRequest {
            meta: meta(local(), 0),
            ..request
        };
        let accepted = self.daemon.submit(&owner(), request.clone()).await.unwrap();
        assert_accepted(&accepted);
        let session = accepted.result.expect("login session").id;
        Launched { request, session }
    }

    /// The call as the owner's own device sends it.
    pub async fn ask(
        &self,
        id: &str,
        code: Option<&str>,
    ) -> Result<v1::ContinueAccountLoginResponse, Status> {
        let mut client = self.client.clone();
        let answer = client.continue_account_login(request(id, code)).await;
        answer.map(tonic::Response::into_inner)
    }

    pub async fn refusal(&self, id: &str, code: Option<&str>) -> (Code, String) {
        let refused = self.ask(id, code).await.expect_err("refused");
        (refused.code(), refused.message().to_owned())
    }

    pub async fn refusal_as(&self, actor: &Actor, id: &str, code: Option<&str>) -> (Code, String) {
        let answer = self.daemon.continue_account_login(actor, request(id, code));
        let refused = answer.await.expect_err("refused");
        (refused.code(), refused.message().to_owned())
    }

    /// Asks until the sign-in is in `wanted`; a link on the way there must be the whole one.
    pub async fn reaches(&self, id: &str, wanted: v1::AccountLoginState) {
        let reached = async {
            loop {
                let now = self.ask(id, None).await.expect("the starter may ask");
                let link = match now.state() {
                    v1::AccountLoginState::AwaitingCode => LINK,
                    _ => "",
                };
                assert_eq!(now.sign_in_url, link, "{:?}", now.state());
                if now.state() == wanted {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(LIMIT, reached)
            .await
            .unwrap_or_else(|_| panic!("the sign-in never got to {wanted:?}"));
    }

    pub async fn paste(&self, id: &str, code: &str) {
        self.reaches(id, v1::AccountLoginState::AwaitingCode).await;
        let sent = self.ask(id, Some(code)).await.expect("the code is taken");
        assert_eq!(sent.state(), v1::AccountLoginState::Finishing);
        assert_eq!(sent.sign_in_url, "");
    }

    /// The outcome and the receipt its client ends up with.
    pub async fn ended(&self, login: &Launched) -> (LocalLoginOutcome, v1::Receipt) {
        self.reaches(login.id(), v1::AccountLoginState::Ended).await;
        let status = accounts::local_login_status(self.daemon.state_dir(), &login.session);
        let replay = self.daemon.submit(&owner(), login.request.clone()).await;
        (status.expect("login status").outcome, replay.unwrap())
    }

    pub async fn account_ids(&self) -> Vec<String> {
        let request = v1::ListAccountSourcesRequest::default();
        let listed = self.daemon.read_account_sources(&owner(), request).await;
        let rows = listed.unwrap().rows.into_iter();
        rows.filter_map(|row| Some(row.r#ref?.id)).collect()
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        accounts::clear_local_login_config(self.daemon.state_dir());
        self.daemon.shutdown();
    }
}

fn open(dir: &Path) -> Arc<AkortDaemon> {
    let bwrap = KeyringIsolation::Bwrap("/usr/bin/bwrap".into());
    let provider = AntigravityProvider::new(&ProviderSettings::default(), bwrap);
    let registry = ProviderRegistry::from_providers(vec![Arc::new(provider)]).unwrap();
    let config = DaemonConfig::new(dir)
        .with_environment("env-local", "env-local")
        .with_account_providers(Arc::new(AccountPort(Arc::new(registry))))
        .with_clock(clock());
    AkortDaemon::open(config).expect("open daemon")
}

fn request(id: &str, code: Option<&str>) -> v1::ContinueAccountLoginRequest {
    v1::ContinueAccountLoginRequest {
        target: Some(local()),
        client_request_id: id.into(),
        code: code.map(str::to_owned),
    }
}

/// Every file below `root` that is not in an account home.
pub fn files_outside_accounts(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut files = Vec::new();
    let mut open = vec![root.to_path_buf()];
    while let Some(dir) = open.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let (path, kind) = (entry.path(), entry.file_type().unwrap());
            if kind.is_dir() && path != root.join("accounts") {
                open.push(path);
            } else if kind.is_file() {
                let bytes = std::fs::read(&path).unwrap();
                files.push((path, bytes));
            }
        }
    }
    files
}
