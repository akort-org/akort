//! The composer of an inline agent chat takes keys, the caret and the clipboard.

use std::sync::Arc;

use akort_client::shadow::atlas::{AGENT_CLIENT, ENV_LOCAL};
use akort_client::{AkortStore, BackendMode, DeviceScope, connect};
use gpui::{AppContext as _, ClipboardItem, px, size};

use crate::RootView;
use akort_ui_kit::shortcuts::register_keybindings;
use akort_ui_session::composer::inputs::{focus_handle_for_test, is_any_composer_focused};
use akort_ui_session::session::{AgentPresentation, DesktopSession, bootstrap_store};

#[gpui::test]
fn inline_composer_live_editing_caret_and_clipboard_paste(cx: &mut gpui::TestAppContext) {
    let rt = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
    let (store, shadow, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let scope = DeviceScope {
            environment_id: ENV_LOCAL.to_owned(),
            principal_id: "owner-test".to_owned(),
            device_id: "desktop-local".to_owned(),
        };
        let store = AkortStore::new(connected.client.clone(), scope);
        let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
        (store, connected.shadow, mission_id)
    });
    cx.update(register_keybindings);
    let session =
        cx.new(|cx| DesktopSession::new(rt, store, shadow, "shadow", mission_id, false, cx));
    let (_root, vcx) = cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
    let mut vcx = vcx.clone();
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    session.update(&mut vcx, |s, cx| {
        assert!(s.open_agent_inline_by_id(AGENT_CLIENT, cx));
    });
    vcx.run_until_parked();

    let thread_id = session.read_with(&vcx, |s, _| {
        s.inline_agent
            .as_ref()
            .expect("inline agent open")
            .thread_id
            .clone()
    });
    vcx.update(|window, cx| {
        let handle = focus_handle_for_test(AgentPresentation::Inline, &thread_id, cx);
        window.focus(&handle, cx);
        assert!(is_any_composer_focused(window, cx));
    });
    vcx.run_until_parked();

    vcx.simulate_keystrokes("a b d left c");
    assert_eq!(
        session.read_with(&vcx, |s, _| s.thread_draft(&thread_id)),
        "abcd"
    );

    vcx.simulate_keystrokes("home delete end backspace");
    assert_eq!(
        session.read_with(&vcx, |s, _| s.thread_draft(&thread_id)),
        "bc"
    );

    vcx.update(|_, cx| {
        cx.write_to_clipboard(ClipboardItem::new_string("XY".to_owned()));
    });
    vcx.simulate_keystrokes("left ctrl-v");
    assert_eq!(
        session.read_with(&vcx, |s, _| s.thread_draft(&thread_id)),
        "bXYc"
    );

    vcx.simulate_keystrokes("ctrl-k");
    assert!(session.read_with(&vcx, |s, _| s.command_palette_open));
}
