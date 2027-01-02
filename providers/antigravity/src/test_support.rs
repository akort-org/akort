//! A throwaway user, state dir and fake agent; no test here can reach the real CLI or the real home.

use std::io::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_containment::containment::{ContainmentPolicy, DEFAULT_BWRAP_BINARY};
use akort_daemon_containment::process::ProcfsHost;
use akort_daemon_kernel::Io;
use akort_daemon_kernel::storage::{DATABASE_FILE, migrate_schema};
use akort_daemon_routing::routing::accounts::{AccountPool, Binding, NewAccount};
use akort_daemon_routing::routing::cliproxy::{AuthFile, CliProxyError, ProxyReader};
use akort_providers::pool::{
    LaunchSpec, PoolError, RuntimeAdapter, SessionBinding, SessionKey, in_process_launch,
    terminate_verified,
};

use crate::{
    AcpConfig, AcpRuntime, BinaryLookup, Desktop, HOST_FILE, HostRecord, KeyringIsolation,
    ManagedLaunch, host_files,
};

pub(crate) const ACCOUNT: &str = "acct-1";

/// Answers `initialize` and `session/new`, whatever order the keys come in, and writes its arguments next to itself.
const FAKE_AGENT: &str = r#"#!/bin/sh
printf '%s\n' "$@" > "$0.args"
echo "$$" > "$0.pid"
PREAMBLE
sessions=0
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*[{,]"id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":"%s","result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true,"_meta":{"multiplexSessions":MULTIPLEX}}}}\n' "$id" ;;
    *'"method":"session/new"'*)
      sessions=$((sessions + 1))
      printf '{"id":"%s","result":{"sessionId":"s-%s-%s"}}\n' "$id" "$$" "$sessions" ;;
  esac
done
"#;

struct NoProxy;

impl ProxyReader for NoProxy {
    fn auth_files<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> Io<'a, Result<Vec<AuthFile>, CliProxyError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

pub(crate) struct World {
    pub(crate) root: PathBuf,
}

impl World {
    pub(crate) fn new() -> Self {
        let id = uuid::Uuid::now_v7().simple().to_string();
        // Short, because socket paths are limited to about 100 bytes.
        let root = std::env::temp_dir().join(format!("akag-{}", &id[id.len() - 10..]));
        for dir in ["home", "state", "bin", "work", "run"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let world = Self { root };
        for dir in [world.user_home(), world.state_dir()] {
            chmod(&dir, 0o700);
        }
        world
    }

    pub(crate) fn user_home(&self) -> PathBuf {
        self.root.join("home")
    }

    /// Stands in for `/run/user`.
    pub(crate) fn run_user(&self) -> PathBuf {
        self.root.join("run")
    }

    /// Nothing of the real desktop session.
    pub(crate) fn desktop(&self) -> Desktop {
        Desktop {
            run_user: self.run_user(),
            ..Desktop::default()
        }
    }

    pub(crate) fn state_dir(&self) -> PathBuf {
        self.root.join("state")
    }

    pub(crate) fn bin(&self) -> PathBuf {
        self.root.join("bin")
    }

    pub(crate) fn agent(&self, multiplex: bool) -> PathBuf {
        self.agent_that(multiplex, "")
    }

    /// The fake agent, running `preamble` first.
    pub(crate) fn agent_that(&self, multiplex: bool, preamble: &str) -> PathBuf {
        let path = self.bin().join("fake-agent");
        let body = FAKE_AGENT
            .replace("MULTIPLEX", &multiplex.to_string())
            .replace("PREAMBLE", preamble);
        write_executable(&path, &body);
        path
    }

    /// The arguments the fake agent was started with; `None` when it never ran.
    pub(crate) fn agent_args(&self) -> Option<Vec<String>> {
        let args = std::fs::read_to_string(self.bin().join("fake-agent.args")).ok()?;
        Some(args.lines().map(str::to_owned).collect())
    }

    /// The pid the fake agent knows itself by.
    pub(crate) fn agent_pid(&self) -> u32 {
        let pid = std::fs::read_to_string(self.bin().join("fake-agent.pid")).unwrap();
        pid.trim().parse().unwrap()
    }

    pub(crate) fn config(&self) -> AcpConfig {
        AcpConfig {
            binary: PathBuf::from("/nonexistent/must-not-run"),
            state_dir: Some(self.state_dir()),
            request_timeout: Duration::from_secs(20),
            term_grace: Duration::from_secs(2),
            ..AcpConfig::default()
        }
    }

    pub(crate) fn managed_launch(&self, binary: PathBuf) -> ManagedLaunch {
        ManagedLaunch {
            lookup: BinaryLookup {
                explicit: Some(binary),
                search_path: Some(self.bin().into_os_string()),
                user_home: Some(self.user_home()),
            },
            home_flag: "--gemini-dir",
            app_data: "antigravity-acp",
            keyring: KeyringIsolation::Bwrap(DEFAULT_BWRAP_BINARY.into()),
            desktop: self.desktop(),
        }
    }

    pub(crate) fn managed(&self, binary: PathBuf) -> AcpRuntime {
        let launch = self.managed_launch(binary);
        AcpRuntime::managed(Arc::new(ProcfsHost), self.config(), launch)
    }

    /// The same agent on the user's own login, as the generic ACP runtime starts it.
    pub(crate) fn unisolated(&self, binary: PathBuf) -> AcpRuntime {
        let config = AcpConfig {
            binary,
            ..self.config()
        };
        AcpRuntime::new(Arc::new(ProcfsHost), config)
    }

    pub(crate) fn spec(&self) -> LaunchSpec {
        LaunchSpec {
            cwd: self.root.join("work"),
            env: [("HOME".to_owned(), self.user_home().display().to_string())].into(),
            ..LaunchSpec::default()
        }
    }

    pub(crate) fn ledger(&self) -> rusqlite::Connection {
        let mut db = rusqlite::Connection::open(self.state_dir().join(DATABASE_FILE)).unwrap();
        migrate_schema(&mut db).unwrap();
        db
    }

    fn pool(&self) -> AccountPool {
        AccountPool::new(
            &self.state_dir(),
            Some(&self.user_home()),
            Arc::new(NoProxy),
        )
        .unwrap()
    }

    pub(crate) fn unregistered_home(&self, account_id: &str) -> PathBuf {
        self.pool()
            .prepare_local_home("antigravity", account_id)
            .unwrap()
    }

    pub(crate) async fn register(&self, account_id: &str) -> PathBuf {
        let home_path = self.unregistered_home(account_id);
        let account = NewAccount {
            account_id: account_id.into(),
            provider: "antigravity".into(),
            provider_account_id: format!("id-{account_id}"),
            priority: 0,
            binding: Binding::Local {
                home_path: home_path.clone(),
            },
        };
        self.pool()
            .register(&self.ledger(), &account, 1)
            .await
            .unwrap();
        sign_in(&home_path, OAUTH_LOGIN);
        home_path
    }

    pub(crate) async fn start(
        &self,
        runtime: &AcpRuntime,
        key: &SessionKey,
    ) -> Result<(SessionBinding, String), PoolError> {
        let spec = self.spec();
        let binding = SessionBinding::fresh(runtime.prepare(key, &spec).await?);
        let launch = runtime.spawn(key, &spec, &binding).await?;
        Ok((binding, launch.external_session_id))
    }

    fn hosts(&self) -> Vec<HostRecord> {
        let mut found = Vec::new();
        let mut open = vec![self.state_dir().join(host_files::HOSTS_DIR)];
        while let Some(dir) = open.pop() {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    open.push(path);
                } else if path.ends_with(HOST_FILE) {
                    found.push(serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap());
                }
            }
        }
        found
    }
}

impl Drop for World {
    fn drop(&mut self) {
        for host in self.hosts() {
            let mut launch = in_process_launch(
                "cleanup".into(),
                &SessionBinding::fresh(akort_providers::pool::Prepared::default()),
            );
            launch.pid = Some(host.pid);
            launch.start_identity = Some(host.start_identity);
            let _ = terminate_verified(&ProcfsHost, &launch);
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// The folder a host's binding names, without any check.
pub(crate) fn dir_of(binding: &SessionBinding) -> PathBuf {
    let uri = binding.control_channel_uri.as_deref().unwrap();
    uri.strip_prefix("acp-fifo://").unwrap().into()
}

pub(crate) fn host_record(binding: &SessionBinding) -> HostRecord {
    serde_json::from_slice(&std::fs::read(dir_of(binding).join(HOST_FILE)).unwrap()).unwrap()
}

pub(crate) fn key(agent_id: &str) -> SessionKey {
    SessionKey {
        agent_id: agent_id.into(),
        harness_key: "antigravity".into(),
        provider_key: "antigravity".into(),
        account_key: ACCOUNT.into(),
    }
}

pub(crate) const OAUTH_LOGIN: &str = r#"{"token":{"access_token":"a","refresh_token":"r","token_type":"Bearer","expiry":"x"},"auth_method":"consumer"}"#;

pub(crate) fn sign_in(home: &Path, body: &str) {
    let folder = home.join("antigravity-acp");
    std::fs::create_dir_all(&folder).unwrap();
    chmod(&folder, 0o700);
    std::fs::write(folder.join("antigravity-oauth-token"), body).unwrap();
}

/// Whether bubblewrap works here; a test that needs it says so when it is skipped.
pub(crate) fn has_bwrap() -> bool {
    match KeyringIsolation::detect(&ContainmentPolicy::new()) {
        KeyringIsolation::Bwrap(_) => true,
        KeyringIsolation::Unavailable(reason) => {
            akort_daemon_kernel::test_support::without_rig(format!(
                "this test needs a working bubblewrap: {reason}"
            ));
            false
        }
    }
}

pub(crate) fn chmod(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// Written by another process: a write handle of our own could leak into a parallel spawn and make this file "busy".
pub(crate) fn write_executable(path: &Path, body: &str) {
    let mut child = Command::new("sh")
        .args(["-c", r#"cat > "$1" && chmod 755 "$1""#, "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(body.as_bytes()).unwrap();
    drop(stdin);
    assert!(child.wait().unwrap().success());
}
