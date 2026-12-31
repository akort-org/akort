// SPDX-License-Identifier: AGPL-3.0-only
//! A served daemon with fake logins: each can be imported from a CLI home or written by a fake login CLI.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use akort_accounts::account_name::named_account;
use akort_daemon_harness::test_support::account_port;
use akort_daemon_kernel::login_files::LocalLoginCommand;
use akort_daemon_routing::routing::accounts::{self, LocalLoginConfig, LocalLoginOutcome};
use akort_daemon_routing::routing::provider_port::AccountProviders;
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_proto::v1;
use akort_proto::v1::client_frame::Frame as Out;
use akort_proto::v1::server_frame::Frame as In;
use akort_rpc::v1::event_stream_service_client::EventStreamServiceClient;
use base64::Engine as _;
use tokio_stream::StreamExt;

use crate::browser_sign_in_providers;
use crate::common::{self, TestDir, assert_accepted, clock, local, meta, owner};

pub const LIMIT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Via {
    Import,
    SignIn,
}

impl Via {
    pub const BOTH: [Self; 2] = [Self::Import, Self::SignIn];
}

/// The files one login leaves behind.
#[derive(Clone)]
pub struct Login {
    pub provider: &'static str,
    /// The folder of the files in an account home; `None` is the home itself.
    folder: Option<&'static str>,
    files: Vec<(&'static str, String)>,
    account_file: Option<String>,
}

impl Login {
    fn new(provider: &'static str, credentials: String) -> Self {
        let name = match provider {
            "claude" => ".credentials.json",
            _ => "auth.json",
        };
        Self {
            files: vec![(name, credentials)],
            ..Self::nothing(provider)
        }
    }

    /// A login of several files in a folder of their own.
    pub fn in_folder(
        provider: &'static str,
        folder: &'static str,
        files: Vec<(&'static str, String)>,
    ) -> Self {
        Self {
            folder: Some(folder),
            files,
            ..Self::nothing(provider)
        }
    }

    pub fn nothing(provider: &'static str) -> Self {
        Self {
            provider,
            folder: None,
            files: Vec::new(),
            account_file: None,
        }
    }

    /// An older Claude login: the account is only in `.claude.json`.
    pub fn claude(token: &str, account: Option<&str>) -> Self {
        let fields = account.map(|uuid| format!(r#""accountUuid":"{uuid}""#));
        Self::claude_with(token, fields)
    }

    /// An older Claude login whose account file has an email, with or without the account id.
    pub fn claude_email(token: &str, email: &str, account: Option<&str>) -> Self {
        let id = account.map_or(String::new(), |uuid| format!(r#","accountUuid":"{uuid}""#));
        Self::claude_with(token, Some(format!(r#""emailAddress":"{email}"{id}"#)))
    }

    fn claude_with(token: &str, account: Option<String>) -> Self {
        let credentials = format!(
            r#"{{"claudeAiOauth":{{"accessToken":"a-{token}","refreshToken":"{token}"}}}}"#
        );
        let account_file =
            account.map(|fields| format!(r#"{{"projects":{{}},"oauthAccount":{{{fields}}}}}"#));
        Self {
            account_file,
            ..Self::new("claude", credentials)
        }
    }

    /// A current Claude login: the account is in the credentials.
    pub fn claude_inline(token: &str, uuid: &str) -> Self {
        let credentials =
            format!(r#"{{"claudeAiOauth":{{"refreshToken":"{token}","accountUuid":"{uuid}"}}}}"#);
        Self::new("claude", credentials)
    }

    pub fn claude_key(key: &str) -> Self {
        Self::new("claude", format!(r#"{{"apiKey":"{key}"}}"#))
    }

    pub fn codex(token: &str, email: &str, workspace: &str) -> Self {
        let claims = format!(r#"{{"email":"{email}","sub":"{token}"}}"#);
        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims);
        let credentials = format!(
            r#"{{"tokens":{{"id_token":"e30.{claims}.s","access_token":"a-{token}","refresh_token":"{token}","account_id":"{workspace}"}}}}"#
        );
        Self::new("codex", credentials)
    }

    pub fn codex_key(key: &str) -> Self {
        Self::new("codex", format!(r#"{{"OPENAI_API_KEY":"{key}"}}"#))
    }

    pub fn other_person(provider: &str) -> Self {
        match provider {
            "claude" => Self::claude("other", Some("99999999-93d1-4c7b-8e55-1b2c3d4e5f60")),
            // The same workspace: a team shares it, so it must not make two people one.
            _ => Self::codex("other", "other@x.test", "ws-1"),
        }
    }

    /// Where the files lie when `home` is an account home.
    pub fn folder_in(&self, home: &Path) -> PathBuf {
        self.folder
            .map_or_else(|| home.to_path_buf(), |folder| home.join(folder))
    }

    pub fn write_into(&self, home: &Path) {
        let folder = self.folder_in(home);
        std::fs::create_dir_all(&folder).unwrap();
        for dir in [home, &folder] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        for (name, body) in &self.files {
            std::fs::write(folder.join(name), body).unwrap();
        }
        if let Some(account) = &self.account_file {
            std::fs::write(home.join(".claude.json"), account).unwrap();
        }
    }
}

pub fn source_id(provider: &str, name: &str) -> String {
    named_account(provider, name).unwrap().account_id
}

pub struct Host {
    pub daemon: Arc<AkortDaemon>,
    inbound: tonic::Streaming<v1::ServerFrame>,
    _outbound: tokio::sync::mpsc::Sender<v1::ClientFrame>,
    last: Option<v1::LaunchLocalAccountLoginRequest>,
    link_account_files: bool,
    signs_in: Vec<&'static str>,
    tools: TestDir,
    state: PathBuf,
    _dir: TestDir,
}

impl Host {
    pub async fn new(name: &str) -> Self {
        Self::with_providers(name, account_port(), browser_sign_in_providers()).await
    }

    /// The fake sign-in CLI stands in for each provider of `signs_in`.
    pub async fn with_providers(
        name: &str,
        providers: Arc<dyn AccountProviders>,
        signs_in: Vec<&'static str>,
    ) -> Self {
        let (dir, tools) = (TestDir::new(name), TestDir::new("identity-tools"));
        let config = DaemonConfig::new(dir.path())
            .with_environment("env-local", "env-local")
            .with_account_providers(providers)
            .with_clock(clock());
        let daemon = AkortDaemon::open(config).expect("open daemon");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let served = daemon.clone();
        tokio::spawn(akort_daemon_runtime::server::serve_with_shutdown(
            listener,
            served,
            std::future::pending(),
        ));
        let channel = tonic::transport::Endpoint::from_shared(format!("http://{addr}"))
            .unwrap()
            .connect()
            .await
            .unwrap();
        let (outbound, frames) = tokio::sync::mpsc::channel(4);
        let auth = common::owner_auth(&daemon);
        let inbound = EventStreamServiceClient::with_interceptor(channel, auth)
            .sync_events(tokio_stream::wrappers::ReceiverStream::new(frames))
            .await
            .unwrap()
            .into_inner();
        let subscribe = v1::SubscribeRequest {
            interest_id: "receipts".into(),
            generation: 1,
            target: Some(local()),
            collection: "receipts".into(),
            stream_epoch: Some(daemon.stream_epoch().into()),
            ..Default::default()
        };
        let frame = Some(Out::Subscribe(subscribe));
        outbound.send(v1::ClientFrame { frame }).await.unwrap();
        let mut host = Self {
            state: std::fs::canonicalize(dir.path()).unwrap(),
            daemon,
            inbound,
            _outbound: outbound,
            last: None,
            link_account_files: false,
            signs_in,
            tools,
            _dir: dir,
        };
        while !matches!(host.next().await, In::CaughtUp(_)) {}
        host
    }

    async fn next(&mut self) -> In {
        tokio::time::timeout(LIMIT, self.inbound.next())
            .await
            .expect("a frame within the limit")
            .expect("open stream")
            .expect("frame")
            .frame
            .expect("frame body")
    }

    pub fn elsewhere(&self) -> PathBuf {
        self.tools.path().to_path_buf()
    }

    pub fn home(&self, provider: &str, name: &str) -> PathBuf {
        let accounts = self.state.join("accounts").join(provider);
        accounts.join(source_id(provider, name))
    }

    /// Later imports find a symlink where the account file should be.
    pub fn link_account_files(&mut self) {
        self.link_account_files = true;
    }

    /// Adds `login` as `name` and returns the receipt its client ends up with.
    pub async fn connect(&mut self, via: Via, name: &str, login: &Login) -> v1::Receipt {
        match via {
            Via::Import => {
                let placeholder = named_account(login.provider, name).unwrap();
                self.import(name, login, &placeholder.upstream_identity)
                    .await
            }
            Via::SignIn => self.sign_in(name, login).await.1,
        }
    }

    pub async fn import(&self, name: &str, login: &Login, identity: &str) -> v1::Receipt {
        let user = self.tools.path().join(uuid::Uuid::now_v7().to_string());
        let home = user.join(format!(".{}", login.provider));
        login.write_into(&home);
        if login.account_file.is_some() {
            let beside = user.join(".claude.json");
            std::fs::rename(home.join(".claude.json"), &beside).unwrap();
            if self.link_account_files {
                let real = user.join("real.json");
                std::fs::rename(&beside, &real).unwrap();
                std::os::unix::fs::symlink(&real, &beside).unwrap();
            }
        }
        self.import_from(name, login.provider, &login.folder_in(&home), identity)
            .await
    }

    /// Imports the login in `folder` as it stands.
    pub async fn import_from(
        &self,
        name: &str,
        provider: &str,
        folder: &Path,
        identity: &str,
    ) -> v1::Receipt {
        let request = v1::AddAccountSourceRequest {
            meta: meta(local(), 0),
            source: Some(v1::AccountSource {
                r#ref: Some(v1::Ref {
                    kind: "account_sources".into(),
                    id: source_id(provider, name),
                    ..Default::default()
                }),
                kind: Some(v1::AccountSourceKind::Local as i32),
                harness_key: provider.into(),
                label: name.into(),
                enabled: true,
                upstream_identity: identity.into(),
                refresh_owner: Some(v1::AccountRefreshOwner::LocalHarness as i32),
                generation: 1,
                ..Default::default()
            }),
            import_source_path: Some(folder.to_str().unwrap().to_owned()),
            ..Default::default()
        };
        self.daemon.submit(&owner(), request).await.expect("import")
    }

    /// Signs in with a CLI that writes `login`; returns the session and the streamed final receipt.
    pub async fn sign_in(&mut self, name: &str, login: &Login) -> (String, v1::Receipt) {
        let written = self.tools.path().join(uuid::Uuid::now_v7().to_string());
        login.write_into(&written);
        let copy = format!("cp -a '{}/.' \"$HOME/\"", written.display());
        self.cli_runs(&copy, LIMIT);
        self.run_sign_in(login.provider, name).await
    }

    pub fn cli_runs(&self, script: &str, timeout: Duration) {
        let cli = self.tools.path().join(uuid::Uuid::now_v7().to_string());
        let launches = self.tools.path().join("launches");
        let body = format!("#!/bin/sh\necho x >> '{}'\n{script}\n", launches.display());
        common::write_program(&cli, body);
        self.configure(cli, timeout);
    }

    pub fn cli_is_missing(&self) {
        self.configure(self.tools.path().join("no-such-cli"), LIMIT);
    }

    fn configure(&self, binary: PathBuf, timeout: Duration) {
        let command = LocalLoginCommand {
            binary,
            args: Vec::new(),
        };
        let commands = self.signs_in.iter();
        let commands = commands.map(|provider| ((*provider).to_owned(), command.clone()));
        accounts::set_local_login_config(
            self.daemon.state_dir(),
            LocalLoginConfig {
                commands: commands.collect(),
                timeout,
            },
        );
    }

    pub async fn start_sign_in(&mut self, provider: &str, name: &str) -> String {
        let request = v1::LaunchLocalAccountLoginRequest {
            meta: meta(local(), 0),
            provider_key: provider.into(),
            account_name: Some(name.into()),
            ..Default::default()
        };
        self.last = Some(request.clone());
        let accepted = self.daemon.submit(&owner(), request).await.unwrap();
        assert_accepted(&accepted);
        accepted.result.expect("login session").id
    }

    pub async fn run_sign_in(&mut self, provider: &str, name: &str) -> (String, v1::Receipt) {
        let session = self.start_sign_in(provider, name).await;
        let request_id = self.last.as_ref().and_then(|r| r.meta.as_ref()).unwrap();
        let request_id = request_id.client_request_id.clone();
        loop {
            if let In::Delta(delta) = self.next().await
                && let Some(v1::event::Change::Receipt(receipt)) =
                    delta.event.and_then(|event| event.change)
                && receipt.client_request_id == request_id
                && receipt.phase != Some(v1::ReceiptPhase::Accepted as i32)
            {
                return (session, receipt);
            }
        }
    }

    pub async fn replay_last_sign_in(&self) -> v1::Receipt {
        let request = self.last.clone().expect("a sign-in to replay");
        self.daemon.submit(&owner(), request).await.unwrap()
    }

    pub fn outcome(&self, session: &str) -> LocalLoginOutcome {
        accounts::local_login_status(self.daemon.state_dir(), session)
            .expect("login status")
            .outcome
    }

    pub fn launches(&self) -> usize {
        let launches = std::fs::read_to_string(self.tools.path().join("launches"));
        launches.map_or(0, |text| text.lines().count())
    }

    /// Every stored account, each column as SQLite holds it.
    pub async fn rows(&self) -> Vec<Vec<rusqlite::types::Value>> {
        self.daemon
            .query_ledger(|sql| {
                let mut rows = sql.prepare("SELECT * FROM account_sources ORDER BY account_id")?;
                let columns = rows.column_count();
                let rows = rows
                    .query_map([], |row| (0..columns).map(|at| row.get(at)).collect())?
                    .collect::<Result<_, _>>()?;
                Ok(rows)
            })
            .await
            .unwrap()
    }

    pub async fn identity_of(&self, provider: &str, name: &str) -> String {
        self.listed(provider, name).await.upstream_identity
    }

    pub async fn listed(&self, provider: &str, name: &str) -> v1::AccountSource {
        let id = source_id(provider, name);
        let listed = self
            .daemon
            .read_account_sources(
                &owner(),
                v1::ListAccountSourcesRequest {
                    window: None,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let row = listed
            .rows
            .into_iter()
            .find(|row| row.r#ref.as_ref().is_some_and(|r| r.id == id));
        row.expect("the account is listed")
    }

    /// Every file under every account home, with its bytes.
    pub fn account_files(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = BTreeMap::new();
        let mut open = vec![self.state.join("accounts")];
        while let Some(dir) = open.pop() {
            for entry in std::fs::read_dir(&dir).into_iter().flatten() {
                let entry = entry.unwrap();
                match entry.file_type().unwrap() {
                    kind if kind.is_dir() => open.push(entry.path()),
                    kind if kind.is_file() => {
                        let bytes = std::fs::read(entry.path()).unwrap();
                        files.insert(entry.path(), bytes);
                    }
                    _ => {}
                }
            }
        }
        files
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        accounts::clear_local_login_config(self.daemon.state_dir());
        self.daemon.shutdown();
    }
}
