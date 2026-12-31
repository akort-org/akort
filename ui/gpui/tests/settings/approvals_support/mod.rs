//! Shadow-backend session harness and account source fixtures for the approvals and settings tests.
#![allow(dead_code)]

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{AkortStore, BackendMode, DeviceScope, ShadowControls, StoreSnapshot, connect};
use akort_gpui::RootView;
use akort_gpui::session::{DesktopSession, bootstrap_store};
use akort_gpui::v1;
use akort_gpui::views::routing::AddSourceDraft;
use gpui::{AppContext as _, Entity, TestAppContext, VisualTestContext, px, size};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

pub fn analysis_scope() -> DeviceScope {
    DeviceScope {
        environment_id: ENV_LOCAL.to_owned(),
        principal_id: "owner-test".to_owned(),
        device_id: "desktop-local".to_owned(),
    }
}

pub struct Harness {
    pub rt: Arc<tokio::runtime::Runtime>,
    pub store: AkortStore,
    pub controls: ShadowControls,
    pub session: Entity<DesktopSession>,
    _root: Entity<RootView>,
    pub vcx: VisualTestContext,
}

pub fn open_harness(cx: &mut TestAppContext) -> Harness {
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let (store, controls, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let store = AkortStore::new(connected.client, analysis_scope());
        let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
        (
            store,
            connected.shadow.expect("shadow controls"),
            mission_id,
        )
    });
    let session = cx.new(|cx| {
        DesktopSession::new(
            rt.clone(),
            store.clone(),
            Some(controls.clone()),
            "Shadow",
            mission_id,
            false,
            cx,
        )
    });
    let (_root, vcx) = cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
    let vcx = vcx.clone();
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    vcx.run_until_parked();
    Harness {
        rt,
        store,
        controls,
        session,
        _root,
        vcx,
    }
}

impl Harness {
    pub fn settle(
        &self,
        cx: &mut TestAppContext,
        what: &str,
        pred: impl Fn(&StoreSnapshot) -> bool + Send + 'static,
    ) {
        self.rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), self.store.wait_for(pred))
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
                .expect("store stream alive");
        });
        cx.run_until_parked();
    }

    pub fn drive_rt(&self, cx: &mut TestAppContext) {
        self.rt.block_on(async {
            for _ in 0..20 {
                tokio::task::yield_now().await;
            }
        });
        cx.run_until_parked();
    }

    pub fn settle_session(
        &self,
        cx: &mut TestAppContext,
        what: &str,
        pred: impl Fn(&DesktopSession) -> bool,
    ) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if self.session.read_with(cx, |s, _| pred(s)) {
                return;
            }
            if std::time::Instant::now() >= deadline {
                panic!("timed out waiting for {what}");
            }
            self.drive_rt(cx);
        }
    }
}

pub fn source_ref(id: &str) -> Option<v1::Ref> {
    Some(v1::Ref {
        kind: "account_sources".to_owned(),
        id: id.to_owned(),
        revision: 1,
        environment_id: String::new(),
    })
}

pub fn account_ref(id: &str) -> Option<v1::Ref> {
    Some(v1::Ref {
        kind: "account".to_owned(),
        id: id.to_owned(),
        revision: 1,
        environment_id: String::new(),
    })
}

pub fn accounts_sources_snapshot(
    sources: impl IntoIterator<Item = v1::AccountSource>,
    accounts: impl IntoIterator<Item = (String, v1::Account)>,
    quotas: impl IntoIterator<Item = (String, v1::QuotaWindow)>,
) -> StoreSnapshot {
    let sources: BTreeMap<String, v1::AccountSource> = sources
        .into_iter()
        .map(|s| {
            let id = s.r#ref.as_ref().map(|r| r.id.clone()).unwrap_or_default();
            (id, s)
        })
        .collect();
    StoreSnapshot {
        account_sources: Arc::new(sources),
        accounts: Arc::new(accounts.into_iter().collect()),
        quotas: Arc::new(quotas.into_iter().collect()),
        ..Default::default()
    }
}

pub fn valid_local_draft(source_id: &str, upstream: &str) -> AddSourceDraft {
    AddSourceDraft {
        source_id: source_id.to_owned(),
        harness_key: "claude".to_owned(),
        kind: v1::AccountSourceKind::Local,
        label: "Local account".to_owned(),
        upstream_identity: upstream.to_owned(),
        base_url: String::new(),
        secret_scheme: None,
        secret_ref_override: String::new(),
        client_key_ref: None,
        home_path: format!("/srv/akort-state/accounts/claude/{source_id}"),
    }
}

pub fn valid_cliproxy_draft(source_id: &str, upstream: &str) -> AddSourceDraft {
    AddSourceDraft {
        source_id: source_id.to_owned(),
        harness_key: "claude".to_owned(),
        kind: v1::AccountSourceKind::Cliproxy,
        label: "CLIProxy account".to_owned(),
        upstream_identity: upstream.to_owned(),
        base_url: "https://proxy.example".to_owned(),
        secret_scheme: Some("keychain".to_owned()),
        secret_ref_override: String::new(),
        client_key_ref: Some(format!(
            "vault:akort/account/claude/{source_id}/client-key/a"
        )),
        home_path: String::new(),
    }
}

pub fn valid_custom_draft(source_id: &str, upstream: &str) -> AddSourceDraft {
    AddSourceDraft {
        source_id: source_id.to_owned(),
        harness_key: "claude".to_owned(),
        kind: v1::AccountSourceKind::Custom,
        label: "Custom gateway".to_owned(),
        upstream_identity: upstream.to_owned(),
        base_url: "https://gateway.example/v1".to_owned(),
        secret_scheme: None,
        secret_ref_override: String::new(),
        client_key_ref: None,
        home_path: String::new(),
    }
}
