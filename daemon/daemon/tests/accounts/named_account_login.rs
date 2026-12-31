// SPDX-License-Identifier: AGPL-3.0-only
//! A first sign-in with a name: name to id to home to label, its refusals, and what a failed login leaves behind.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::{browser_sign_in_providers, common};
use akort_accounts::account_name::account_home_path;
use akort_daemon_kernel::login_files::LocalLoginCommand;
use akort_daemon_routing::routing::accounts::{
    self, LocalLoginConfig, LocalLoginOutcome, LocalLoginStatus,
};
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_proto::v1;
use common::{TestDir, assert_accepted, assert_rejected, clock, open_plain, owner, write_program};

const LIMIT: Duration = Duration::from_secs(10);

struct Host {
    daemon: Arc<AkortDaemon>,
    tools: TestDir,
    state: PathBuf,
    dir: TestDir,
}

impl Host {
    /// Every sign-in runs `script`; a line lands in `launches` first.
    fn new(name: &str, script: &str) -> Self {
        let (dir, tools) = (TestDir::new(name), TestDir::new("named-login-tools"));
        let daemon = open_plain(&dir, "env-local", clock());
        let host = Self {
            state: std::fs::canonicalize(dir.path()).unwrap(),
            daemon,
            tools,
            dir,
        };
        host.sign_in_runs(script, LIMIT);
        host
    }

    fn sign_in_runs(&self, script: &str, timeout: Duration) {
        let cli = self.tools.path().join(uuid::Uuid::now_v7().to_string());
        let launches = self.launches_file();
        let body = format!("#!/bin/sh\necho x >> '{}'\n{script}\n", launches.display());
        write_program(&cli, body);
        let command = LocalLoginCommand {
            binary: cli,
            args: Vec::new(),
        };
        let commands = browser_sign_in_providers().into_iter();
        let commands = commands.map(|provider| (provider.to_owned(), command.clone()));
        accounts::set_local_login_config(
            self.daemon.state_dir(),
            LocalLoginConfig {
                commands: commands.collect(),
                timeout,
            },
        );
    }

    fn launches_file(&self) -> PathBuf {
        self.tools.path().join("launches")
    }

    fn launches(&self) -> usize {
        std::fs::read_to_string(self.launches_file()).map_or(0, |text| text.lines().count())
    }

    fn home(&self, provider: &str, id: &str) -> PathBuf {
        self.state.join("accounts").join(provider).join(id)
    }

    async fn sign_in(&self, provider: &str, name: Option<&str>) -> v1::Receipt {
        self.daemon
            .submit(&owner(), login(provider, name))
            .await
            .expect("submit sign-in")
    }

    async fn settled(&self, receipt: &v1::Receipt) -> LocalLoginStatus {
        assert_accepted(receipt);
        let session = &receipt.result.as_ref().expect("login session ref").id;
        accounts::wait_local_login(self.daemon.state_dir(), session, LIMIT)
            .await
            .expect("login status")
    }

    async fn signed_in(&self, provider: &str, name: &str) -> LocalLoginStatus {
        self.settled(&self.sign_in(provider, Some(name)).await)
            .await
    }

    async fn listed(&self) -> v1::ListAccountSourcesResponse {
        self.daemon
            .read_account_sources(
                &owner(),
                v1::ListAccountSourcesRequest {
                    window: None,
                    ..Default::default()
                },
            )
            .await
            .expect("list account sources")
    }

    async fn add(&self, source: v1::AccountSource, import: Option<&Path>) -> v1::Receipt {
        let request = v1::AddAccountSourceRequest {
            meta: common::meta(common::local(), 0),
            source: Some(source),
            import_source_path: import.map(|path| path.to_str().unwrap().to_owned()),
            ..Default::default()
        };
        self.daemon.submit(&owner(), request).await.expect("add")
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        accounts::clear_local_login_config(self.daemon.state_dir());
        self.daemon.shutdown();
    }
}

fn login(provider: &str, name: Option<&str>) -> v1::LaunchLocalAccountLoginRequest {
    v1::LaunchLocalAccountLoginRequest {
        meta: common::meta(common::local(), 0),
        provider_key: provider.into(),
        account_name: name.map(str::to_owned),
        ..Default::default()
    }
}

fn local_source(provider: &str, id: &str, label: &str) -> v1::AccountSource {
    v1::AccountSource {
        r#ref: Some(v1::Ref {
            kind: "account_sources".into(),
            id: id.into(),
            ..Default::default()
        }),
        kind: Some(v1::AccountSourceKind::Local as i32),
        harness_key: provider.into(),
        label: label.into(),
        priority: 4,
        enabled: true,
        upstream_identity: format!("up-{id}"),
        refresh_owner: Some(v1::AccountRefreshOwner::LocalHarness as i32),
        generation: 1,
        ..Default::default()
    }
}

fn id(source: &v1::AccountSource) -> &str {
    source.r#ref.as_ref().map_or("", |r| r.id.as_str())
}

#[tokio::test]
async fn a_name_becomes_the_id_the_home_and_the_label_once_the_login_succeeded() {
    // Only signing in again must save a login; the first one here has no identity to store.
    let script = "[ -e \"$HOME/creds\" ] && echo '{\"OPENAI_API_KEY\":\"named-ok\"}' > \"$HOME/auth.json\"\n\
                  echo secret > \"$HOME/creds\"\nexit 0";
    let host = Host::new("named-ok", script);
    assert_accepted(
        &host
            .add(local_source("codex", "codex-first", "First"), None)
            .await,
    );

    let status = host.signed_in("codex", "  Müşteri İşi ").await;
    assert_eq!(status.outcome, LocalLoginOutcome::Succeeded);
    assert_eq!(status.source_id, "codex-musteri-isi");
    let home = host.home("codex", "codex-musteri-isi");
    assert_eq!(status.isolated_home, home);
    assert!(home.join("creds").is_file(), "the CLI wrote into the home");
    for level in [&home, home.parent().unwrap(), &host.state.join("accounts")] {
        let mode = std::fs::symlink_metadata(level)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700, "{}", level.display());
    }

    let listed = host.listed().await;
    let row = listed
        .rows
        .iter()
        .find(|row| id(row) == "codex-musteri-isi")
        .expect("the signed-in account is listed");
    assert_eq!(row.label, "Müşteri İşi");
    assert_eq!(row.harness_key, "codex");
    assert_eq!(row.upstream_identity, "local:codex:musteri-isi");
    assert_eq!((row.priority, row.enabled, row.generation), (5, true, 1));
    let root = listed.accounts_root.expect("the host reports its folder");
    assert_eq!(
        row.home_path.as_deref(),
        Some(account_home_path(&root, "codex", id(row)).as_str()),
        "the previewed folder is the real one"
    );
    let account = host
        .daemon
        .read(|state| state.get::<v1::Account>("codex-musteri-isi").cloned())
        .expect("a routable account");
    assert_eq!(account.label, "Müşteri İşi");

    let relogin = v1::LaunchLocalAccountLoginRequest {
        source_id: "codex-musteri-isi".into(),
        ..login("", None)
    };
    let relogin = host.daemon.submit(&owner(), relogin).await.unwrap();
    let status = host.settled(&relogin).await;
    assert_eq!(status.outcome, LocalLoginOutcome::Succeeded);
    assert_eq!(status.isolated_home, home);
    assert_eq!(host.listed().await.rows.len(), 2);
}

#[tokio::test]
async fn an_unfinished_login_adds_nothing_and_frees_its_name() {
    let host = Host::new("named-fail", "echo half > \"$HOME/creds\"\nexit 3");
    let home = host.home("claude", "claude-work");
    let status = host.signed_in("claude", "Work").await;
    assert_eq!(
        status.outcome,
        LocalLoginOutcome::Failed { exit_code: Some(3) }
    );
    assert!(!home.exists(), "a failed login leaves no home");

    host.sign_in_runs("sleep 60", Duration::from_millis(200));
    let status = host.signed_in("claude", "Work").await;
    assert_eq!(status.outcome, LocalLoginOutcome::TimedOut);
    assert!(!home.exists(), "a timed-out login leaves no home");
    assert!(host.listed().await.rows.is_empty());

    std::fs::create_dir(&home).unwrap();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(home.join("older"), "keep").unwrap();
    host.sign_in_runs("exit 1", LIMIT);
    host.signed_in("claude", "Work").await;
    assert!(
        home.join("older").is_file(),
        "a home this login did not create stays"
    );

    host.sign_in_runs("exit 0", LIMIT);
    let status = host.signed_in("claude", "Work").await;
    assert_eq!(status.outcome, LocalLoginOutcome::Succeeded);
    assert_eq!(host.listed().await.rows.len(), 1);
}

#[tokio::test]
async fn a_pending_sign_in_holds_its_name() {
    let host = Host::new("named-pending", "exit 0");
    let gate = host.tools.path().join("gate");
    let made = std::process::Command::new("mkfifo")
        .arg(&gate)
        .status()
        .unwrap();
    assert!(made.success());
    host.sign_in_runs(&format!("read _ < '{}'", gate.display()), LIMIT);
    let pending = host.sign_in("claude", Some("Work")).await;
    assert_accepted(&pending);

    let second = host.sign_in("claude", Some(" WORK ")).await;
    assert_rejected(&second, v1::IssueCode::GateBlocked);
    let added = host
        .add(local_source("claude", "claude-work", "Other"), None)
        .await;
    assert_rejected(&added, v1::IssueCode::GateBlocked);
    assert!(
        host.listed().await.rows.is_empty(),
        "no account while signing in"
    );

    let release = tokio::task::spawn_blocking(move || std::fs::write(gate, "go\n"));
    tokio::time::timeout(LIMIT, release)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        host.settled(&pending).await.outcome,
        LocalLoginOutcome::Succeeded
    );
    assert_eq!(host.launches(), 1);

    host.sign_in_runs("exit 0", LIMIT);
    let taken = host.sign_in("claude", Some("work")).await;
    assert_rejected(&taken, v1::IssueCode::RevisionConflict);
    let elsewhere = host.signed_in("codex", "Work").await;
    assert_eq!(elsewhere.outcome, LocalLoginOutcome::Succeeded);
    assert_eq!(elsewhere.source_id, "codex-work");
}

#[tokio::test]
async fn a_taken_name_is_refused_and_the_account_behind_it_is_untouched() {
    let host = Host::new("named-taken", "exit 0");
    for (source, name) in [("claude-work", "Work"), ("Claude-Team", "Team")] {
        assert_accepted(
            &host
                .add(local_source("claude", source, "Original"), None)
                .await,
        );
        let before = host.listed().await.rows;
        let refused = host.sign_in("claude", Some(name)).await;
        assert_rejected(&refused, v1::IssueCode::RevisionConflict);
        assert_eq!(host.listed().await.rows, before);
        assert!(host.home("claude", source).is_dir());
    }
    let removed = v1::RemoveAccountSourceRequest {
        meta: common::meta(common::local(), 0),
        source_id: "claude-work".into(),
    };
    assert_accepted(&host.daemon.submit(&owner(), removed).await.unwrap());
    let refused = host.sign_in("claude", Some("Work")).await;
    assert_rejected(&refused, v1::IssueCode::RevisionConflict);
    assert_eq!(host.launches(), 0, "no refused sign-in starts a CLI");
}

#[tokio::test]
async fn hostile_names_are_refused_with_a_reason_and_touch_no_disk() {
    let host = Host::new("named-hostile", "exit 0");
    let long = "a".repeat(65);
    for (name, reason) in [
        ("", "Enter a name"),
        ("   ", "Enter a name"),
        ("../../etc", "/ or \\"),
        ("a\\b", "/ or \\"),
        ("..", "two dots"),
        ("a\0b", "control characters"),
        ("a\nb", "control characters"),
        (long.as_str(), "at most 64"),
        ("...", "two dots"),
        ("!!!", "letter or number"),
        ("nul", "reserved"),
    ] {
        let refused = host
            .daemon
            .submit(&owner(), login("claude", Some(name)))
            .await
            .expect_err("hostile name");
        assert_eq!(refused.code(), tonic::Code::InvalidArgument, "{name:?}");
        assert!(refused.message().contains(reason), "{name:?}: {refused}");
    }
    let both = v1::LaunchLocalAccountLoginRequest {
        source_id: "claude-work".into(),
        ..login("claude", Some("Work"))
    };
    let refused = host.daemon.submit(&owner(), both).await.expect_err("both");
    assert_eq!(refused.code(), tonic::Code::InvalidArgument);
    for provider in ["local_v1"] {
        let refused = host.sign_in(provider, Some("Work")).await;
        assert_rejected(&refused, v1::IssueCode::Unsupported);
    }
    assert!(!host.state.join("accounts").exists());
    assert_eq!(host.launches(), 0);
}

#[tokio::test]
async fn a_symlinked_home_is_refused_and_its_target_kept() {
    let host = Host::new("named-symlink", "exit 0");
    let status = host.signed_in("claude", "Real").await;
    assert_eq!(status.outcome, LocalLoginOutcome::Succeeded);
    let outside = host.tools.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("file"), "keep").unwrap();
    let home = host.home("claude", "claude-trap");
    symlink(&outside, &home).unwrap();
    let status = host.signed_in("claude", "Trap").await;
    assert_eq!(
        status.outcome,
        LocalLoginOutcome::Refused {
            reason: "isolated home unavailable".into()
        }
    );
    assert!(outside.join("file").is_file());
    assert!(std::fs::symlink_metadata(&home).unwrap().is_symlink());
    assert_eq!(host.launches(), 1);
    assert_eq!(host.listed().await.rows.len(), 1);
}

#[tokio::test]
async fn a_home_swapped_during_the_login_adds_no_account_and_is_not_followed() {
    let host = Host::new("named-swap", "exit 0");
    let outside = host.tools.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("file"), "keep").unwrap();
    host.sign_in_runs(
        &format!(
            "cd / && mv \"$HOME\" \"$HOME.old\" && ln -s '{}' \"$HOME\"",
            outside.display()
        ),
        LIMIT,
    );
    let status = host.signed_in("claude", "Work").await;
    assert_eq!(
        status.outcome,
        LocalLoginOutcome::Refused {
            reason: "account could not be added".into()
        }
    );
    assert!(outside.join("file").is_file());
    assert!(host.listed().await.rows.is_empty());
}

#[tokio::test]
async fn a_login_without_a_name_still_adds_no_account() {
    let host = Host::new("named-none", "exit 0");
    let receipt = host.sign_in("claude", None).await;
    let status = host.settled(&receipt).await;
    let session = receipt.result.expect("session").id;
    assert_eq!(status.outcome, LocalLoginOutcome::Succeeded);
    assert_eq!(status.source_id, session);
    assert_eq!(status.isolated_home, host.home("claude", &session));
    assert!(status.isolated_home.is_dir());
    assert!(host.listed().await.rows.is_empty());
}

#[tokio::test]
async fn a_replay_after_a_restart_never_signs_in_over_the_account_it_added() {
    let host = Host::new("named-replay", "exit 0");
    let request = login("claude", Some("Work"));
    let first = host.daemon.submit(&owner(), request.clone()).await.unwrap();
    assert_eq!(
        host.settled(&first).await.outcome,
        LocalLoginOutcome::Succeeded
    );
    let before = host.listed().await.rows;
    host.daemon.shutdown();

    let copy = TestDir::new("named-replay-restarted");
    let made = std::process::Command::new("cp")
        .args(["-a", "--"])
        .arg(host.dir.path().join("."))
        .arg(copy.path())
        .status()
        .unwrap();
    assert!(made.success());
    let restarted = open_plain(&copy, "env-local", clock());
    let config = LocalLoginConfig {
        commands: BTreeMap::from([(
            "claude".to_owned(),
            LocalLoginCommand {
                binary: "/bin/true".into(),
                args: Vec::new(),
            },
        )]),
        timeout: LIMIT,
    };
    accounts::set_local_login_config(restarted.state_dir(), config);
    let replay = restarted.submit(&owner(), request).await.unwrap();
    assert_eq!(common::phase(&replay), v1::ReceiptPhase::Completed);
    let added = replay.result.as_ref().expect("the added account");
    assert_eq!(added.kind, "account_sources");
    assert_eq!(added.id, "claude-work");
    restarted.host(|_| Ok(())).await.unwrap().unwrap();
    let session = &first.result.as_ref().unwrap().id;
    assert_eq!(
        accounts::local_login_status(restarted.state_dir(), session),
        None,
        "the settled receipt starts no login"
    );
    let rows = restarted
        .read_account_sources(
            &owner(),
            v1::ListAccountSourcesRequest {
                window: None,
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .rows;
    assert_eq!(rows, before);
    assert!(copy.path().join("accounts/claude/claude-work").is_dir());
    accounts::clear_local_login_config(restarted.state_dir());
    restarted.shutdown();
}

#[tokio::test]
async fn an_imported_account_keeps_its_custom_name() {
    let host = Host::new("named-import", "exit 0");
    let from = host.tools.path().join(".claude");
    std::fs::create_dir(&from).unwrap();
    std::fs::set_permissions(&from, std::fs::Permissions::from_mode(0o700)).unwrap();
    let credentials = from.join(".credentials.json");
    std::fs::write(
        &credentials,
        r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-x"}}"#,
    )
    .unwrap();
    std::fs::set_permissions(&credentials, std::fs::Permissions::from_mode(0o600)).unwrap();
    let source = local_source("claude", "claude-client-work", "Client work");
    assert_accepted(&host.add(source, Some(&from)).await);
    let rows = host.listed().await.rows;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].label, "Client work");
    let home = host.home("claude", "claude-client-work");
    assert!(home.join(".credentials.json").is_file());
    let account = host
        .daemon
        .read(|state| state.get::<v1::Account>("claude-client-work").cloned())
        .expect("a routable account");
    assert_eq!(account.label, "Client work");
}

#[tokio::test]
async fn only_a_provider_with_a_browser_login_offers_a_sign_in() {
    let host = Host::new("named-offered", "exit 0");
    let port = akort_daemon_harness::test_support::account_port();
    assert_eq!(browser_sign_in_providers(), ["claude", "codex"]);
    assert_eq!(
        port.login_style("opencode"),
        Some(
            akort_daemon_kernel::login_files::LoginStyle::OpensPrintedUrl {
                url_hosts: &["opencode.ai"],
            }
        )
    );
    accounts::clear_local_login_config(host.daemon.state_dir());
    for provider in akort_proto::ACCOUNT_PROVIDERS {
        if port.login_style(provider).is_none() {
            let refused = host.sign_in(provider, Some("Work")).await;
            assert_rejected(&refused, v1::IssueCode::Unsupported);
        }
    }
    assert!(!host.state.join("accounts").exists());
}

#[cfg(target_os = "linux")]
mod opencode_printed_url {
    use super::*;

    const NO_SIGN_IN_LINK: &str = "The sign-in ended without showing a sign-in link.";
    const NOTHING_SAVED: &str = "The sign-in finished but saved no login for this account.";

    struct OpenCodeHost {
        host: Host,
        recorded: PathBuf,
        opened: PathBuf,
        recorder: PathBuf,
    }

    impl OpenCodeHost {
        fn new(name: &str) -> Self {
            let host = Host::new(name, "exit 1");
            let recorded = host.tools.path().join("opened-urls");
            let opened = host.tools.path().join("browser-opened");
            let recorder = host.tools.path().join("record-browser");
            write_program(
                &recorder,
                format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$1\" >> '{}'\ntouch '{}'\n",
                    recorded.display(),
                    opened.display(),
                ),
            );
            Self {
                host,
                recorded,
                opened,
                recorder,
            }
        }

        fn configure(&self, body: &str) {
            let _ = std::fs::remove_file(&self.opened);
            let cli = self
                .host
                .tools
                .path()
                .join(format!("opencode-{}", uuid::Uuid::now_v7()));
            let expected_browser = self.host.state.join("login-browser/open-url");
            let script = format!(
                "#!/bin/sh\n\
                 case \"$BROWSER\" in\n\
                   '{browser}')\n\
                     cp '{recorder}' \"$BROWSER.tmp\"\n\
                     chmod 700 \"$BROWSER.tmp\"\n\
                     mv \"$BROWSER.tmp\" \"$BROWSER\"\n\
                     ;;\n\
                   *) exit 97 ;;\n\
                 esac\n\
                 {body}\n",
                browser = expected_browser.display(),
                recorder = self.recorder.display(),
            );
            write_program(&cli, script);
            accounts::set_local_login_config(
                self.host.daemon.state_dir(),
                LocalLoginConfig {
                    commands: BTreeMap::from([(
                        "opencode".to_owned(),
                        LocalLoginCommand {
                            binary: cli,
                            args: Vec::new(),
                        },
                    )]),
                    timeout: LIMIT,
                },
            );
        }

        fn print_and_wait_script(&self, url: &str) -> String {
            format!(
                "printf '%s\\n' '{url}'\n\
                 i=0\n\
                 while [ ! -f '{opened}' ] && [ \"$i\" -lt 200 ]; do\n\
                   sleep 0.02\n\
                   i=$((i + 1))\n\
                 done\n\
                 [ -f '{opened}' ] || exit 98",
                opened = self.opened.display(),
            )
        }

        fn write_auth_script(api_key: &str) -> String {
            format!(
                "mkdir -p \"$XDG_DATA_HOME/opencode\"\n\
                 printf '{{\"openai\":{{\"type\":\"api\",\"key\":\"{api_key}\"}}}}\\n' > \"$XDG_DATA_HOME/opencode/auth.json\"\n\
                 chmod 600 \"$XDG_DATA_HOME/opencode/auth.json\""
            )
        }

        fn recorded_urls(&self) -> Vec<String> {
            std::fs::read_to_string(&self.recorded)
                .map(|text| text.lines().map(str::to_owned).collect())
                .unwrap_or_default()
        }

        async fn submit_and_wait(
            &self,
            request: v1::LaunchLocalAccountLoginRequest,
        ) -> (LocalLoginStatus, v1::Receipt) {
            let accepted = self
                .host
                .daemon
                .submit(&owner(), request.clone())
                .await
                .expect("submit");
            let status = self.host.settled(&accepted).await;
            let settled = self
                .host
                .daemon
                .submit(&owner(), request)
                .await
                .expect("replay receipt");
            (status, settled)
        }
    }

    #[tokio::test]
    async fn opencode_printed_url_named_sign_in_adds_account_and_opens_url() {
        let oc = OpenCodeHost::new("opencode-named-ok");
        let url = "https://opencode.ai/console/device?user_code=TEST-1234";
        oc.configure(&format!(
            "{}\n{}\nexit 0",
            oc.print_and_wait_script(url),
            OpenCodeHost::write_auth_script("sk-login-1"),
        ));

        let request = login("opencode", Some("Work"));
        let request_id = request
            .meta
            .as_ref()
            .expect("meta")
            .client_request_id
            .clone();
        let (status, receipt) = oc.submit_and_wait(request).await;
        assert_eq!(status.outcome, LocalLoginOutcome::Succeeded);
        assert_eq!(status.source_id, "opencode-work");
        assert_eq!(common::phase(&receipt), v1::ReceiptPhase::Completed);
        let added = receipt.result.as_ref().expect("added account ref");
        assert_eq!(
            (added.kind.as_str(), added.id.as_str()),
            ("account_sources", "opencode-work")
        );
        assert_eq!(oc.recorded_urls(), vec![url.to_owned()]);

        let listed = oc.host.listed().await;
        let row = listed
            .rows
            .iter()
            .find(|row| id(row) == "opencode-work")
            .expect("opencode-work listed");
        assert_eq!(row.harness_key, "opencode");
        assert_eq!(row.label, "Work");
        assert!(row.enabled);
        assert!(
            row.upstream_identity.starts_with("opencode-key:"),
            "got {}",
            row.upstream_identity
        );
        assert!(akort_accounts::upstream_identity::is_derived_identity(
            &row.upstream_identity
        ));

        let ask = oc
            .host
            .daemon
            .continue_account_login(
                &owner(),
                v1::ContinueAccountLoginRequest {
                    target: Some(common::local()),
                    client_request_id: request_id,
                    code: None,
                },
            )
            .await
            .expect_err("printed-url flow never answers ContinueAccountLogin");
        assert_eq!(ask.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn opencode_printed_url_exit_zero_without_url_is_refused() {
        let oc = OpenCodeHost::new("opencode-no-url");
        oc.configure(&format!(
            "{}\nexit 0",
            OpenCodeHost::write_auth_script("sk-no-url"),
        ));

        let (status, receipt) = oc.submit_and_wait(login("opencode", Some("Work"))).await;
        assert_eq!(
            status.outcome,
            LocalLoginOutcome::Refused {
                reason: NO_SIGN_IN_LINK.into()
            }
        );
        assert_eq!(common::phase(&receipt), v1::ReceiptPhase::Failed);
        assert!(oc.host.listed().await.rows.is_empty());
        assert!(!oc.host.home("opencode", "opencode-work").exists());
        assert!(oc.recorded_urls().is_empty());
    }

    #[tokio::test]
    async fn opencode_printed_url_exit_zero_without_credentials_is_refused() {
        let oc = OpenCodeHost::new("opencode-no-creds");
        let url = "https://opencode.ai/console/device?user_code=TEST-5678";
        oc.configure(&format!("{}\nexit 0", oc.print_and_wait_script(url)));

        let (status, receipt) = oc.submit_and_wait(login("opencode", Some("Work"))).await;
        assert_eq!(
            status.outcome,
            LocalLoginOutcome::Refused {
                reason: NOTHING_SAVED.into()
            }
        );
        assert_eq!(common::phase(&receipt), v1::ReceiptPhase::Failed);
        assert!(oc.host.listed().await.rows.is_empty());
        assert!(!oc.host.home("opencode", "opencode-work").exists());
        assert_eq!(oc.recorded_urls(), vec![url.to_owned()]);
    }

    #[tokio::test]
    async fn opencode_printed_url_relogin_settles_and_rejects_duplicate_credentials() {
        let oc = OpenCodeHost::new("opencode-relogin");
        let work_url = "https://opencode.ai/console/device?user_code=WORK-1";
        oc.configure(&format!(
            "{}\n{}\nexit 0",
            oc.print_and_wait_script(work_url),
            OpenCodeHost::write_auth_script("sk-work-1"),
        ));
        let (status, _) = oc.submit_and_wait(login("opencode", Some("Work"))).await;
        assert_eq!(status.outcome, LocalLoginOutcome::Succeeded);

        let private_url = "https://opencode.ai/console/device?user_code=PRIV-1";
        oc.configure(&format!(
            "{}\n{}\nexit 0",
            oc.print_and_wait_script(private_url),
            OpenCodeHost::write_auth_script("sk-private-1"),
        ));
        let (status, _) = oc.submit_and_wait(login("opencode", Some("Private"))).await;
        assert_eq!(status.outcome, LocalLoginOutcome::Succeeded);

        let renew_url = "https://opencode.ai/console/device?user_code=RENEW-1";
        oc.configure(&format!(
            "{}\n{}\nexit 0",
            oc.print_and_wait_script(renew_url),
            OpenCodeHost::write_auth_script("sk-work-2"),
        ));
        let renew_work = v1::LaunchLocalAccountLoginRequest {
            source_id: "opencode-work".into(),
            ..login("", None)
        };
        let (status, receipt) = oc.submit_and_wait(renew_work).await;
        assert_eq!(status.outcome, LocalLoginOutcome::Succeeded);
        assert_eq!(common::phase(&receipt), v1::ReceiptPhase::Completed);
        let result = receipt.result.as_ref().expect("renewed account ref");
        assert_eq!(
            (result.kind.as_str(), result.id.as_str()),
            ("account_sources", "opencode-work")
        );

        let dup_url = "https://opencode.ai/console/device?user_code=RENEW-DUP";
        oc.configure(&format!(
            "{}\n{}\nexit 0",
            oc.print_and_wait_script(dup_url),
            OpenCodeHost::write_auth_script("sk-work-2"),
        ));
        let renew_private = v1::LaunchLocalAccountLoginRequest {
            source_id: "opencode-private".into(),
            ..login("", None)
        };
        let (status, receipt) = oc.submit_and_wait(renew_private).await;
        assert_eq!(
            status.outcome,
            LocalLoginOutcome::Refused {
                reason: "Already connected as Work".into()
            }
        );
        assert_rejected(&receipt, v1::IssueCode::GateBlocked);

        let rows = oc.host.listed().await.rows;
        let work = rows.iter().find(|r| id(r) == "opencode-work").unwrap();
        let private = rows.iter().find(|r| id(r) == "opencode-private").unwrap();
        assert!(work.enabled);
        assert!(!private.enabled);
        assert_eq!(
            oc.recorded_urls(),
            vec![
                work_url.to_owned(),
                private_url.to_owned(),
                renew_url.to_owned(),
                dup_url.to_owned(),
            ]
        );
    }

    #[tokio::test]
    async fn opencode_printed_url_umask_022_keeps_data_dir_0700_and_readable_login() {
        use std::os::unix::fs::MetadataExt;

        let oc = OpenCodeHost::new("opencode-umask-022");
        let url = "https://opencode.ai/console/device?user_code=UMASK-022";
        oc.configure(&format!(
            "umask 022\n{}\n{}\nexit 0",
            oc.print_and_wait_script(url),
            OpenCodeHost::write_auth_script("sk-umask-022"),
        ));

        let (status, receipt) = oc.submit_and_wait(login("opencode", Some("Work"))).await;
        assert_eq!(status.outcome, LocalLoginOutcome::Succeeded);
        assert_eq!(common::phase(&receipt), v1::ReceiptPhase::Completed);

        let account_home = oc.host.home("opencode", "opencode-work");
        for rel in [".xdg", ".xdg/data", ".xdg/data/opencode"] {
            let path = account_home.join(rel);
            let mode = std::fs::symlink_metadata(&path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700, "{}", path.display());
        }
        let auth_path = account_home.join(".xdg/data/opencode/auth.json");
        let auth_mode = std::fs::symlink_metadata(&auth_path)
            .expect("auth metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(auth_mode, 0o600);

        let uid = std::fs::symlink_metadata(&oc.host.state)
            .expect("state metadata")
            .uid();
        let found = akort_daemon_routing::routing::login_store::read_home_login(
            &**oc.host.daemon.account_providers(),
            "opencode",
            &account_home,
            uid,
        )
        .expect("read_home_login")
        .expect("saved opencode login");
        assert_eq!(found.provider(), "opencode");
        let bytes = found.files().get("auth.json").expect("auth.json bytes");
        assert!(std::str::from_utf8(bytes).unwrap().contains("sk-umask-022"));
    }
}
