//! Mobile FFI forwards `client_key_ref` and refuses adding a Claude CLIProxy source without one.

use std::sync::Arc;
use std::time::Duration;

use akort_client::v1;
use akort_mobile_ffi::*;

use super::wave4_ffi::test_scope;

const REFUSAL_MESSAGE: &str =
    "Add this account on your computer. A phone cannot store its client API key.";

fn shadow_session_on(device_id: String) -> Arc<MobileSession> {
    let scope = test_scope();
    let session = MobileSession::connect(
        MobileBackendMode::Shadow,
        scope.environment_id,
        scope.principal_id,
        device_id,
        None,
    )
    .unwrap();
    session
        .wait_until(
            |s| s.connection == MobileConnectionState::Live && !s.missions.is_empty(),
            Duration::from_secs(5),
        )
        .unwrap();
    session
}

fn cliproxy_input(
    id: &str,
    harness_key: &str,
    client_key_ref: Option<&str>,
) -> MobileAccountSourceInput {
    MobileAccountSourceInput {
        id: Some(id.to_owned()),
        revision: 0,
        kind: MobileAccountSourceKind::CliProxy,
        harness_key: harness_key.to_owned(),
        label: format!("Proxy {id}"),
        priority: 0,
        enabled: true,
        base_url: Some("https://proxy.example:8443".to_owned()),
        secret_ref: Some(format!("vault:akort/account/{harness_key}/{id}/api-key")),
        upstream_identity: format!("u-{id}"),
        refresh_owner: MobileAccountRefreshOwner::CliProxy,
        home_path: None,
        generation: 1,
        client_key_ref: client_key_ref.map(str::to_owned),
    }
}

#[test]
fn mobile_account_source_input_forwards_client_key_ref_to_wire() {
    let none_wire: v1::AccountSource = cliproxy_input("src-none", "codex", None).into();
    assert_eq!(none_wire.client_key_ref, None);

    let key_ref = "vault:akort/account/claude/src-a/client-key/a";
    let some_wire: v1::AccountSource = cliproxy_input("src-a", "claude", Some(key_ref)).into();
    assert_eq!(some_wire.client_key_ref.as_deref(), Some(key_ref));
}

#[test]
fn add_account_source_refuses_claude_cliproxy_without_client_key_before_sending() {
    let phone = shadow_session_on(test_scope().device_id);
    for (harness, client_key_ref) in [
        ("claude", None),
        ("claude", Some("")),
        ("claude", Some("   ")),
        ("Claude", None),
        (" claude ", None),
    ] {
        let err = phone
            .add_account_source(cliproxy_input("src-claude", harness, client_key_ref))
            .expect_err("Claude CLIProxy without client_key_ref must be refused");
        assert!(
            matches!(err, MobileError::InvalidArgument { ref message } if message == REFUSAL_MESSAGE),
            "expected InvalidArgument refusal before sending (not Unauthorized): {err:?}"
        );
    }
    phone.close();
}

#[test]
fn add_account_source_allows_claude_cliproxy_with_key_and_other_sources_without_key() {
    let session = shadow_session_on("device-desktop".to_owned());

    let claude_with_key = session
        .add_account_source(cliproxy_input(
            "src-claude-ok",
            "claude",
            Some("vault:akort/account/claude/src-claude-ok/client-key/a"),
        ))
        .unwrap();
    assert_eq!(claude_with_key.phase, MobileReceiptPhase::Completed);

    let codex_without_key = session
        .add_account_source(cliproxy_input("src-codex-ok", "codex", None))
        .unwrap();
    assert_eq!(codex_without_key.phase, MobileReceiptPhase::Completed);

    let claude_local = MobileAccountSourceInput {
        id: Some("src-claude-local".to_owned()),
        revision: 0,
        kind: MobileAccountSourceKind::Local,
        harness_key: "claude".to_owned(),
        label: "Local Claude".to_owned(),
        priority: 1,
        enabled: true,
        base_url: None,
        secret_ref: None,
        upstream_identity: "local:claude:work".to_owned(),
        refresh_owner: MobileAccountRefreshOwner::LocalHarness,
        home_path: None,
        generation: 1,
        client_key_ref: None,
    };
    let local_ok = session.add_account_source(claude_local).unwrap();
    assert_eq!(local_ok.phase, MobileReceiptPhase::Completed);

    session.close();
}
