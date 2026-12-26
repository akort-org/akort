// SPDX-License-Identifier: AGPL-3.0-only
//! Cases C and F: the catalogue survives a restart and follows the server's list.

use akort_daemon::v1;

use crate::accounts::{MODEL, send_and_get_reply};
use crate::api::{Api, accepted};
use crate::harness::{Akortd, Sandbox, until};
use crate::mock::Mock;

async fn connected_daemon(sandbox: &Sandbox, mock: &Mock) -> (Akortd, Api) {
    let daemon = Akortd::start(sandbox, &[]);
    let mut api = Api::connect(sandbox, &daemon).await;
    api.add_endpoint(&mock.url).await;
    api.connected("local-v1", MODEL).await;
    (daemon, api)
}

/// Harness and model rows, sorted; a completed discovery first, so boot syncs are behind us.
async fn catalogue(api: &mut Api) -> (Vec<v1::Harness>, Vec<v1::Model>) {
    let receipt = api.discover("local-v1").await;
    assert_eq!(
        receipt.phase,
        Some(v1::ReceiptPhase::Completed as i32),
        "{receipt:?}"
    );
    let mut harnesses = api.harnesses().await;
    harnesses.sort_by(|a, b| a.harness_key.cmp(&b.harness_key));
    let mut models = api.models("local-v1").await;
    models.sort_by(|a, b| a.model_key.cmp(&b.model_key));
    (harnesses, models)
}

/// Flips the account's switch, as the settings screen does.
async fn set_enabled(api: &mut Api, enabled: bool) {
    let request = v1::ListAccountSourcesRequest {
        window: api.window(None),
        scan_local_logins: false,
    };
    let rows = api.routing.list_account_sources(request).await;
    let mut source = rows
        .expect("ListAccountSources")
        .into_inner()
        .rows
        .remove(0);
    source.enabled = enabled;
    let revision = source.r#ref.as_ref().expect("ref").revision;
    let request = v1::UpdateAccountSourceRequest {
        meta: api.meta(api.target(), revision),
        source: Some(source),
    };
    let receipt = api.routing.update_account_source(request).await;
    accepted(&receipt.expect("UpdateAccountSource").into_inner());
}

#[tokio::test(flavor = "multi_thread")]
async fn restart() {
    let sandbox = Sandbox::new();
    let mock = Mock::start(&[MODEL]).await;
    let (daemon, mut api) = connected_daemon(&sandbox, &mock).await;
    let project = api.folder_project(&sandbox).await;
    let thread = api.empty_thread(&project, "survives a restart").await;
    send_and_get_reply(&mut api, &mock, &thread, "before the restart").await;
    let before = catalogue(&mut api).await;
    daemon.terminate();

    let daemon = Akortd::start(&sandbox, &[]);
    let mut api = Api::connect(&sandbox, &daemon).await;
    api.connected("local-v1", MODEL).await;
    assert_eq!(
        catalogue(&mut api).await,
        before,
        "an unchanged catalogue is not rewritten"
    );
    send_and_get_reply(&mut api, &mock, &thread, "after the restart").await;

    set_enabled(&mut api, false).await;
    until("local-v1 to be Available with no account", async || {
        let row = api.harness("local-v1").await?;
        let available = row.connection == Some(v1::HarnessConnection::Available as i32);
        (available && row.account_count == 0).then_some(())
    })
    .await;
    set_enabled(&mut api, true).await;
    api.connected("local-v1", MODEL).await;
    send_and_get_reply(&mut api, &mock, &thread, "after enabling again").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn discover_rpc() {
    const SECOND: &str = "mock-model-b";
    let sandbox = Sandbox::new();
    let mut mock = Mock::start(&[MODEL]).await;
    let (_daemon, mut api) = connected_daemon(&sandbox, &mock).await;
    assert_eq!(api.model_keys("local-v1").await, [MODEL]);

    mock.serve_also(SECOND);
    let receipt = api.discover("local-v1").await;
    assert_eq!(
        receipt.phase,
        Some(v1::ReceiptPhase::Completed as i32),
        "{receipt:?}"
    );
    assert_eq!(api.model_keys("local-v1").await, [MODEL, SECOND]);

    mock.stop().await;
    let receipt = api.discover("local-v1").await;
    assert_eq!(
        receipt.phase,
        Some(v1::ReceiptPhase::Failed as i32),
        "{receipt:?}"
    );
    let provider = receipt.issue.as_ref().and_then(|i| i.provider.as_ref());
    let reason = provider.map(|p| p.reason_code.as_str()).unwrap_or_default();
    assert!(!reason.is_empty(), "no reason: {receipt:?}");
    assert!(
        !reason.contains("127.0.0.1"),
        "address in the reason: {reason}"
    );
    assert_eq!(api.model_keys("local-v1").await, [MODEL, SECOND]);
}
