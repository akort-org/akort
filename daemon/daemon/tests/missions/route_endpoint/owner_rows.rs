//! A flag that names an account of another provider stops the start, and nothing writes into that account's row.

use akort_daemon_routing::routing::accounts::{Binding, get};

use super::*;

const FLAG_KEY: &str = "FLAG_KEY";

fn own_row(provider: &str, id: &str, home: Option<String>) -> v1::AccountSource {
    let is_local = home.is_some();
    let (kind, owner) = match is_local {
        true => (
            v1::AccountSourceKind::Local,
            v1::AccountRefreshOwner::LocalHarness,
        ),
        false => (
            v1::AccountSourceKind::Cliproxy,
            v1::AccountRefreshOwner::Cliproxy,
        ),
    };
    v1::AccountSource {
        r#ref: Some(v1::Ref {
            kind: "account_sources".into(),
            id: id.into(),
            ..Default::default()
        }),
        kind: Some(kind as i32),
        harness_key: provider.into(),
        label: "Own".into(),
        // A disabled add needs no proxy to answer.
        enabled: is_local,
        base_url: (!is_local).then(|| "https://proxy.example".into()),
        secret_ref: (!is_local).then(|| account_secret_ref(SecretScheme::Vault, provider, id)),
        upstream_identity: "owner@example.com".into(),
        refresh_owner: Some(owner as i32),
        home_path: home,
        generation: 1,
        ..Default::default()
    }
}

async fn stored_binding(host: &Host, id: &str) -> (Binding, u64) {
    let id = id.to_owned();
    let read = host.daemon.query_ledger(move |sql| {
        let row = get(sql, &id).expect("read").expect("row");
        Ok((row.binding, row.generation))
    });
    read.await.expect("binding")
}

#[tokio::test]
async fn a_refused_start_and_a_reconnect_leave_local_and_proxied_rows_alone() {
    // The proxied row is Codex's: a Claude one would need both its keys stored first.
    for (is_local, provider, harness) in [
        (true, "claude", ids::HARNESS_CLAUDE),
        (false, "codex", ids::HARNESS_CODEX),
    ] {
        let host = Host::new("route-owner-row");
        let id = "own-account";
        let root = std::fs::canonicalize(host.dir.path()).expect("state dir");
        let home = root.join("accounts").join(provider).join(id);
        let home = is_local.then(|| home.to_string_lossy().into_owned());
        let request = v1::AddAccountSourceRequest {
            meta: common::meta(common::local(), 0),
            source: Some(own_row(provider, id, home)),
            ..Default::default()
        };
        assert_accepted(&host.daemon.submit(&owner(), request).await.expect("add"));
        let before = stored_binding(&host, id).await;

        let endpoint = AccountEndpoint {
            url: FLAG.into(),
            secret: Some(SecretRef::Env(FLAG_KEY.into())),
        };
        let flags = BTreeMap::from([(id.to_owned(), endpoint)]);
        let refused = reconcile_route_endpoints(&host.daemon, &flags).await;
        let refused = refused.expect_err("a flag routes only a Local /v1 account");
        assert!(!refused.contains(FLAG_KEY), "{refused}");
        assert!(!refused.contains("flag.example"), "{refused}");
        let recorded = |state: &akort_daemon_kernel::state::DaemonState| {
            let endpoint = state.internal.accounts[id].endpoint.clone();
            (endpoint, state.internal.route_endpoints.clone())
        };
        assert_eq!(host.daemon.read(recorded), (None, Flags::new()));
        assert_eq!(stored_binding(&host, id).await, before, "start");

        let disconnected = host.daemon.host(move |tx| {
            let mut account = tx.get::<v1::Account>(id).cloned().expect("account");
            account.status = Some(Status::AccountStatusDisconnected as i32);
            tx.put(account);
            Ok(())
        });
        disconnected.await.expect("host").expect("disconnected");
        if is_local {
            super::super::account_reconnect::sign_in(&host.daemon, provider, id);
        }
        let reconnected = host
            .set_status(harness, id, Status::AccountStatusActive)
            .await;
        // The proxied row was added turned off, so its reconnect is refused.
        match is_local {
            true => assert_accepted(&reconnected),
            false => assert_rejected(&reconnected, v1::IssueCode::GateBlocked),
        }
        assert_eq!(stored_binding(&host, id).await, before, "reconnect");
        host.daemon.shutdown();
    }
}
