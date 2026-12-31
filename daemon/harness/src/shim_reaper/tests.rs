use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

use serde_json::json;

use super::*;
use crate::daemon::test_support::{self as ts, TempDir};

const SHIM: u32 = 4242;
const INSTANCE: &str = "0197-abc";

fn status(label: &str) -> StatusInfo {
    StatusInfo {
        version: 2,
        mode: StdioMode::Inherit,
        shim_pid: SHIM,
        child_pid: Some(SHIM + 1),
        child_alive: true,
        attached: false,
        bind_token: "bind".into(),
        label: label.into(),
        exited: None,
    }
}

fn write_record(state: &TempDir, provider: &str, bytes: &[u8]) {
    let folder = state.0.join(provider).join(INSTANCE);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&folder)
        .unwrap();
    let file = folder.join(HOST_FILE);
    std::fs::write(&file, bytes).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
}

fn record(state: &TempDir, provider: &str, agent: &str, pid: u32) {
    let record = match provider {
        "codex" => json!({ "agent_id": agent, "pid": pid, "codex_home": "/moved/away" }),
        _ => json!({ "agent_id": agent, "launcher": { "pid": pid, "start_identity": "s" } }),
    };
    write_record(state, provider, record.to_string().as_bytes());
}

fn named_by(state: HandleState) -> SessionHandle {
    let mut handle = ts::handle(&ts::key("a1", "codex", "acct"), state);
    handle.control_channel_uri = Some(format!("unix:///run/a1/cx/abc/app.sock#{INSTANCE}"));
    handle
}

fn kept(decision: Reap, because: &str) {
    assert!(
        matches!(&decision, Reap::Keep { reason } if reason.contains(because)),
        "expected {because:?}: {decision:?}"
    );
}

#[test]
fn t21_a_verified_leftover_is_reaped_and_so_is_one_without_a_record() {
    for provider in ["codex", "opencode"] {
        let state = TempDir::new("reaper-leftover");
        let label = format!("{provider}:a1:{INSTANCE}");
        let none = BootHandles::new(&state.0, &[]);
        assert_eq!(decide(&none, &status(&label)), Reap::Reap, "no record");
        // The Codex record names a home that no longer exists, as after a failed verification.
        record(&state, provider, "a1", SHIM);
        assert_eq!(decide(&none, &status(&label)), Reap::Reap);
        let closed = BootHandles::new(&state.0, &[named_by(HandleState::Closed)]);
        assert_eq!(decide(&closed, &status(&label)), Reap::Reap);
    }
}

#[test]
fn t21_a_host_that_any_open_session_names_is_kept() {
    let state = TempDir::new("reaper-named");
    record(&state, "codex", "a1", SHIM);
    for open in [
        HandleState::RecoveryHold,
        HandleState::Hibernated,
        HandleState::Hibernating,
        HandleState::Resuming,
        HandleState::Warm,
    ] {
        let handles = BootHandles::new(&state.0, &[named_by(open)]);
        kept(
            decide(&handles, &status(&format!("codex:a1:{INSTANCE}"))),
            "not closed",
        );
    }
}

#[test]
fn t21_unknown_labels_and_pipe_shims_are_kept() {
    let state = TempDir::new("reaper-labels");
    let none = BootHandles::new(&state.0, &[]);
    for label in [
        "",
        "codex",
        "codex:a1",
        "codex::i",
        "codex:a1:",
        "codex:a1:i:more",
        "codex:a1:../../etc",
        "claude:a1:i",
        "Codex:a1:i",
    ] {
        kept(decide(&none, &status(label)), "names no known host");
    }
    let pipe = StatusInfo {
        mode: StdioMode::Pipe,
        ..status(&format!("codex:a1:{INSTANCE}"))
    };
    kept(decide(&none, &pipe), "not a host shim");
}

#[test]
fn t21_a_record_that_contradicts_the_shim_or_cannot_be_read_keeps_it() {
    for provider in ["codex", "opencode"] {
        let state = TempDir::new("reaper-contradiction");
        let label = format!("{provider}:a1:{INSTANCE}");
        let none = BootHandles::new(&state.0, &[]);
        record(&state, provider, "a2", SHIM);
        kept(decide(&none, &status(&label)), "another agent");
        record(&state, provider, "a1", SHIM + 1);
        kept(decide(&none, &status(&label)), "another process");
        write_record(&state, provider, b"{");
        kept(decide(&none, &status(&label)), "unreadable");
    }
    let state = TempDir::new("reaper-no-launcher");
    let shared = json!({ "agent_id": "a1", "launcher": null }).to_string();
    write_record(&state, "opencode", shared.as_bytes());
    let none = BootHandles::new(&state.0, &[]);
    let label = format!("opencode:a1:{INSTANCE}");
    kept(decide(&none, &status(&label)), "another process");
}
