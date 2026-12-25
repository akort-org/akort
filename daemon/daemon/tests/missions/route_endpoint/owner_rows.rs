//! No flag writes its address or key into a row the owner added, whatever the row's identity looks like.

use akort_daemon::routing::accounts::{Binding, get, is_managed_source};

use super::*;

const FLAG_KEY: &str = "FLAG_KEY";

fn own_row(provider: &str, id: &str, identity: &str, home: Option<String>) -> v1::AccountSource {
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
        upstream_identity: identity.into(),
        refresh_owner: Some(owner as i32),
        home_path: home,
        generation: 1,
        ..Default::default()
    }
}

async fn stored_binding(host: &Host, id: &str) -> Binding {
    let id = id.to_owned();
    let read = host.daemon.query_ledger(move |sql| {
        let row = get(sql, &id).expect("read").expect("row");
        assert!(is_managed_source(&row));
        Ok(row.binding)
    });
    read.await.expect("binding")
}

#[tokio::test]
async fn a_start_and_a_connect_leave_local_and_proxied_rows_alone() {
    for is_local in [true, false] {
        for is_legacy_like in [false, true] {
            let host = Host::new("route-owner-row");
            let id = "claude-own";
            let identity = match is_legacy_like {
                true => format!("legacy:{id}"),
                false => "owner@example.com".to_owned(),
            };
            let root = std::fs::canonicalize(host.dir.path()).expect("state dir");
            let home = root.join("accounts/claude").join(id);
            let home = is_local.then(|| home.to_string_lossy().into_owned());
            let request = v1::AddAccountSourceRequest {
                meta: common::meta(common::local(), 0),
                source: Some(own_row("claude", id, &identity, home)),
                ..Default::default()
            };
            assert_accepted(&host.daemon.submit(&owner(), request).await.expect("add"));
            let before = stored_binding(&host, id).await;

            let endpoint = AccountEndpoint {
                url: FLAG.into(),
                secret: Some(SecretRef::Env(FLAG_KEY.into())),
            };
            host.start_with(&BTreeMap::from([(id.to_owned(), endpoint)]))
                .await;
            assert_eq!(stored_binding(&host, id).await, before, "start: {identity}");

            let activated = host.daemon.host(move |tx| {
                let mut account = tx.get::<v1::Account>(id).cloned().expect("account");
                account.status = Some(v1::AccountLifecycleStatus::AccountStatusActive as i32);
                tx.put(account);
                Ok(())
            });
            activated.await.expect("host").expect("connectable");
            let request = v1::ConnectAccountRequest {
                meta: common::meta(common::local(), 0),
                host_profile_ref: Some(v1::Ref {
                    kind: ids::HARNESS_CLAUDE.into(),
                    id: id.into(),
                    environment_id: ids::ENV_LOCAL.into(),
                    ..Default::default()
                }),
            };
            assert_accepted(
                &host
                    .daemon
                    .submit(&owner(), request)
                    .await
                    .expect("connect"),
            );
            assert_eq!(
                stored_binding(&host, id).await,
                before,
                "connect: {identity}"
            );
            host.daemon.shutdown();
        }
    }
}
