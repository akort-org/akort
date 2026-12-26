// SPDX-License-Identifier: AGPL-3.0-only
//! Cases A, B and E: a fresh daemon without an account, then with one.

use std::fs;

use akort_daemon::v1;

use crate::api::{Api, Thread, accepted, blocked_reason};
use crate::harness::{Akortd, Sandbox, until};
use crate::mock::Mock;

pub const MODEL: &str = "mock-model-a";
const HELLO: &str = "hello from akort";
const PROVIDERS: [&str; 5] = ["antigravity", "claude", "codex", "local-v1", "opencode"];

/// Pinned on the mock model, the Send delivered to the mock and its reply in the transcript.
pub async fn send_and_get_reply(api: &mut Api, mock: &Mock, thread: &Thread, text: &str) {
    let before = mock.requests().len();
    accepted(&api.send(thread, text).await);
    api.wait_for_text(&thread.thread, &Mock::reply(before + 1))
        .await;
    let requests = mock.requests();
    assert_eq!(requests.len(), before + 1, "one request for one Send");
    assert!(requests[before].contains(text), "{}", requests[before]);
    let pin = api.pin(&thread.agent).await.expect("a pin");
    let route = pin.route.expect("a route");
    assert_eq!(
        (route.harness_key.as_str(), route.model_key.as_str()),
        ("local-v1", MODEL)
    );
    api.settled(thread).await;
}

async fn assert_refused_without_account(api: &mut Api, thread: &Thread) {
    let reason = blocked_reason(&api.send(thread, HELLO).await);
    assert!(
        reason.contains("Connect an account"),
        "not actionable: {reason:?}"
    );
    assert_eq!(api.transcript(&thread.thread).await, Vec::<String>::new());
    assert!(api.pin(&thread.agent).await.is_none(), "nothing to pin");
}

#[tokio::test(flavor = "multi_thread")]
async fn no_accounts() {
    let sandbox = Sandbox::new();
    let daemon = Akortd::start(&sandbox, &[]);
    let mut api = Api::connect(&sandbox, &daemon).await;

    let rows = until("the five providers", async || {
        let rows = api.harnesses().await;
        (rows.len() >= PROVIDERS.len()).then_some(rows)
    })
    .await;
    let mut keys: Vec<&str> = rows.iter().map(|h| h.harness_key.as_str()).collect();
    keys.sort_unstable();
    assert_eq!(keys, PROVIDERS);
    for row in &rows {
        let available = Some(v1::HarnessConnection::Available as i32);
        assert_eq!(row.connection, available, "{row:?}");
        assert_eq!((row.account_count, row.model_count), (0, 0), "{row:?}");
    }
    for key in PROVIDERS {
        assert_eq!(api.model_keys(key).await, Vec::<String>::new(), "{key}");
    }

    let project = api.folder_project(&sandbox).await;
    let thread = api.empty_thread(&project, "no account yet").await;
    assert_refused_without_account(&mut api, &thread).await;
    // A second try is refused the same way, not queued behind a stuck first one.
    assert_refused_without_account(&mut api, &thread).await;
}

/// A synthetic Claude Code history below the temp HOME, for the real import RPCs.
fn write_claude_history(sandbox: &Sandbox) -> std::path::PathBuf {
    let cwd = sandbox.home().join("old-project");
    let root = sandbox.home().join("history/.claude");
    let dir = root.join("projects/old-project");
    fs::create_dir_all(&cwd).expect("cwd");
    fs::create_dir_all(&dir).expect("history dir");
    let line = |role: &str, text: &str| {
        serde_json::json!({
            "type": role,
            "sessionId": "11111111-2222-4333-8444-555555555555",
            "cwd": cwd,
            "timestamp": "2026-01-01T00:00:00Z",
            "message": { "role": role, "content": text },
        })
        .to_string()
    };
    let history = format!(
        "{}\n{}\n",
        line("user", "imported question"),
        line("assistant", "imported answer"),
    );
    fs::write(
        dir.join("11111111-2222-4333-8444-555555555555.jsonl"),
        history,
    )
    .expect("jsonl");
    root
}

#[tokio::test(flavor = "multi_thread")]
async fn connect_then_send() {
    let sandbox = Sandbox::new();
    let daemon = Akortd::start(&sandbox, &[]);
    let mut api = Api::connect(&sandbox, &daemon).await;
    let project = api.folder_project(&sandbox).await;
    let early = api.empty_thread(&project, "made before the account").await;
    assert_refused_without_account(&mut api, &early).await;

    let mock = Mock::start(&[MODEL]).await;
    api.add_endpoint(&mock.url).await;
    api.connected("local-v1", MODEL).await;

    // (1) A thread created now is pinned at once.
    let fresh = api.empty_thread(&project, "made after the account").await;
    let pin = api.pin(&fresh.agent).await.expect("pinned at create");
    assert_eq!(pin.route.expect("route").model_key, MODEL);
    send_and_get_reply(&mut api, &mock, &fresh, HELLO).await;

    // (2) An imported thread is pinned by its first Send.
    let before = api.missions_list().await.len();
    let history = write_claude_history(&sandbox);
    api.preview_stage_commit("claude", &history).await;
    let missions = api.missions_list().await;
    assert_eq!(missions.len(), before + 1, "{missions:?}");
    let known = [early.mission.as_str(), fresh.mission.as_str()];
    let imported = missions
        .iter()
        .filter_map(|m| m.r#ref.as_ref())
        .find(|r| !known.contains(&r.id.as_str()))
        .expect("the imported mission")
        .id
        .clone();
    let imported = api.thread_of(&imported).await;
    assert!(
        api.pin(&imported.agent).await.is_none(),
        "import pins nothing"
    );
    send_and_get_reply(&mut api, &mock, &imported, "continue the imported work").await;

    // (3) The thread refused before the account existed works now, without the refused text.
    send_and_get_reply(&mut api, &mock, &early, "now it can run").await;
    let rows = api.transcript(&early.thread).await;
    assert!(!rows.iter().any(|row| row.contains(HELLO)), "{rows:?}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs M2"]
async fn goal_create() {
    let sandbox = Sandbox::new();
    let daemon = Akortd::start(&sandbox, &[]);
    let mut api = Api::connect(&sandbox, &daemon).await;
    let project = api.folder_project(&sandbox).await;

    let before = api.missions_list().await.len();
    let reason = blocked_reason(&api.create(&project, "goal", HELLO).await);
    assert!(
        reason.contains("Connect an account"),
        "not actionable: {reason:?}"
    );
    assert_eq!(
        api.missions_list().await.len(),
        before,
        "a refusal writes nothing"
    );

    let mock = Mock::start(&[MODEL]).await;
    api.add_endpoint(&mock.url).await;
    api.connected("local-v1", MODEL).await;
    let receipt = api.create(&project, "goal", HELLO).await;
    accepted(&receipt);
    let thread = api.thread_of(&receipt.result.expect("mission").id).await;
    api.wait_for_text(&thread.thread, &Mock::reply(1)).await;
    assert!(mock.requests()[0].contains(HELLO), "{:?}", mock.requests());
}
