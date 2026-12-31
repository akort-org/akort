use std::sync::Arc;

use akort_client::{AkortStore, BackendMode, DeviceScope, connect};
use gpui::{AppContext as _, TestAppContext};

use super::render_home;
use crate::v1::owner_request::Body;
use akort_ui_kit::layout::compute_layout;
use akort_ui_session::session::{DesktopSession, OWNER_REQUEST_READS, bootstrap_store};

#[gpui::test]
fn more_requests_do_not_have_a_render_sort_them_more_often(cx: &mut TestAppContext) {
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
        let mut reads_of_a_render = |session: &DesktopSession| {
            OWNER_REQUEST_READS.set(0);
            let _ = render_home(session, &layout, cx);
            OWNER_REQUEST_READS.get()
        };
        let few = reads_of_a_render(session);
        assert!(few > 0);
        let snapshot = Arc::make_mut(&mut session.snapshot);
        let requests = Arc::make_mut(&mut snapshot.requests);
        let is_plain = |body: &Option<Body>| !matches!(body, Some(Body::ActionPrompt(_)) | None);
        let plain = requests.values().find(|req| is_plain(&req.body));
        let plain = plain.expect("a request without a banner").clone();
        for n in 0..50 {
            let mut request = plain.clone();
            let id = format!("request-more-{n}");
            request
                .r#ref
                .as_mut()
                .expect("it has an id")
                .id
                .clone_from(&id);
            requests.insert(id, request);
        }
        assert_eq!(reads_of_a_render(session), few);
    });
}
