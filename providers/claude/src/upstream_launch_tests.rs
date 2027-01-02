//! T8: one whole launch on a CLIProxy account shows neither of its keys in argv, the environment, a log or `Debug`.

use std::process::Command;

use akort_daemon_containment::containment::{
    ContainmentMode, ContainmentPolicy, ensure_agent_home_dir, ensure_agent_socket_dir,
    probe_containment_available,
};
use akort_daemon_kernel::mesh::SecretVault;
use akort_daemon_kernel::mesh::memory_vault::MemoryVault;
use akort_daemon_routing::routing::accounts::{
    ClientSlot, client_secret_ref, read_client_key, secret_key,
};
use akort_providers::agent_endpoint::MCP_SOCKET_FILE;
use parking_lot::Mutex;
use tracing::field::{Field, Visit};
use tracing::span;

use super::*;
use crate::permissions_test_support::in_time;

const MANAGEMENT_KEY: &str = "management-key-never-shown";
const AGENT: &str = "a1";
const MARK: &str = "mark-in-the-environment";
const READY: &[u8] = b"ready";

/// Records what it was started with, says so through a FIFO and stays until its stdin closes.
const FAKE_CLAUDE: &str = r#"#!/bin/sh
cd "$AKORT_WORKTREE" || exit 1
printf '%s\n' "$@" >claude.argv
env >claude.env
while [ $# -gt 0 ]; do
  if [ "$1" = --settings ]; then cat "$2" >claude.settings; fi
  shift
done
printf ready >claude.ready
cat >/dev/null
"#;

/// Tries to change and to remove its settings, then says whether they are as before and what lies beside them.
const CHANGING_CLAUDE: &str = r#"#!/bin/sh
cd "$AKORT_WORKTREE" || exit 1
while [ "$1" != --settings ]; do shift || exit 1; done
file=$2
before=$(cat "$file")
{ echo changed >"$file"; rm -f "$file"; } 2>/dev/null
{ if [ "$(cat "$file")" = "$before" ]; then echo kept; fi; ls -A "${file%/*}"; } >out 2>&1
mv out result
cat >/dev/null
"#;

/// Every event and span of this test binary as text, whichever thread it comes from.
#[derive(Clone, Default)]
struct Logged(Arc<Mutex<String>>);

impl Visit for Logged {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let text = format!("{field}={value:?}\n");
        self.0.lock().push_str(&text);
    }
}

impl tracing::Subscriber for Logged {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, attributes: &span::Attributes<'_>) -> span::Id {
        attributes.record(&mut self.clone());
        span::Id::from_u64(1)
    }

    fn record(&self, _: &span::Id, values: &span::Record<'_>) {
        values.record(&mut self.clone());
    }

    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        event.record(&mut self.clone());
    }

    fn enter(&self, _: &span::Id) {}

    fn exit(&self, _: &span::Id) {}
}

/// Stores both keys of the account and reads its grant as the daemon does; also returns the management key as stored.
async fn stored_keys(state: &Path, sql: &Connection) -> (UpstreamGrant, String) {
    let vault = MemoryVault::new();
    let management_ref = account_secret_ref(SecretScheme::Vault, "claude", PROXIED);
    let client_ref = client_secret_ref(SecretScheme::Vault, "claude", PROXIED, ClientSlot::A);
    for (secret_ref, key) in [(&management_ref, MANAGEMENT_KEY), (&client_ref, CLIENT_KEY)] {
        let name = secret_key(secret_ref).unwrap();
        vault.put(name, key.as_bytes()).await.unwrap();
    }
    sql.execute(
        "UPDATE account_sources SET client_secret_ref = ?2, base_url = 'http://127.0.0.1:8317/v1',
           generation = generation + 1 WHERE account_id = ?1",
        params![PROXIED, client_ref],
    )
    .unwrap();
    let read = read_client_key(state, &vault, PROXIED).await.unwrap();
    let read = read.expect("a CLIProxy account");
    let management = vault.get(secret_key(&management_ref).unwrap()).await;
    let management = management.unwrap().expect("the management key");
    let grant = UpstreamGrant {
        generation: read.generation,
        base_url: read.base_url,
        client_key: read.key,
        ..grant(1)
    };
    (grant, String::from_utf8(management.to_vec()).unwrap())
}

/// Written by a shell: a file open for writing here could leak into a concurrent fork and fail with `ETXTBSY`.
fn write_fake_claude(path: &Path, script: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let written = Command::new("/bin/sh")
        .args(["-c", r#"printf '%s' "$2" >"$1" && chmod 755 "$1""#, "sh"])
        .arg(path)
        .arg(script)
        .status()
        .unwrap();
    assert!(written.success());
}

#[tokio::test]
async fn a_whole_proxy_launch_shows_neither_key_outside_its_private_settings_file() {
    let logged = Logged::default();
    tracing::subscriber::set_global_default(logged.clone())
        .expect("no other test of this binary sets the global subscriber");

    let (dir, state, sql) = proxied_state();
    let worktree = dir.0.join("w");
    let binary = worktree.join("bin/claude");
    write_fake_claude(&binary, FAKE_CLAUDE);
    let sockets = ensure_agent_socket_dir(&state, AGENT).unwrap();
    let _mcp = std::os::unix::net::UnixListener::bind(sockets.join(MCP_SOCKET_FILE)).unwrap();
    let ready = worktree.join("claude.ready");
    rustix::fs::mknodat(
        rustix::fs::CWD,
        &ready,
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::from_raw_mode(0o600),
        0,
    )
    .unwrap();
    // Read-write, so the pipe reports no EOF before the fake claude opens it.
    let mut ready = tokio::net::unix::pipe::OpenOptions::new()
        .read_write(true)
        .open_receiver(&ready)
        .unwrap();

    let (grant, management) = stored_keys(&state, &sql).await;
    let shown_grant = format!("{grant:?}");
    let spec = LaunchSpec {
        cwd: worktree.clone(),
        env: [("T8_MARK".to_owned(), MARK.to_owned())].into(),
        upstream: Some(Arc::new(grant)),
        ..LaunchSpec::default()
    };
    let fake_bwrap = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../daemon/daemon/tests/provider_adapters_e2e/fixtures/claude/fake-bwrap.sh");
    let cli = ClaudeCli::new(
        Arc::new(ProcfsHost),
        ClaudeConfig {
            binary,
            state_dir: Some(state.clone()),
            containment: ContainmentPolicy::new().with_bwrap_binary(fake_bwrap),
            mcp_bridge: Some(McpBridge {
                command: "/bin/true".into(),
                args: Vec::new(),
            }),
            ..ClaudeConfig::default()
        },
    );
    let left_by_an_earlier_build = ensure_agent_home_dir(&state, AGENT)
        .unwrap()
        .join("akort-upstream.json");
    std::fs::write(&left_by_an_earlier_build, "{}").unwrap();
    let key = ts::key(AGENT, "claude", PROXIED);
    let prepared = in_time("prepare", cli.prepare(&key, &spec)).await.unwrap();
    let binding = SessionBinding::fresh(prepared);
    let launch = in_time("spawn", cli.spawn(&key, &spec, &binding))
        .await
        .expect("a CLIProxy account with a grant launches");
    let mut said = [0; READY.len()];
    let started = tokio::io::AsyncReadExt::read_exact(&mut ready, &mut said);
    in_time("the fake claude's record", started).await.unwrap();
    assert_eq!(said, READY);
    let mode = cli.containment_mode(&launch);
    assert_eq!(mode, Some(ContainmentMode::Contained));

    assert!(!left_by_an_earlier_build.exists());
    let name = format!("claude-settings-{}.json", launch.external_session_id);
    let folder = state.canonicalize().unwrap().join("launch_context");
    let settings = folder.join(name);
    let found = std::fs::symlink_metadata(&settings).unwrap();
    assert!(found.is_file());
    assert_eq!(found.permissions().mode() & 0o777, 0o600);
    let recorded = |name: &str| std::fs::read_to_string(worktree.join(name)).unwrap();
    let read_by_claude = recorded("claude.settings");
    assert_eq!(std::fs::read_to_string(&settings).unwrap(), read_by_claude);
    in_time("terminate", cli.terminate(&launch)).await.unwrap();
    assert!(!settings.exists());
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&read_by_claude).unwrap(),
        serde_json::json!({"env": {
            "ANTHROPIC_BASE_URL": "http://127.0.0.1:8317",
            "ANTHROPIC_AUTH_TOKEN": CLIENT_KEY,
        }})
    );

    // The same search finds each key where it does belong.
    assert!(read_by_claude.contains(CLIENT_KEY));
    assert!(management.contains(MANAGEMENT_KEY));
    let settings_flag = format!("--settings\n{}\n", settings.display());
    let session = format!("session={}\n", launch.external_session_id);
    let log = logged.0.lock().clone();
    assert!(log.contains("message=claude session launched\n"));
    // Each place comes with text that is really there, so an empty record cannot pass.
    for (place, text, present) in [
        (
            "claude's argv",
            recorded("claude.argv"),
            settings_flag.as_str(),
        ),
        (
            "the sandbox's argv",
            recorded("bwrap.argv"),
            settings_flag.as_str(),
        ),
        ("the sandbox's --setenv", recorded("bwrap.argv"), MARK),
        ("claude's environment", recorded("claude.env"), MARK),
        ("the log", log, session.as_str()),
        ("Debug of the grant", shown_grant, PROXIED),
        ("Debug of the launch", format!("{spec:?}"), "UpstreamGrant"),
    ] {
        assert!(text.contains(present), "{place} lacks {present}: {text}");
        for key in [CLIENT_KEY, MANAGEMENT_KEY] {
            assert!(!text.contains(key), "{place} shows {key}");
        }
    }
}

#[tokio::test]
async fn each_launch_on_one_account_has_its_own_settings_that_its_sandbox_cannot_write() {
    let policy = ContainmentPolicy::new();
    if let Err(error) = probe_containment_available(&policy) {
        akort_daemon_kernel::test_support::without_rig(format!("no working sandbox: {error}"));
        return;
    }
    let (dir, state, sql) = proxied_state();
    let binary = dir.0.join("bin/claude");
    write_fake_claude(&binary, CHANGING_CLAUDE);
    let grant = Arc::new(stored_keys(&state, &sql).await.0);
    let cli = ClaudeCli::new(
        Arc::new(ProcfsHost),
        ClaudeConfig {
            containment: policy.with_extra_ro_path(dir.0.join("bin")),
            binary,
            state_dir: Some(state.clone()),
            mcp_bridge: Some(McpBridge {
                command: "/bin/true".into(),
                args: Vec::new(),
            }),
            ..ClaudeConfig::default()
        },
    );
    let folder = state.join("launch_context");
    let mut running = Vec::new();
    for agent in ["a1", "a2"] {
        let spec = LaunchSpec {
            cwd: dir.0.join(agent),
            upstream: Some(grant.clone()),
            ..LaunchSpec::default()
        };
        std::fs::create_dir_all(&spec.cwd).unwrap();
        let sockets = ensure_agent_socket_dir(&state, agent).unwrap();
        let _mcp = std::os::unix::net::UnixListener::bind(sockets.join(MCP_SOCKET_FILE)).unwrap();
        let key = ts::key(agent, "claude", PROXIED);
        let binding = SessionBinding::fresh(Prepared::default());
        let launch = in_time("spawn", cli.spawn(&key, &spec, &binding))
            .await
            .unwrap();
        let result = spec.cwd.join("result");
        in_time("the script inside the sandbox", async {
            while !result.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await;
        let own = format!("claude-settings-{}.json", launch.external_session_id);
        let said = std::fs::read_to_string(result).unwrap();
        assert_eq!(said, format!("kept\n{own}\n"));
        running.push(launch);
    }
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 2);
    for launch in &running {
        in_time("terminate", cli.terminate(launch)).await.unwrap();
    }
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);
}
