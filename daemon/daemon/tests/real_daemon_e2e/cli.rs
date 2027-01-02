// SPDX-License-Identifier: AGPL-3.0-only
//! Case D: a CLI provider, with a fake `claude` given through `--adapter-bin`, and launches that fail.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use akort_proto::v1;

use super::api::{Api, Thread, accepted, reference};
use super::harness::{Akortd, POLL, Sandbox, until};

const MODEL: &str = "claude-opus-5-5";
const REPLY: &str = "fake claude reply";
const VISIBLE_WITHIN: Duration = Duration::from_secs(30);

const FAKE: &str = r#"#!/bin/sh
session=s
model=claude-opus-5-5
while [ $# -gt 0 ]; do
  case "$1" in
    --session-id|--resume) shift; session=$1 ;;
    --model) shift; model=$1 ;;
  esac
  shift
done
while IFS= read -r line; do
  case "$line" in
  *'"subtype":"initialize"'*)
    printf '%s\n' '{"type":"control_response","response":{"subtype":"success","request_id":"r1","response":{"models":[{"value":"opus","resolvedModel":"claude-opus-5-5","displayName":"Opus"}]}}}'
    ;;
  *'"type":"user"'*)
    uuid=$(printf '%s' "$line" | sed -nE 's/.*"uuid":"([^"]*)".*/\1/p')
    printf '{"type":"system","subtype":"init","claude_code_version":"2.1.358","session_id":"%s","model":"%s","tools":[],"mcp_servers":[{"name":"akort","status":"connected"}]}\n' "$session" "$model"
    printf '{"type":"assistant","session_id":"%s","message":{"role":"assistant","model":"%s","content":[{"type":"text","text":"fake claude reply"}],"usage":{"input_tokens":3,"output_tokens":2}}}\n' "$session" "$model"
    printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":10,"session_id":"%s","user_message_uuids":["%s"],"result":"done","usage":{"input_tokens":3,"output_tokens":2}}\n' "$session" "$uuid"
    ;;
  esac
done
"#;

/// Forgets to say which message its first answer is for. A resumed one answers as it should.
const FORGETFUL: &str = r#"#!/bin/sh
session=s
start=
model=claude-opus-5-5
while [ $# -gt 0 ]; do
  case "$1" in
    --session-id) shift; session=$1; start=new ;;
    --resume) shift; session=$1; start=resumed ;;
    --model) shift; model=$1 ;;
  esac
  shift
done
while IFS= read -r line; do
  case "$line" in
  *'"type":"user"'*)
    [ -s "$AKORT_WORKTREE/starts" ] && start=again
    echo "$session" >>"$AKORT_WORKTREE/starts"
    printf '%s\n' "$line" >>"$AKORT_WORKTREE/messages"
    uuid=$(printf '%s' "$line" | sed -nE 's/.*"uuid":"([^"]*)".*/\1/p')
    case "$start" in
      again) text="fake claude reply"; names="\"user_message_uuids\":[\"$uuid\"]," ;;
      *) text="half of the work"; names= ;;
    esac
    printf '{"type":"system","subtype":"init","claude_code_version":"2.1.358","session_id":"%s","model":"%s","tools":[],"mcp_servers":[{"name":"akort","status":"connected"}]}\n' "$session" "$model"
    printf '{"type":"assistant","session_id":"%s","message":{"role":"assistant","model":"%s","content":[{"type":"text","text":"%s"}]}}\n' "$session" "$model" "$text"
    printf '{"type":"result","subtype":"success","is_error":false,%s"duration_ms":10,"session_id":"%s","result":"done"}\n' "$names" "$session"
    ;;
  esac
done
"#;

fn bridge_binary() -> PathBuf {
    if let Some(path) = std::env::var_os("AKORT_MCP_BRIDGE_BIN") {
        return PathBuf::from(path);
    }
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let built = std::process::Command::new(cargo)
        .args([
            "build",
            "--offline",
            "-p",
            "akort-mcp-bridge",
            "--message-format=json",
        ])
        .stderr(std::process::Stdio::inherit())
        .output()
        .expect("run cargo build");
    assert!(
        built.status.success(),
        "cargo build -p akort-mcp-bridge failed"
    );
    String::from_utf8_lossy(&built.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|message| message["target"]["name"] == "akort-mcp-bridge")
        .filter_map(|message| message["executable"].as_str().map(PathBuf::from))
        .next_back()
        .expect("cargo reported no akort-mcp-bridge executable")
}

/// Written by a shell: a file open for writing here could leak into a concurrent fork and fail with `ETXTBSY`.
fn write_program(path: &Path, body: &str) {
    let written = std::process::Command::new("/bin/sh")
        .args(["-c", r#"printf '%s' "$2" >"$1" && chmod 755 "$1""#, "sh"])
        .arg(path)
        .arg(body)
        .status();
    assert!(written.expect("write the program").success());
}

/// A login folder shaped like Claude Code's, holding synthetic tokens.
fn write_login(sandbox: &Sandbox) -> PathBuf {
    let dir = sandbox.home().join(".claude");
    fs::create_dir(&dir).expect("login dir");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("mode");
    let file = dir.join(".credentials.json");
    let login = r#"{"claudeAiOauth":{"accessToken":"synthetic-access","refreshToken":"synthetic-refresh","expiresAt":4102444800000}}"#;
    fs::write(&file, login).expect("credentials");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).expect("mode");
    dir
}

/// A claude account connected on a daemon whose CLI is `bin_dir`/claude, and one pinned thread.
async fn claude_thread(sandbox: &Sandbox, bin_dir: &str, bridge: &Path) -> (Akortd, Api, Thread) {
    let bin = sandbox.home().join(bin_dir);
    fs::create_dir_all(&bin).expect("bin dir");
    let fake = bin.join("claude");
    write_program(&fake, FAKE);
    let login = write_login(sandbox);
    let flags = [
        "--adapter-bin".to_owned(),
        format!("claude={}", fake.display()),
        "--mcp-bridge".to_owned(),
        bridge.display().to_string(),
    ];
    let daemon = Akortd::start(sandbox, &flags);
    let mut api = Api::connect(sandbox, &daemon).await;

    let source = v1::AccountSource {
        r#ref: Some(reference("account_sources", "synthetic-claude")),
        kind: Some(v1::AccountSourceKind::Local as i32),
        harness_key: "claude".into(),
        enabled: true,
        upstream_identity: "local:claude:synthetic".into(),
        refresh_owner: Some(v1::AccountRefreshOwner::LocalHarness as i32),
        generation: 1,
        ..Default::default()
    };
    api.add_account(source, Some(&login)).await;
    api.connected("claude", MODEL).await;

    let project = api.folder_project(sandbox).await;
    let thread = api.empty_thread(&project, "cli thread").await;
    let pin = api.pin(&thread.agent).await.expect("pinned at create");
    let route = pin.route.expect("route");
    assert_eq!(
        (route.harness_key.as_str(), route.model_key.as_str()),
        ("claude", MODEL)
    );
    (daemon, api, thread)
}

async fn assert_replies(bin_dir: &str) {
    let sandbox = Sandbox::new();
    // An install ships the bridge next to akortd; a claude session needs it for MCP and its egress proxy.
    let (_daemon, mut api, thread) = claude_thread(&sandbox, bin_dir, &bridge_binary()).await;
    accepted(&api.send(&thread, "hello from akort").await);
    api.wait_for_text(&thread.thread, REPLY).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cli_provider_replies() {
    // The project folder, because it is one of the few places the worker sandbox mounts.
    assert_replies("work").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cli_provider_in_home_bin() {
    // Where Claude Code's native installer puts it.
    assert_replies(".local/bin").await;
}

/// Nothing is sent again by itself: the person reads how far claude came, and decides.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_for_no_message_is_explained_and_the_conversation_goes_on_in_a_new_program() {
    let sandbox = Sandbox::new();
    let (_daemon, mut api, thread) = claude_thread(&sandbox, "work", &bridge_binary()).await;
    let work = sandbox.home().join("work");
    write_program(&work.join("claude"), FORGETFUL);
    accepted(&api.send(&thread, "words-of-the-first").await);
    let why = "without saying which message it is for";
    api.wait_for_text(&thread.thread, why).await;
    let rows = api.transcript(&thread.thread).await;
    let half = rows.iter().position(|row| row == "half of the work");
    let half = half.unwrap_or_else(|| panic!("what claude wrote is gone: {rows:?}"));
    assert!(rows[half + 1].contains(why), "{rows:?}");
    api.settled(&thread).await;

    accepted(&api.send(&thread, "words-of-the-second").await);
    api.wait_for_text(&thread.thread, REPLY).await;
    api.settled(&thread).await;
    let state = api.agent(&thread).await.state;
    assert_eq!(state, Some(v1::AgentState::Waiting as i32));
    let rows = api.transcript(&thread.thread).await;
    assert_eq!(rows.last().map(String::as_str), Some(REPLY), "{rows:?}");
    let starts = fs::read_to_string(work.join("starts")).expect("starts");
    let (first, second) = starts.trim_end().split_once('\n').expect("two programs");
    assert_ne!(first, second, "a new program begins anew");
    let messages = fs::read_to_string(work.join("messages")).expect("messages");
    let messages: Vec<&str> = messages.lines().collect();
    let [first, second] = messages[..] else {
        panic!("a message went out twice: {messages:?}");
    };
    assert!(first.contains("words-of-the-first"), "{first}");
    // The second carries what was said before, because the new program does not know it.
    for words in [
        "words-of-the-first",
        "half of the work",
        "words-of-the-second",
    ] {
        assert!(second.contains(words), "{words}: {second}");
    }
    let rows = api.transcript(&thread.thread).await;
    assert_eq!(rows.iter().filter(|row| row.contains(why)).count(), 1);
}

/// The Send must end in something the owner can see, and the daemon must log why at WARN or higher.
async fn assert_failure_visible(sandbox: &Sandbox, bin_dir: &str, bridge: &Path, cause: &str) {
    let (daemon, mut api, thread) = claude_thread(sandbox, bin_dir, bridge).await;
    accepted(&api.send(&thread, "hello from akort").await);
    let seen = tokio::time::timeout(VISIBLE_WITHIN, async {
        loop {
            let rows = api.transcript(&thread.thread).await;
            let agent = api.agent(&thread).await;
            let marked = rows.iter().any(|row| row.starts_with("Not delivered:"));
            if marked || agent.state == Some(v1::AgentState::Failed as i32) {
                return;
            }
            tokio::time::sleep(POLL).await;
        }
    })
    .await;
    if seen.is_err() {
        let rows = api.transcript(&thread.thread).await;
        let agent = api.agent(&thread).await;
        panic!("the Send hangs silently: transcript {rows:?}, agent {agent:?}");
    }
    let log = daemon.log_text();
    let warned = log
        .lines()
        .any(|line| (line.contains("WARN") || line.contains("ERROR")) && line.contains(cause));
    assert!(warned, "no WARN names the launch error {cause:?}");
}

mod failed_launch_is_visible {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn broken_bridge() {
        let sandbox = Sandbox::new();
        // Its `egress` subcommand never reports ready, so the sandbox exits 98 before the CLI starts.
        let bridge = sandbox.path().join("akort-mcp-bridge");
        write_program(&bridge, "#!/bin/sh\nexec cat >/dev/null\n");
        let cause = "exited before signalling readiness";
        assert_failure_visible(&sandbox, "work", &bridge, cause).await;
    }

    /// Launched into the sandbox, then dead at once: the reason shows, and once the CLI works again so does the thread.
    #[tokio::test(flavor = "multi_thread")]
    async fn cli_that_dies_at_once_and_is_repaired() {
        let sandbox = Sandbox::new();
        let (daemon, mut api, thread) = claude_thread(&sandbox, "work", &bridge_binary()).await;
        let cli = sandbox.home().join("work/claude");
        write_program(&cli, "#!/nonexistent/node\n");
        accepted(&api.send(&thread, "hello from akort").await);
        until("a reason in the thread", async || {
            let rows = api.transcript(&thread.thread).await;
            let told = |row: &String| row.starts_with("Not ") && row.contains("could not run");
            rows.iter().any(told).then_some(())
        })
        .await;
        api.settled(&thread).await;
        let reasons = |rows: &[String]| rows.iter().filter(|row| row.starts_with("Not ")).count();
        assert_eq!(reasons(&api.transcript(&thread.thread).await), 1);
        assert!(daemon.log_text().lines().any(|line| {
            line.contains("WARN") && line.contains("could not run") && line.contains("claude")
        }));

        write_program(&cli, FAKE);
        accepted(&api.send(&thread, "hello again").await);
        api.wait_for_text(&thread.thread, REPLY).await;
        assert_eq!(reasons(&api.transcript(&thread.thread).await), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unmounted_binary() {
        let sandbox = Sandbox::new();
        // The sandbox never shows a private folder, not even for a CLI inside it.
        let cause = "is inside the private folder .config";
        assert_failure_visible(&sandbox, ".config/bin", &bridge_binary(), cause).await;
    }
}
