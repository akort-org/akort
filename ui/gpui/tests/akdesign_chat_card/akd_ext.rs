use std::path::PathBuf;

use akort_client::shadow::atlas::{ENV_LOCAL, PROJECT_ATLAS};
use akort_client::v1;
use akort_gpui::session::AgentTarget;
use akort_gpui::views::agent_chat::design_card::{
    AkDesignCardStatus, attachment_card_cache_key, attachment_inspector_source,
    cached_card_resolved_source, cached_card_status, clear_design_card_cache,
    is_akdesign_attachment, source_card_cache_key,
};
use akort_gpui::views::agent_chat::links::{
    extract_design_file_tokens, extract_design_file_tokens_for_root, extract_file_line_tokens,
    normalize_design_rel_path, normalize_design_rel_path_for_root,
};
use akort_gpui::views::agent_chat::rich_text::{RichBlock, parse_rich_blocks};
use akort_gpui::views::design_inspector::DesignInspectorUiState;
use akort_gpui::views::design_inspector::akdesign::AkDesignSource;
use gpui::{Modifiers, TestAppContext};

use super::harness::{AttachmentHost, ChatBodyHost, PNG_4X3, boot, drive_card, sha};

#[test]
fn akd_workspace_links_accept_relative_line_case_and_abs_and_reject_invalid() {
    let ws = PathBuf::from("/workspace/project");
    let text = concat!(
        "Check design/screens/hero.akd, design/screens/hero.akd:12, ",
        "design/screens/HERO.AKD, /workspace/project/design/panel.akd, ",
        "/workspace/project/design/modal.AKD:9 ",
        "(not /etc/outside.akd or /workspace/project2/sneaky.akd ",
        "or /workspace/project/../other/x.akd or .akd or dir/.akd or dir/.AKD)."
    );
    let rel_tokens: Vec<String> = extract_design_file_tokens(text)
        .into_iter()
        .map(|(_, tok)| tok)
        .collect();
    assert_eq!(
        rel_tokens,
        vec![
            "design/screens/hero.akd",
            "design/screens/hero.akd:12",
            "design/screens/HERO.AKD",
        ]
    );

    let root_tokens: Vec<String> = extract_design_file_tokens_for_root(text, Some(&ws))
        .into_iter()
        .map(|(_, tok)| tok)
        .collect();
    assert_eq!(
        root_tokens,
        vec![
            "design/screens/hero.akd",
            "design/screens/hero.akd:12",
            "design/screens/HERO.AKD",
            "/workspace/project/design/panel.akd",
            "/workspace/project/design/modal.AKD:9",
        ]
    );
    assert_eq!(
        normalize_design_rel_path("./design/screens/hero.akd:12").as_deref(),
        Some("design/screens/hero.akd")
    );
    assert_eq!(
        normalize_design_rel_path("design/screens/HERO.AKD").as_deref(),
        Some("design/screens/HERO.AKD")
    );
    assert_eq!(
        normalize_design_rel_path_for_root(Some(&ws), "/workspace/project/design/modal.AKD:9")
            .as_deref(),
        Some("design/modal.AKD")
    );
    for rejected in [
        "/etc/outside.akd",
        "/workspace/project2/sneaky.akd",
        "/workspace/project/../other/x.akd",
        "../escape.akd",
        ".akd",
        ".AKD",
        "dir/.akd",
        "dir/.AKD",
        ".akdesign",
        "dir/.akdesign",
        "dir/.AKDESIGN",
    ] {
        assert_eq!(
            normalize_design_rel_path_for_root(Some(&ws), rejected),
            None,
            "expected rejection for {rejected}"
        );
    }
}

#[test]
fn akd_attachments_accept_akd_extension_and_media_types() {
    for att in [
        v1::Attachment {
            name: "screens/hero.akd".into(),
            ..Default::default()
        },
        v1::Attachment {
            name: "HERO.AKD".into(),
            ..Default::default()
        },
        v1::Attachment {
            media_type: "application/vnd.akort.akd".into(),
            ..Default::default()
        },
        v1::Attachment {
            media_type: "APPLICATION/VND.AKORT.AKD".into(),
            ..Default::default()
        },
        v1::Attachment {
            media_type: "text/x-akd".into(),
            ..Default::default()
        },
        v1::Attachment {
            media_type: "TEXT/X-AKD".into(),
            ..Default::default()
        },
    ] {
        assert!(is_akdesign_attachment(&att), "expected match for {att:?}");
    }
    for att in [
        v1::Attachment {
            name: "notes.md".into(),
            media_type: "text/markdown".into(),
            ..Default::default()
        },
        v1::Attachment {
            name: "hero.akd.txt".into(),
            media_type: "text/plain".into(),
            ..Default::default()
        },
    ] {
        assert!(!is_akdesign_attachment(&att), "expected reject for {att:?}");
    }
}

#[gpui::test]
fn fenced_akd_block_parses_and_renders_inline_design_card(cx: &mut TestAppContext) {
    let (rt, session, _store, intercept) = boot(cx);
    let dsl = "// @title Compact Modal\nframe \"Compact Modal\" { width: 320 }";
    let body = format!("```akd\n{dsl}\n```");
    assert_eq!(
        parse_rich_blocks(&body),
        vec![RichBlock::AkDesignBlock {
            language: "akd".into(),
            source: dsl.into(),
        }]
    );
    intercept.push_preview(v1::RenderDesignPreviewResponse {
        title: "Compact Modal".into(),
        png_artifact_id: "akd-fence-png-1".into(),
        png_sha256: sha('e'),
        png_byte_len: PNG_4X3.len() as u32,
        width: 4,
        height: 3,
        check_passed: true,
        ..Default::default()
    });
    intercept.push_png(PNG_4X3);

    let expected_src = AkDesignSource::Inline {
        title: "Compact Modal".into(),
        source: dsl.into(),
        pill: ".akd",
    };
    let cache_key = session.read_with(cx, |s, _| source_card_cache_key(s, None, &expected_src));
    cx.update(clear_design_card_cache);
    let (_, vcx) = cx.add_window_view(|_, _| ChatBodyHost {
        session: session.clone(),
        target: None,
        message_key: "msg-akd-fence".into(),
        body,
    });
    vcx.run_until_parked();
    vcx.update(|w, cx| w.draw(cx).clear(cx));
    drive_card(&rt, vcx, &cache_key);

    let reqs = intercept.state.preview_reqs.lock();
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        reqs[0].source,
        Some(v1::render_design_preview_request::Source::InlineSource(
            dsl.into()
        ))
    );
    drop(reqs);

    vcx.read(|app| match cached_card_status(&cache_key, app) {
        Some(AkDesignCardStatus::Ready {
            response, image, ..
        }) => {
            assert_eq!(response.title, "Compact Modal");
            assert!(image.is_some());
        }
        other => panic!("expected Ready, got {other:?}"),
    });
    vcx.update(|w, cx| w.draw(cx).clear(cx));
    assert!(
        vcx.debug_bounds("akd-pill-fence-msg-akd-fence-0-.akd")
            .is_some()
    );
    assert!(
        vcx.debug_bounds("akd-pill-fence-msg-akd-fence-0-.akdesign")
            .is_none()
    );
    let open_btn = vcx
        .debug_bounds("akd-open-fence-msg-akd-fence-0")
        .expect("open button bounds");
    intercept.push_preview(v1::RenderDesignPreviewResponse {
        title: "Compact Modal".into(),
        unavailable_reason: "stub".into(),
        ..Default::default()
    });
    vcx.simulate_click(open_btn.center(), Modifiers::none());
    vcx.run_until_parked();
    vcx.read(|app| {
        let src = app
            .try_global::<DesignInspectorUiState>()
            .and_then(|ui| ui.akdesign_source())
            .expect("inspector source opened");
        assert_eq!(src, &expected_src);
        assert_eq!(src.pill_label(), ".akd");
    });
}

#[gpui::test]
fn workspace_akd_link_dispatches_card_from_plain_text(cx: &mut TestAppContext) {
    let (rt, session, _store, intercept) = boot(cx);
    intercept.push_preview(v1::RenderDesignPreviewResponse {
        title: "Hero AKD".into(),
        png_artifact_id: "akd-link-png-1".into(),
        png_sha256: sha('b'),
        png_byte_len: PNG_4X3.len() as u32,
        width: 4,
        height: 3,
        check_passed: true,
        ..Default::default()
    });
    intercept.push_png(PNG_4X3);

    let expected_src = AkDesignSource::WorkspaceFile {
        project_id: PROJECT_ATLAS.into(),
        rel_path: "design/screens/hero.akd".into(),
    };
    let cache_key = session.read_with(cx, |s, _| source_card_cache_key(s, None, &expected_src));
    cx.update(clear_design_card_cache);
    let (_, vcx) = cx.add_window_view(|_, _| ChatBodyHost {
        session: session.clone(),
        target: None,
        message_key: "msg-akd-link".into(),
        body: "See design/screens/hero.akd:12".into(),
    });
    vcx.run_until_parked();
    vcx.update(|w, cx| w.draw(cx).clear(cx));
    drive_card(&rt, vcx, &cache_key);

    let reqs = intercept.state.preview_reqs.lock();
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        reqs[0].source,
        Some(v1::render_design_preview_request::Source::WorkspacePath(
            "design/screens/hero.akd".into()
        ))
    );
    drop(reqs);

    vcx.read(|app| match cached_card_status(&cache_key, app) {
        Some(AkDesignCardStatus::Ready {
            response, image, ..
        }) => {
            assert_eq!(response.title, "Hero AKD");
            assert!(image.is_some());
        }
        other => panic!("expected Ready, got {other:?}"),
    });
    vcx.update(|w, cx| w.draw(cx).clear(cx));
    assert!(vcx.debug_bounds("akd-open-link-msg-akd-link-0-0").is_some());
}

#[gpui::test]
fn akd_attachment_fetches_artifact_and_dispatches_inline_card(cx: &mut TestAppContext) {
    let (rt, session, _store, intercept) = boot(cx);
    let uploaded_dsl = "artboard \"Uploaded AKD\" 400x300 { rect {} }";
    let att_sha = sha('c');
    let png_sha = sha('d');
    intercept.push_artifact_bytes(uploaded_dsl.as_bytes());
    intercept.push_preview(v1::RenderDesignPreviewResponse {
        title: "Uploaded AKD".into(),
        png_artifact_id: "akd-att-png-ext".into(),
        png_sha256: png_sha.clone(),
        png_byte_len: PNG_4X3.len() as u32,
        width: 4,
        height: 3,
        check_passed: true,
        ..Default::default()
    });
    intercept.push_png(PNG_4X3);

    let active_mission = session.read_with(cx, |s, _| s.active_mission_id.clone());
    let target = AgentTarget {
        mission_id: active_mission,
        agent_id: "agent-upload-akd".into(),
        thread_id: "thread-upload-akd".into(),
    };
    let attachment = v1::Attachment {
        id: "att-akd-1".into(),
        name: "uploaded-hero.akd".into(),
        media_type: "application/vnd.akort.akd".into(),
        byte_size: uploaded_dsl.len() as u64,
        sha256: att_sha.clone(),
        artifact: Some(v1::Ref {
            kind: "artifacts".into(),
            id: "art-uploaded-akd-ext".into(),
            revision: 1,
            environment_id: ENV_LOCAL.into(),
        }),
        ..Default::default()
    };
    let item = v1::TranscriptItem {
        thread_id: target.thread_id.clone(),
        turn_id: "turn-akd-1".into(),
        attachments: vec![attachment.clone()],
        ..Default::default()
    };
    let cache_key = session.read_with(cx, |s, _| {
        attachment_card_cache_key(s, &target, &attachment)
    });
    cx.update(clear_design_card_cache);
    let (_, vcx) = cx.add_window_view(|_, _| AttachmentHost {
        session: session.clone(),
        target: target.clone(),
        item,
        item_key: "tr-att-akd-1".into(),
    });
    vcx.run_until_parked();
    vcx.update(|w, cx| w.draw(cx).clear(cx));
    drive_card(&rt, vcx, &cache_key);

    assert_eq!(
        *intercept.state.call_log.lock(),
        vec!["fetch_artifact", "render_design_preview", "fetch_artifact"]
    );
    let art_reqs = intercept.state.artifact_reqs.lock();
    assert_eq!(art_reqs.len(), 2);
    assert_eq!(art_reqs[0].artifact_id, "art-uploaded-akd-ext");
    assert_eq!(art_reqs[0].expected_sha256, att_sha);
    assert_eq!(art_reqs[1].artifact_id, "akd-att-png-ext");
    assert_eq!(art_reqs[1].expected_sha256, png_sha);
    drop(art_reqs);

    let prev_reqs = intercept.state.preview_reqs.lock();
    assert_eq!(prev_reqs.len(), 1);
    assert_eq!(
        prev_reqs[0].source,
        Some(v1::render_design_preview_request::Source::InlineSource(
            uploaded_dsl.into()
        ))
    );
    drop(prev_reqs);

    let expected_inspector_src = AkDesignSource::Inline {
        title: "uploaded-hero.akd".into(),
        source: uploaded_dsl.into(),
        pill: ".akd",
    };
    vcx.read(|app| {
        match cached_card_status(&cache_key, app) {
            Some(AkDesignCardStatus::Ready {
                response, image, ..
            }) => {
                assert_eq!(response.title, "Uploaded AKD");
                assert!(image.is_some());
            }
            other => panic!("expected Ready, got {other:?}"),
        }
        assert_eq!(
            cached_card_resolved_source(&cache_key, app).as_deref(),
            Some(uploaded_dsl)
        );
        let inspector_src = attachment_inspector_source(&cache_key, &attachment, app)
            .expect("inspector source available");
        assert_eq!(inspector_src.pill_label(), ".akd");
        assert_eq!(inspector_src, expected_inspector_src);
    });
    vcx.update(|w, cx| w.draw(cx).clear(cx));
    assert!(
        vcx.debug_bounds("akd-pill-att-tr-att-akd-1-att-akd-1-.akd")
            .is_some()
    );
    assert!(
        vcx.debug_bounds("akd-pill-att-tr-att-akd-1-att-akd-1-.akdesign")
            .is_none()
    );
    let open_btn = vcx
        .debug_bounds("akd-open-att-tr-att-akd-1-att-akd-1")
        .expect("attachment open button bounds");
    intercept.push_preview(v1::RenderDesignPreviewResponse {
        title: "Uploaded AKD".into(),
        unavailable_reason: "stub".into(),
        ..Default::default()
    });
    vcx.simulate_click(open_btn.center(), Modifiers::none());
    vcx.run_until_parked();
    vcx.read(|app| {
        let src = app
            .try_global::<DesignInspectorUiState>()
            .and_then(|ui| ui.akdesign_source())
            .expect("inspector source opened");
        assert_eq!(src, &expected_inspector_src);
        assert_eq!(src.pill_label(), ".akd");
    });
}

#[gpui::test]
fn bare_design_ext_line_links_are_rejected_in_extraction_and_rendered_chat(
    cx: &mut TestAppContext,
) {
    let ws = PathBuf::from("/workspace/project");
    let bare = ".akd:12 dir/.akd:12 .akdesign:12 dir/.akdesign:12 .AKD:12 dir/.AKDESIGN:12";
    assert!(extract_file_line_tokens(bare).is_empty());
    assert!(extract_design_file_tokens_for_root(bare, Some(&ws)).is_empty());
    let mixed = "See src/lib.rs:4, .akd:12, dir/.akd:12, .akdesign:12, dir/.akdesign:12, and design/hero.akd:12.";
    let generic: Vec<String> = extract_file_line_tokens(mixed)
        .into_iter()
        .map(|(_, tok)| tok)
        .collect();
    assert_eq!(generic, vec!["src/lib.rs:4", "design/hero.akd:12"]);

    let (_rt, session, _store, intercept) = boot(cx);
    cx.update(clear_design_card_cache);
    let (_, vcx) = cx.add_window_view(|_, _| ChatBodyHost {
        session: session.clone(),
        target: None,
        message_key: "msg-bare-design-ext".into(),
        body: "See .akd:12, dir/.akd:12, .akdesign:12, and dir/.akdesign:12.".into(),
    });
    vcx.run_until_parked();
    vcx.update(|w, cx| w.draw(cx).clear(cx));
    assert!(intercept.state.preview_reqs.lock().is_empty());
    assert!(
        vcx.debug_bounds("akd-open-link-msg-bare-design-ext-0-0")
            .is_none()
    );
}
