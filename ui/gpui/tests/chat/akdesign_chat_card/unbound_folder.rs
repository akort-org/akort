//! A conversation without a folder: files do not open from the start folder, designs still ask the host.

use std::sync::Arc;

use akort_client::shadow::atlas::PROJECT_ATLAS;
use akort_client::v1;
use akort_gpui::views::agent_chat::design_card::source_card_cache_key;
use akort_gpui::views::agent_chat::links::{
    set_workspace_root_for_test, workspace_root_for_session, workspace_root_for_target,
};
use akort_gpui::views::design_inspector::akdesign::AkDesignSource;
use gpui::TestAppContext;

use super::harness::{ChatBodyHost, boot, draw, drive_card};

#[gpui::test]
fn the_start_folder_never_stands_in_for_a_missing_one(cx: &mut TestAppContext) {
    let (rt, session, store, intercept) = boot(cx);
    session.update(cx, |s, cx| {
        set_workspace_root_for_test(None, cx);
        let snapshot = Arc::make_mut(&mut s.snapshot);
        snapshot.projects = Arc::default();
        snapshot.plan_nodes = Arc::default();
        let missions = Arc::make_mut(&mut snapshot.missions);
        for mission in missions.values_mut() {
            mission.target_folders.clear();
        }
        assert_eq!(workspace_root_for_session(s, cx), None);
        assert_eq!(workspace_root_for_target(s, None, cx), None);
    });

    let source = AkDesignSource::WorkspaceFile {
        project_id: PROJECT_ATLAS.to_owned(),
        rel_path: "design/hero.fig".to_owned(),
    };
    let key = session.read_with(cx, |s, _| source_card_cache_key(s, None, &source));
    intercept.push_preview(v1::RenderDesignPreviewResponse {
        unavailable_reason: "stub".to_owned(),
        ..Default::default()
    });
    let (_, vcx) = cx.add_window_view(|_, _| ChatBodyHost {
        session: session.clone(),
        target: None,
        message_key: "m".to_owned(),
        body: "See design/hero.fig".to_owned(),
    });
    draw(vcx);
    drive_card(&rt, vcx, &key);
    let asked = intercept.state.preview_reqs.lock()[0].source.clone();
    let path = "design/hero.fig".to_owned();
    assert_eq!(
        asked,
        Some(v1::render_design_preview_request::Source::WorkspacePath(
            path
        ))
    );
    store.close();
}
