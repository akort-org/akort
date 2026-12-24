use super::composer::coordinator_queue_is_primary_for;
use super::*;
use akort_client::shadow::atlas::AGENT_MAP_VIEW;
use gpui::AssetSource;

#[test]
fn zero_left_wave_gutter_width_in_all_modes() {
    let modes = [
        LayoutMode::Portrait,
        LayoutMode::Laptop,
        LayoutMode::Expanded,
        LayoutMode::Wide,
    ];
    for mode in modes {
        assert_eq!(left_wave_gutter_width(mode), 0.0);
    }
}

#[test]
fn batch_progress_copy_uses_plain_language_without_barrier_jargon() {
    assert_eq!(batch_progress_label(4, 6), "Waiting on 4/6 leads");
    assert_eq!(batch_progress_label(6, 6), "All 6 leads done");
    assert_eq!(batch_progress_label(0, 3), "Waiting on 0/3 leads");
}

#[test]
fn needs_you_strip_height_is_32px() {
    assert_eq!(NEEDS_YOU_STRIP_H, 32.0);
}

#[test]
fn coordinator_queue_primary_emphasis_toggles_off_when_inline_agent_open() {
    assert!(coordinator_queue_is_primary_for(
        PanelTab::Tree,
        false,
        false,
        false,
        false,
    ));
    assert!(!coordinator_queue_is_primary_for(
        PanelTab::NeedsYou,
        false,
        false,
        false,
        false,
    ));
    assert!(!coordinator_queue_is_primary_for(
        PanelTab::Tree,
        true,
        false,
        false,
        false,
    ));
    assert!(!coordinator_queue_is_primary_for(
        PanelTab::Tree,
        false,
        true,
        false,
        false,
    ));
    assert!(!coordinator_queue_is_primary_for(
        PanelTab::Tree,
        false,
        false,
        true,
        false,
    ));
    assert!(coordinator_queue_is_primary_for(
        PanelTab::NeedsYou,
        true,
        false,
        true,
        true,
    ));
}

#[gpui::test]
fn coordinator_speaker_attribution_respects_author_role_and_label(cx: &mut gpui::TestAppContext) {
    use akort_client::shadow::atlas::ENV_LOCAL;
    use akort_client::{AkortStore, BackendMode, DeviceScope, connect};
    use gpui::AppContext as _;

    use akort_ui_session::session::bootstrap_store;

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
        store.close();
        (store, connected.shadow, mission_id)
    });
    let session =
        cx.new(|cx| DesktopSession::new(rt, store, shadow, "shadow", mission_id, false, cx));

    session.read_with(cx, |s, _| {
        let coord_seg = v1::TextSegment {
            author_id: "unknown-id".to_owned(),
            text: "Assistant reply".to_owned(),
            continuation_ref: None,
            author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerCoordinator as i32),
            author_label: Some("Coordinator".to_owned()),
        };
        assert!(matches!(
            message::resolve_text_author(s, None, None, &coord_seg),
            AuthorIdentity::Coordinator("Coordinator")
        ));

        let agent_seg = v1::TextSegment {
            author_id: AGENT_MAP_VIEW.to_owned(),
            text: "Patch ready".to_owned(),
            continuation_ref: None,
            author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32),
            author_label: Some("Map view".to_owned()),
        };
        assert!(matches!(
            message::resolve_text_author(s, None, None, &agent_seg),
            AuthorIdentity::Agent {
                title: "Map view",
                ..
            }
        ));

        let sys_seg = v1::TextSegment {
            author_id: "system".to_owned(),
            text: "Route switched".to_owned(),
            continuation_ref: None,
            author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerSystem as i32),
            author_label: Some("System".to_owned()),
        };
        assert!(matches!(
            message::resolve_text_author(s, None, None, &sys_seg),
            AuthorIdentity::System("System")
        ));
    });
}

#[test]
fn coordinator_lucide_icons_exist_in_assets() {
    let assets = akort_ui_kit::assets::AkortAssets;
    for name in [
        "orbit",
        "chevron-right",
        "chevron-down",
        "arrow-left-right",
        "arrow-up",
        "arrow-down",
        "info",
        "x",
        "diamond-plus",
    ] {
        let path = components::icon_path(name);
        assert!(
            assets.load(&path).unwrap().is_some(),
            "missing coordinator icon: {path}"
        );
    }
}
