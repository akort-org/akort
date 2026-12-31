//! What a paired device may do with accounts: the demo host answers it like the daemon, word for word.

use akort_client::ShadowBackend;
use akort_daemon_kernel::identity::Actor;

use super::*;

const PHONE: &str = "phone";

enum Host {
    Demo(ShadowBackend),
    Real(Live),
}

fn seen(answer: Result<v1::Receipt, ClientError>) -> String {
    match answer {
        Ok(receipt) => format!("{:?} {:?}", phase(&receipt), issue_code(&receipt)),
        Err(error) => error.to_string(),
    }
}

macro_rules! ask {
    ($host:expr, $method:ident, $request:expr) => {
        match $host {
            Host::Demo(phone) => seen(within(phone.$method($request)).await),
            Host::Real(live) => {
                let phone = Actor::device("owner", PHONE);
                let answer = within(live.daemon.submit(&phone, $request)).await;
                seen(answer.map_err(ClientError::from))
            }
        }
    };
}

fn from_phone() -> Option<v1::CommandMeta> {
    let mut meta = m(env(), 0)?;
    meta.device_id = PHONE.to_owned();
    Some(meta)
}

async fn answers(host: &Host) -> Vec<(&'static str, String)> {
    let source = || Some(custom_source("src-phone", "local_v1", "up-phone", true));
    let sign_in =
        |provider: &str, source_id: &str, name: Option<&str>| v1::LaunchLocalAccountLoginRequest {
            meta: from_phone(),
            provider_key: provider.into(),
            source_id: source_id.into(),
            account_name: name.map(str::to_owned),
            ..Default::default()
        };
    let add = v1::AddAccountSourceRequest {
        meta: from_phone(),
        source: source(),
        import_source_path: None,
        ..Default::default()
    };
    let import = v1::AddAccountSourceRequest {
        source: Some(v1::AccountSource {
            home_path: None,
            ..local_source("src-phone", std::path::Path::new("/unused"))
        }),
        import_source_path: Some("/nonexistent/akort-seam-login".into()),
        ..add.clone()
    };
    let update = v1::UpdateAccountSourceRequest {
        meta: from_phone(),
        source: source(),
    };
    let remove = v1::RemoveAccountSourceRequest {
        meta: from_phone(),
        source_id: "src-phone".into(),
    };
    let reorder = v1::ReorderAccountSourcesRequest {
        meta: from_phone(),
        harness_key: "codex".into(),
        source_ids: Vec::new(),
    };
    let move_max = |status: v1::AccountLifecycleStatus| v1::SetAccountStatusRequest {
        harness_id: HARNESS_CLAUDE.into(),
        account_id: ACCOUNT_CLAUDE_MAX.into(),
        status: Some(status as i32),
        drain_policy: Some(v1::AccountDrainPolicy::AccountDrainKeepPins as i32),
        idempotency_key: akort_proto::new_request_id(),
    };
    let disconnect = move_max(v1::AccountLifecycleStatus::AccountStatusDisconnected);
    let reconnect = move_max(v1::AccountLifecycleStatus::AccountStatusActive);
    let status = v1::SetAccountStatusRequest {
        harness_id: HARNESS_CODEX.into(),
        account_id: ACCOUNT_NORTH.into(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusDraining as i32),
        drain_policy: Some(v1::AccountDrainPolicy::AccountDrainKeepPins as i32),
        idempotency_key: akort_proto::new_request_id(),
    };
    let list = v1::ListAccountSourcesRequest::default();
    let listed = match host {
        Host::Demo(phone) => within(phone.list_account_sources(list)).await,
        Host::Real(live) => {
            let phone = Actor::device("owner", PHONE);
            let read = live.daemon.read_account_sources(&phone, list);
            within(read).await.map_err(ClientError::from)
        }
    };
    let listed = listed.map(|page| page.rows.len());
    let named = sign_in("antigravity", "", Some("Work"));
    let unnamed = sign_in("codex", "", None);
    let renewal = sign_in("", "src-phone", None);
    let bad_name = sign_in("codex", "", Some("a/b"));
    vec![
        ("named", ask!(host, launch_local_account_login, named)),
        ("unnamed", ask!(host, launch_local_account_login, unnamed)),
        ("renewal", ask!(host, launch_local_account_login, renewal)),
        ("bad name", ask!(host, launch_local_account_login, bad_name)),
        ("add", ask!(host, add_account_source, add)),
        ("import", ask!(host, add_account_source, import)),
        ("update", ask!(host, update_account_source, update)),
        ("remove", ask!(host, remove_account_source, remove)),
        ("reorder", ask!(host, reorder_account_sources, reorder)),
        ("disconnect", ask!(host, set_account_status, disconnect)),
        ("reconnect", ask!(host, set_account_status, reconnect)),
        ("status", ask!(host, set_account_status, status)),
        ("list", format!("{:?}", listed.map_err(|e| e.to_string()))),
    ]
}

#[tokio::test]
async fn a_paired_device_gets_the_daemons_answer_to_every_account_call() {
    let (demo, _controls) = ShadowBackend::atlas();
    let demo = answers(&Host::Demo(demo.with_device_id(PHONE))).await;
    let live = Live::start_with(None).await;
    account_lifecycle::write_max_login(&live);
    let real = answers(&Host::Real(live)).await;
    let differ: Vec<_> = demo.iter().zip(&real).filter(|(a, b)| a != b).collect();
    assert!(differ.is_empty(), "{differ:#?}");
    for (call, answer) in &real[..4] {
        assert!(answer.contains("owner-only command"), "{call}: {answer}");
    }
    for call in ["disconnect", "reconnect"] {
        let answer = real.iter().find(|(name, _)| *name == call);
        let answer = &answer.expect("asked").1;
        assert!(answer.starts_with("Completed"), "{call}: {answer}");
    }
}
