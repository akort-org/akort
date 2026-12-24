use std::sync::Arc;

use akort_client::{AkortStore, BackendMode, DeviceScope, connect};
use gpui::{AppContext as _, TestAppContext};

use super::render_home;
use akort_ui_kit::layout::compute_layout;
use akort_ui_session::session::{DesktopSession, OWNER_REQUEST_READS, bootstrap_store};

#[gpui::test]
fn one_render_sorts_the_requests_once(cx: &mut TestAppContext) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let (store, shadow, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let scope = DeviceScope {
            environment_id: "env-local".to_owned(),
            principal_id: "owner-test".to_owned(),
            device_id: "desktop-local".to_owned(),
        };
        let store = AkortStore::new(connected.client.clone(), scope);
        let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
        (store, connected.shadow, mission_id)
    });
    let session =
        cx.new(|cx| DesktopSession::new(rt, store, shadow, "shadow", mission_id, false, cx));
    session.update(cx, |session, cx| {
        assert!(session.owner_requests().len() > 1);
        assert!(session.snapshot.missions.len() > 1);
        let layout = compute_layout(1440.0, 900.0, false, true);
        OWNER_REQUEST_READS.set(0);
        let _ = render_home(session, &layout, cx);
        assert_eq!(OWNER_REQUEST_READS.get(), 1);
    });
}
