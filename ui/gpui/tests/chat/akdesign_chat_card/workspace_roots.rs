use std::path::PathBuf;
use std::sync::Arc;

use akort_client::shadow::atlas::PROJECT_ATLAS;
use akort_client::v1;
use akort_gpui::views::agent_chat::design_card::{clear_design_card_cache, source_card_cache_key};
use akort_gpui::views::agent_chat::links::{
    cache_project_roots, extract_design_file_tokens_for_root, normalize_design_rel_path_for_root,
    set_workspace_root_for_test, workspace_root_for_target,
};
use akort_gpui::views::design_inspector::akdesign::AkDesignSource;
use gpui::TestAppContext;

use super::harness::{ChatBodyHost, boot, drive_card};

fn v1_ref(id: &str) -> Option<v1::Ref> {
    Some(v1::Ref {
        id: id.into(),
        ..Default::default()
    })
}

#[gpui::test]
fn mission_selected_folder_overrides_legacy_root_for_absolute_links(cx: &mut TestAppContext) {
    let (rt, session, _store, intercept) = boot(cx);
    let legacy = PathBuf::from("/workspace/repo-legacy");
    let selected = PathBuf::from("/workspace/repo-selected");
    let root = session.update(cx, |s, cx| {
        let env_id = s.store.scope().environment_id.clone();
        let mid = s.active_mission_id.clone();
        let snap = Arc::make_mut(&mut s.snapshot);
        Arc::make_mut(&mut snap.missions)
            .get_mut(&mid)
            .unwrap()
            .target_folders = vec!["/workspace/repo-selected/".into()];
        let legacy_project = v1::Project {
            r#ref: v1_ref(PROJECT_ATLAS),
            workspace_ref: v1_ref(&legacy.to_string_lossy()),
            ..Default::default()
        };
        cache_project_roots(&env_id, &[legacy_project], cx);
        set_workspace_root_for_test(None, cx);
        clear_design_card_cache(cx);
        workspace_root_for_target(s, None, cx)
    });
    assert_eq!(root.as_deref(), Some(selected.as_path()));

    let sel_link = "/workspace/repo-selected/design/card.akdesign";
    let leg_link = "/workspace/repo-legacy/design/card.akdesign";
    assert_eq!(
        normalize_design_rel_path_for_root(root.as_deref(), sel_link).as_deref(),
        Some("design/card.akdesign")
    );
    assert_eq!(
        normalize_design_rel_path_for_root(root.as_deref(), leg_link),
        None
    );
    let body = format!("Compare {leg_link} and {sel_link}");
    let tokens = extract_design_file_tokens_for_root(&body, root.as_deref());
    assert_eq!(tokens.len(), 1);
    assert_eq!(tokens[0].1, sel_link);

    intercept.push_preview(v1::RenderDesignPreviewResponse {
        title: "Selected Card".into(),
        unavailable_reason: "stub".into(),
        ..Default::default()
    });
    let expected = AkDesignSource::WorkspaceFile {
        project_id: PROJECT_ATLAS.into(),
        rel_path: "design/card.akdesign".into(),
    };
    let cache_key = session.read_with(cx, |s, _| source_card_cache_key(s, None, &expected));
    let (_, vcx) = cx.add_window_view(|_, _| ChatBodyHost {
        session: session.clone(),
        target: None,
        message_key: "msg-selected-repo".into(),
        body,
    });
    vcx.run_until_parked();
    vcx.update(|w, cx| w.draw(cx).clear(cx));
    drive_card(&rt, vcx, &cache_key);

    let reqs = intercept.state.preview_reqs.lock();
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        reqs[0].source,
        Some(v1::render_design_preview_request::Source::WorkspacePath(
            "design/card.akdesign".into()
        ))
    );
    drop(reqs);

    session.update(vcx, |s, cx| {
        let mid = s.active_mission_id.clone();
        let snap = Arc::make_mut(&mut s.snapshot);
        Arc::make_mut(&mut snap.missions)
            .get_mut(&mid)
            .unwrap()
            .target_folders = vec!["relative/bad".into()];
        assert_eq!(workspace_root_for_target(s, None, cx), None);
    });
}

#[gpui::test]
fn tracked_folder_only_project_uses_first_tracked_folder(cx: &mut TestAppContext) {
    let (_rt, session, _store, _intercept) = boot(cx);
    let tracked = PathBuf::from("/workspace/repo-tracked");
    let root = session.update(cx, |s, cx| {
        let env_id = s.store.scope().environment_id.clone();
        let mid = s.active_mission_id.clone();
        cache_project_roots(&env_id, &[], cx);
        let snap = Arc::make_mut(&mut s.snapshot);
        let mission = Arc::make_mut(&mut snap.missions).get_mut(&mid).unwrap();
        mission.project_id = "proj-tracked".into();
        mission.target_folders.clear();
        let tf = |path: &str| v1::TrackedFolder {
            path: path.into(),
            ..Default::default()
        };
        let settings = v1::ProjectSettings {
            tracked_folders: vec![tf("/workspace/repo-tracked/"), tf("/workspace/repo-other")],
            ..Default::default()
        };
        Arc::make_mut(&mut snap.projects).insert(
            "proj-tracked".into(),
            v1::Project {
                r#ref: v1_ref("proj-tracked"),
                settings: Some(settings),
                ..Default::default()
            },
        );
        set_workspace_root_for_test(None, cx);
        workspace_root_for_target(s, None, cx)
    });
    assert_eq!(root.as_deref(), Some(tracked.as_path()));
    assert_eq!(
        normalize_design_rel_path_for_root(
            root.as_deref(),
            "/workspace/repo-tracked/design/home.akdesign"
        )
        .as_deref(),
        Some("design/home.akdesign")
    );
    assert_eq!(
        normalize_design_rel_path_for_root(
            root.as_deref(),
            "/workspace/repo-other/design/home.akdesign"
        ),
        None
    );

    session.update(cx, |s, cx| {
        let snap = Arc::make_mut(&mut s.snapshot);
        Arc::make_mut(&mut snap.projects)
            .get_mut("proj-tracked")
            .unwrap()
            .workspace_ref = v1_ref("configured-ws-id");
        assert_ne!(
            workspace_root_for_target(s, None, cx).as_deref(),
            Some(tracked.as_path())
        );
    });
}
