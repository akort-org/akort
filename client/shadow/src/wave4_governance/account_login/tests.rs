// SPDX-License-Identifier: AGPL-3.0-only
//! What the demo host does by itself; that it answers like the daemon is tested in `akort-client`.

use crate::atlas::{ENV_LOCAL, REJECTED_SIGN_IN_CODE, SIGN_IN_URL};
use crate::client::AkortClient;
use crate::{ClientError, ShadowBackend, ShadowControls, v1};
use v1::AccountLoginState as S;

const CODE: &str = "4/0AbSecretCode-77_z";

fn target() -> Option<v1::Target> {
    Some(v1::Target {
        environment_id: ENV_LOCAL.into(),
        ..Default::default()
    })
}

fn meta(client: &ShadowBackend) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        client_request_id: akort_proto::new_request_id(),
        device_id: client.caller_device_id().into(),
        target: target(),
        ..Default::default()
    })
}

/// The request id of an accepted sign-in to Antigravity.
async fn start(client: &ShadowBackend, name: &str) -> String {
    let request = v1::LaunchLocalAccountLoginRequest {
        meta: meta(client),
        provider_key: "antigravity".into(),
        account_name: Some(name.into()),
        ..Default::default()
    };
    let receipt = client.launch_local_account_login(request).await;
    let receipt = receipt.expect("answered");
    assert_eq!(receipt.phase(), v1::ReceiptPhase::Accepted, "{receipt:?}");
    receipt.client_request_id
}

async fn ask(
    client: &ShadowBackend,
    id: &str,
    code: Option<&str>,
) -> Result<(S, String), ClientError> {
    let request = v1::ContinueAccountLoginRequest {
        target: target(),
        client_request_id: id.into(),
        code: code.map(str::to_owned),
    };
    let told = client.continue_account_login(request).await?;
    Ok((told.state(), told.sign_in_url))
}

async fn ended(client: &ShadowBackend, id: &str) {
    let ends = async {
        while ask(client, id, None).await.expect("mine").0 != S::Ended {
            tokio::task::yield_now().await;
        }
    };
    let limit = std::time::Duration::from_secs(10);
    tokio::time::timeout(limit, ends).await.expect("it ends");
}

async fn rows(client: &ShadowBackend) -> Vec<v1::AccountSource> {
    let request = v1::ListAccountSourcesRequest::default();
    let listed = client.list_account_sources(request).await;
    listed.expect("listed").rows
}

fn world_text(controls: &ShadowControls) -> String {
    format!("{:?}", controls.shared.world.lock())
}

#[tokio::test]
async fn neither_the_code_nor_the_link_is_kept() {
    let (client, controls) = ShadowBackend::atlas();
    for code in [REJECTED_SIGN_IN_CODE, CODE] {
        let go_on = controls.hold_next_sign_in();
        let id = start(&client, "Client work").await;
        let waiting = ask(&client, &id, None).await.expect("mine");
        assert_eq!(waiting, (S::AwaitingCode, SIGN_IN_URL.to_owned()));
        ask(&client, &id, Some(code)).await.expect("taken");
        let finishing = world_text(&controls);
        assert!(finishing.contains(&id) && finishing.contains("Finishing"));
        go_on.send(()).expect("it is held");
        ended(&client, &id).await;
        for kept in [finishing, world_text(&controls)] {
            assert!(!kept.contains(code) && !kept.contains(SIGN_IN_URL));
        }
        assert_eq!(rows(&client).await.len(), usize::from(code == CODE));
    }
}

#[tokio::test]
async fn an_account_that_signed_in_with_a_code_can_be_renamed() {
    let (client, _controls) = ShadowBackend::atlas();
    let id = start(&client, "Client work").await;
    ask(&client, &id, Some(CODE)).await.expect("taken");
    ended(&client, &id).await;
    let mut row = rows(&client).await.remove(0);
    assert_eq!(row.harness_key, "antigravity");
    assert_eq!(row.label, "Client work");
    row.label = "Studio".into();
    let request = v1::UpdateAccountSourceRequest {
        meta: meta(&client),
        source: Some(row),
    };
    let receipt = client.update_account_source(request).await;
    let receipt = receipt.expect("renamed");
    assert_eq!(receipt.phase(), v1::ReceiptPhase::Completed);
    assert_eq!(rows(&client).await[0].label, "Studio");
}
