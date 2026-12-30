//! A session on the shadow backend, small designs and attached artifacts for the unit tests.

use akort_client::shadow::atlas::{ENV_LOCAL, NODE_MAP_VIEW};
use akort_client::{AkortStore, BackendMode, DeviceScope, StoreSnapshot, connect};
use gpui::{AppContext as _, Entity, TestAppContext};

#[cfg(unix)]
use super::loader::LoadedDesign;
use super::scene::{LayerKind, LayerRow, LayerShape, PageRect};
use super::*;
use akort_ui_session::session::bootstrap_store;
use v1::design_artifact::Source;

pub(super) type Runtime = Arc<tokio::runtime::Runtime>;

pub(super) fn boot(cx: &mut TestAppContext) -> (Runtime, AkortStore, Entity<DesktopSession>) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let (store, shadow, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let scope = DeviceScope {
            environment_id: ENV_LOCAL.to_owned(),
            principal_id: "owner-test".to_owned(),
            device_id: "desktop-local".to_owned(),
        };
        let store = AkortStore::new(connected.client, scope);
        let mission_id = bootstrap_store(&store).await.expect("bootstraps");
        (store, connected.shadow, mission_id)
    });
    let session = cx.new(|cx| {
        let (rt, store) = (rt.clone(), store.clone());
        DesktopSession::new(rt, store, shadow, "Shadow", mission_id, false, cx)
    });
    (rt, store, session)
}

pub(super) fn artifact(source: Source) -> v1::DesignArtifact {
    v1::DesignArtifact {
        r#ref: Some(v1::Ref {
            kind: "design_artifacts".to_owned(),
            id: format!("{NODE_MAP_VIEW}@3"),
            revision: 3,
            ..Default::default()
        }),
        plan_id: "mission-live".to_owned(),
        node_id: NODE_MAP_VIEW.to_owned(),
        source: Some(source),
        content_digest: "sha256:abc123".to_owned(),
        revision: 3,
    }
}

pub(super) fn native() -> v1::DesignArtifact {
    artifact(Source::Path("ui/map.akd".to_owned()))
}

pub(super) fn layer(id: &str, kind: LayerKind, bounds: Option<PageRect>) -> LayerRow {
    LayerRow {
        id: id.to_owned(),
        name: id.to_owned(),
        kind,
        depth: usize::from(kind != LayerKind::Artboard),
        bounds,
        shape: bounds.and_then(LayerShape::upright),
        clip: None,
        is_mask: false,
        fill: None,
        text: None,
    }
}

#[cfg(unix)]
pub(super) fn load(rt: &Runtime, boards: &[&str]) -> Arc<LoadedDesign> {
    let boards: String = boards
        .iter()
        .map(|id| format!("artboard \"{id}\" id=\"{id}\" w=10 h=10 fill=#ffffff {{}}\n"))
        .collect();
    let source = format!("design \"D\" version=1 {{\n{boards}}}\n");
    let bundle = akort_design_host::DesignBundle::inline(&source).expect("a small source fits");
    let loading = super::loader::load_design(bundle.encode(), bundle.digest(), None);
    Arc::new(rt.block_on(loading).expect("the design loads"))
}

/// Makes `artifact` the only design of the mission and opens its review.
pub(super) fn put_on_screen(
    session: &mut DesktopSession,
    artifact: v1::DesignArtifact,
    cx: &mut Context<DesktopSession>,
) -> ArtifactCacheKey {
    session.detach_store_feed();
    session.snapshot = Arc::new(StoreSnapshot {
        design_gates: Arc::new(Default::default()),
        design_artifacts: Arc::new([("design".to_owned(), artifact)].into_iter().collect()),
        ..(*session.snapshot).clone()
    });
    let shown = sync_displayed_design(session, NODE_MAP_VIEW, cx);
    shown.expect("a design is attached").key
}

/// The attached form of `design`, under the digest that the daemon would give it.
#[cfg(unix)]
pub(super) fn attached(design: &LoadedDesign) -> v1::DesignArtifact {
    v1::DesignArtifact {
        content_digest: format!("sha256:{}", design.sha256()),
        ..native()
    }
}
