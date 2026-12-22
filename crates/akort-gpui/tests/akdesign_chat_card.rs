use std::path::PathBuf;
use std::sync::Arc;

use akort_client::shadow::atlas::{ENV_LOCAL, PROJECT_ATLAS};
use akort_client::{ClientError, StoreSnapshot, v1};
use akort_gpui::session::{AgentTarget, PanelTab};
use akort_gpui::views::agent_chat::design_card::{
    AkDesignCardCache, AkDesignCardStatus, AkDesignCardViewMode, MAX_AKDESIGN_ATTACHMENT_BYTES,
    MAX_CACHED_DESIGN_CARD_DECODED_BYTES, MAX_CONCURRENT_DESIGN_CARD_LOADS,
    attachment_card_cache_key, attachment_inspector_source, cached_card_resolved_source,
    cached_card_status, card_view_mode, clear_design_card_cache, infer_inline_design_title,
    is_akdesign_attachment, refresh_design_card, source_card_cache_key, toggle_card_view_mode,
};
use akort_gpui::views::agent_chat::links::{
    extract_design_file_tokens, extract_design_file_tokens_for_root, normalize_design_rel_path,
    normalize_design_rel_path_for_root, set_workspace_root_for_test,
};
use akort_gpui::views::agent_chat::rich_text::{RichBlock, parse_rich_blocks};
use akort_gpui::views::design_inspector::DesignInspectorUiState;
use akort_gpui::views::design_inspector::akdesign::{AkDesignScopeKey, AkDesignSource};
use akort_gpui::views::details::open_design_inspector_akdesign;
use gpui::TestAppContext;

#[path = "akdesign_chat_card/akd_ext.rs"]
mod akd_ext;
#[path = "akdesign_chat_card/docs.rs"]
mod docs;
#[path = "akdesign_chat_card/harness.rs"]
mod harness;
#[path = "akdesign_chat_card/workspace_roots.rs"]
mod workspace_roots;
use harness::{AttachmentHost, ChatBodyHost, PNG_4X3, boot, drive_card, sha};

#[test]
fn parses_akdesign_and_akd_fences_titles_and_design_links() {
    let md = "Intro\n```akdesign\nframe \"Hero Card\" { width: 320 }\n```\n```akd\n// @title Quick Modal\nrect {}\n```\n```rust\nfn main() {}\n```";
    let blocks = parse_rich_blocks(md);
    assert_eq!(blocks.len(), 4);
    assert_eq!(
        blocks[1],
        RichBlock::AkDesignBlock {
            language: "akdesign".into(),
            source: "frame \"Hero Card\" { width: 320 }".into(),
        }
    );
    assert_eq!(
        blocks[2],
        RichBlock::AkDesignBlock {
            language: "akd".into(),
            source: "// @title Quick Modal\nrect {}".into(),
        }
    );
    assert_eq!(
        infer_inline_design_title("frame \"Hero Card\" { width: 320 }"),
        "Hero Card"
    );
    assert_eq!(
        infer_inline_design_title("// @title Quick Modal\nrect {}"),
        "Quick Modal"
    );
    assert_eq!(infer_inline_design_title("rect {}"), "Inline design");

    let links = extract_design_file_tokens(
        "See design/screens/dashboard.akdesign and `ui/nav.akdesign` (not https://x.test/a.akdesign or ../escape.akdesign or /etc/x.akdesign).",
    );
    let paths: Vec<String> = links.into_iter().map(|(_, p)| p).collect();
    assert_eq!(
        paths,
        vec![
            "design/screens/dashboard.akdesign".to_owned(),
            "ui/nav.akdesign".to_owned()
        ]
    );

    assert!(is_akdesign_attachment(&v1::Attachment {
        name: "screens/login.akdesign".into(),
        ..Default::default()
    }));
    assert!(is_akdesign_attachment(&v1::Attachment {
        media_type: "application/vnd.akort.akdesign".into(),
        ..Default::default()
    }));
    assert!(!is_akdesign_attachment(&v1::Attachment {
        name: "notes.md".into(),
        media_type: "text/markdown".into(),
        ..Default::default()
    }));
}

#[test]
fn normalizes_design_file_tokens_and_strips_line_suffixes() {
    assert_eq!(
        normalize_design_rel_path("./design/./screen.akdesign:12").as_deref(),
        Some("design/screen.akdesign")
    );
    assert_eq!(
        normalize_design_rel_path("./screen.akdesign:12:4").as_deref(),
        Some("screen.akdesign")
    );
    assert_eq!(
        normalize_design_rel_path("design/a.akdesign#L5-L9").as_deref(),
        Some("design/a.akdesign")
    );
    assert_eq!(normalize_design_rel_path("../escape.akdesign:1"), None);
    assert_eq!(normalize_design_rel_path("design/../escape.akdesign"), None);
    assert_eq!(normalize_design_rel_path("/etc/screen.akdesign"), None);
    assert_eq!(normalize_design_rel_path("https://x.test/a.akdesign"), None);
    assert_eq!(normalize_design_rel_path(".akdesign"), None);
}

#[gpui::test]
fn fenced_akdesign_card_renders_preview_toggles_source_and_opens_inspector(
    cx: &mut TestAppContext,
) {
    let (rt, session, _store, intercept) = boot(cx);
    intercept.push_preview(v1::RenderDesignPreviewResponse {
        title: "Hero Card".into(),
        png_artifact_id: "akd-chat-png-1".into(),
        png_sha256: sha('a'),
        png_byte_len: PNG_4X3.len() as u32,
        width: 4,
        height: 3,
        check_passed: true,
        warning_count: 1,
        ..Default::default()
    });
    intercept.push_png(PNG_4X3);

    let dsl = "frame \"Hero Card\" { width: 320 }";
    let body = format!("```akdesign\n{dsl}\n```");
    let expected_src = AkDesignSource::Inline {
        title: "Hero Card".into(),
        source: dsl.into(),
        pill: ".akdesign",
    };
    let cache_key = session.read_with(cx, |s, _| source_card_cache_key(s, None, &expected_src));

    cx.update(clear_design_card_cache);
    let (_, vcx) = cx.add_window_view(|_, _| ChatBodyHost {
        session: session.clone(),
        target: None,
        message_key: "msg-1".into(),
        body,
    });
    vcx.run_until_parked();
    vcx.update(|w, cx| w.draw(cx).clear(cx));
    drive_card(&rt, vcx, &cache_key);

    assert_eq!(intercept.state.preview_reqs.lock().len(), 1);
    vcx.read(|app| {
        let status = cached_card_status(&cache_key, app).expect("card cached");
        match status {
            AkDesignCardStatus::Ready {
                response, image, ..
            } => {
                assert_eq!(response.title, "Hero Card");
                assert_eq!(response.warning_count, 1);
                assert!(image.is_some(), "expected decoded RenderImage");
            }
            other => panic!("expected Ready, got {other:?}"),
        }
        assert_eq!(
            card_view_mode("fence-msg-1-0", app),
            AkDesignCardViewMode::Preview
        );
    });

    vcx.update(|w, cx| {
        toggle_card_view_mode("fence-msg-1-0", cx);
        assert_eq!(
            card_view_mode("fence-msg-1-0", cx),
            AkDesignCardViewMode::Source
        );
        w.draw(cx).clear(cx);
        toggle_card_view_mode("fence-msg-1-0", cx);
        assert_eq!(
            card_view_mode("fence-msg-1-0", cx),
            AkDesignCardViewMode::Preview
        );
        w.draw(cx).clear(cx);
    });

    intercept.push_preview(v1::RenderDesignPreviewResponse {
        title: "Hero Card".into(),
        unavailable_reason: "stub".into(),
        ..Default::default()
    });
    vcx.update(|_, cx| {
        session.update(cx, |s, cx| {
            open_design_inspector_akdesign(s, expected_src.clone(), cx);
            assert_eq!(s.active_tab, PanelTab::Details);
            assert_eq!(
                cx.default_global::<DesignInspectorUiState>()
                    .akdesign_source(),
                Some(&expected_src)
            );
        });
    });
}

#[gpui::test]
fn workspace_akdesign_link_normalizes_path_and_renders_unavailable_cleanly(
    cx: &mut TestAppContext,
) {
    let (rt, session, _store, intercept) = boot(cx);
    intercept.push_preview(v1::RenderDesignPreviewResponse {
        title: "design/screens/dashboard.akdesign".into(),
        unavailable_reason: "akort-design binary not found on PATH".into(),
        ..Default::default()
    });

    let expected_src = AkDesignSource::WorkspaceFile {
        project_id: PROJECT_ATLAS.into(),
        rel_path: "design/screens/dashboard.akdesign".into(),
    };
    let cache_key = session.read_with(cx, |s, _| source_card_cache_key(s, None, &expected_src));

    cx.update(clear_design_card_cache);
    let (_, vcx) = cx.add_window_view(|_, _| ChatBodyHost {
        session: session.clone(),
        target: None,
        message_key: "msg-2".into(),
        body: "Updated layout in ./design/./screens/dashboard.akdesign:12".into(),
    });
    vcx.run_until_parked();
    vcx.update(|w, cx| w.draw(cx).clear(cx));
    drive_card(&rt, vcx, &cache_key);

    let reqs = intercept.state.preview_reqs.lock();
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        reqs[0].source,
        Some(v1::render_design_preview_request::Source::WorkspacePath(
            "design/screens/dashboard.akdesign".into()
        ))
    );
    drop(reqs);

    vcx.read(|app| match cached_card_status(&cache_key, app) {
        Some(AkDesignCardStatus::Unavailable { reason }) => {
            assert!(reason.contains("akort-design binary not found"));
        }
        other => panic!("expected Unavailable, got {other:?}"),
    });
    vcx.update(|w, cx| w.draw(cx).clear(cx));
}

#[gpui::test]
fn akdesign_attachment_fetches_artifact_renders_inline_and_opens_inspector(
    cx: &mut TestAppContext,
) {
    let (rt, session, _store, intercept) = boot(cx);
    let uploaded_dsl = "artboard \"Uploaded Hero\" 400x300 { rect {} }";
    let att_sha = sha('c');
    let png_sha = sha('d');
    intercept.push_artifact_bytes(uploaded_dsl.as_bytes());
    intercept.push_preview(v1::RenderDesignPreviewResponse {
        title: "Uploaded Hero".into(),
        png_artifact_id: "akd-att-png-1".into(),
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
        agent_id: "agent-upload".into(),
        thread_id: "thread-upload".into(),
    };
    let attachment = v1::Attachment {
        id: "att-1".into(),
        name: "uploaded-hero.akdesign".into(),
        media_type: "application/vnd.akort.akdesign".into(),
        byte_size: uploaded_dsl.len() as u64,
        sha256: att_sha.clone(),
        artifact: Some(v1::Ref {
            kind: "artifacts".into(),
            id: "art-uploaded-akd-1".into(),
            revision: 1,
            environment_id: ENV_LOCAL.into(),
        }),
        ..Default::default()
    };
    let item = v1::TranscriptItem {
        thread_id: target.thread_id.clone(),
        turn_id: "turn-1".into(),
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
        item: item.clone(),
        item_key: "tr-att-1".into(),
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
    assert_eq!(art_reqs[0].artifact_id, "art-uploaded-akd-1");
    assert_eq!(art_reqs[0].expected_sha256, att_sha);
    assert_eq!(art_reqs[1].artifact_id, "akd-att-png-1");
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
        title: "uploaded-hero.akdesign".into(),
        source: uploaded_dsl.into(),
        pill: ".akdesign",
    };
    vcx.read(|app| {
        match cached_card_status(&cache_key, app) {
            Some(AkDesignCardStatus::Ready {
                response, image, ..
            }) => {
                assert_eq!(response.title, "Uploaded Hero");
                assert!(image.is_some());
            }
            other => panic!("expected Ready, got {other:?}"),
        }
        assert_eq!(
            cached_card_resolved_source(&cache_key, app).as_deref(),
            Some(uploaded_dsl)
        );
        assert_eq!(
            attachment_inspector_source(&cache_key, &attachment, app),
            Some(expected_inspector_src.clone())
        );
    });

    vcx.update(|w, cx| {
        toggle_card_view_mode("att-tr-att-1-att-1", cx);
        w.draw(cx).clear(cx);
    });

    intercept.push_preview(v1::RenderDesignPreviewResponse {
        title: "Uploaded Hero".into(),
        unavailable_reason: "stub".into(),
        ..Default::default()
    });
    vcx.update(|_, cx| {
        let open_src = attachment_inspector_source(&cache_key, &attachment, cx)
            .expect("inspector source available");
        session.update(cx, |s, cx| {
            open_design_inspector_akdesign(s, open_src, cx);
            assert_eq!(
                cx.default_global::<DesignInspectorUiState>()
                    .akdesign_source(),
                Some(&expected_inspector_src)
            );
        });
    });
}

#[gpui::test]
fn akdesign_attachment_rejects_bad_ref_digest_size_and_non_utf8(cx: &mut TestAppContext) {
    let (rt, session, _store, intercept) = boot(cx);
    let active_mission = session.read_with(cx, |s, _| s.active_mission_id.clone());
    let target = AgentTarget {
        mission_id: active_mission,
        agent_id: "agent-bad".into(),
        thread_id: "thread-bad".into(),
    };
    let bad_missing_ref = v1::Attachment {
        id: "att-no-ref".into(),
        name: "missing.akdesign".into(),
        media_type: "application/vnd.akort.akdesign".into(),
        sha256: sha('a'),
        artifact: None,
        ..Default::default()
    };
    let bad_digest = v1::Attachment {
        id: "att-bad-sha".into(),
        name: "badsha.akdesign".into(),
        media_type: "application/vnd.akort.akdesign".into(),
        sha256: "not-a-sha".into(),
        artifact: Some(v1::Ref {
            id: "art-1".into(),
            environment_id: ENV_LOCAL.into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let bad_oversize = v1::Attachment {
        id: "att-big".into(),
        name: "big.akdesign".into(),
        media_type: "application/vnd.akort.akdesign".into(),
        byte_size: (MAX_AKDESIGN_ATTACHMENT_BYTES + 1) as u64,
        sha256: sha('b'),
        artifact: Some(v1::Ref {
            id: "art-2".into(),
            environment_id: ENV_LOCAL.into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let bad_utf8 = v1::Attachment {
        id: "att-utf8".into(),
        name: "binary.akdesign".into(),
        media_type: "application/vnd.akort.akdesign".into(),
        byte_size: 4,
        sha256: sha('c'),
        artifact: Some(v1::Ref {
            id: "art-3".into(),
            environment_id: ENV_LOCAL.into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let bad_mismatch = v1::Attachment {
        id: "att-mismatch".into(),
        name: "mismatch.akdesign".into(),
        media_type: "application/vnd.akort.akdesign".into(),
        byte_size: 16,
        sha256: sha('d'),
        artifact: Some(v1::Ref {
            id: "art-4".into(),
            environment_id: ENV_LOCAL.into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    intercept.push_artifact_bytes(&[0xff, 0xfe, 0x00, 0x80]);
    intercept.push_artifact_err(ClientError::InvalidArgument("digest mismatch".into()));

    let item = v1::TranscriptItem {
        thread_id: target.thread_id.clone(),
        attachments: vec![
            bad_missing_ref.clone(),
            bad_digest.clone(),
            bad_oversize.clone(),
            bad_utf8.clone(),
            bad_mismatch.clone(),
        ],
        ..Default::default()
    };
    let keys: Vec<String> = item
        .attachments
        .iter()
        .map(|att| session.read_with(cx, |s, _| attachment_card_cache_key(s, &target, att)))
        .collect();

    cx.update(clear_design_card_cache);
    let (_, vcx) = cx.add_window_view(|_, _| AttachmentHost {
        session: session.clone(),
        target: target.clone(),
        item: item.clone(),
        item_key: "tr-bad".into(),
    });
    vcx.run_until_parked();
    vcx.update(|w, cx| w.draw(cx).clear(cx));
    for key in &keys {
        drive_card(&rt, vcx, key);
    }

    assert!(
        intercept.state.preview_reqs.lock().is_empty(),
        "invalid attachments must never reach RenderDesignPreview"
    );
    vcx.read(|app| {
        for key in &keys {
            assert!(
                matches!(
                    cached_card_status(key, app),
                    Some(AkDesignCardStatus::Error { .. })
                ),
                "expected Error for {key}"
            );
            assert!(cached_card_resolved_source(key, app).is_none());
        }
    });
}

#[gpui::test]
fn chat_preview_scopes_to_transcript_agent_target_mission_and_project(cx: &mut TestAppContext) {
    let (rt, session, _store, intercept) = boot(cx);
    session.update(cx, |s, _| {
        let mut next: StoreSnapshot = (*s.snapshot).clone();
        let mut missions = (*next.missions).clone();
        missions.insert(
            "mission-beta".into(),
            v1::Mission {
                r#ref: Some(v1::Ref {
                    kind: "missions".into(),
                    id: "mission-beta".into(),
                    revision: 1,
                    environment_id: ENV_LOCAL.into(),
                }),
                project_id: "project-beta".into(),
                ..Default::default()
            },
        );
        next.missions = Arc::new(missions);
        s.snapshot = Arc::new(next);
    });

    let other_target = AgentTarget {
        mission_id: "mission-beta".into(),
        agent_id: "agent-beta".into(),
        thread_id: "thread-beta".into(),
    };
    intercept.push_preview(v1::RenderDesignPreviewResponse {
        title: "screens/beta.akdesign".into(),
        unavailable_reason: "stub".into(),
        ..Default::default()
    });
    intercept.push_preview(v1::RenderDesignPreviewResponse {
        title: "Beta Card".into(),
        unavailable_reason: "stub".into(),
        ..Default::default()
    });

    let link_src = AkDesignSource::WorkspaceFile {
        project_id: "project-beta".into(),
        rel_path: "screens/beta.akdesign".into(),
    };
    let inline_src = AkDesignSource::Inline {
        title: "Beta Card".into(),
        source: "frame \"Beta Card\" {}".into(),
        pill: ".akdesign",
    };
    let link_key = session.read_with(cx, |s, _| {
        source_card_cache_key(s, Some(&other_target), &link_src)
    });
    let inline_key = session.read_with(cx, |s, _| {
        source_card_cache_key(s, Some(&other_target), &inline_src)
    });

    cx.update(clear_design_card_cache);
    let (_, vcx) = cx.add_window_view(|_, _| ChatBodyHost {
        session: session.clone(),
        target: Some(other_target.clone()),
        message_key: "msg-beta".into(),
        body: "See screens/beta.akdesign\n```akdesign\nframe \"Beta Card\" {}\n```".into(),
    });
    vcx.run_until_parked();
    vcx.update(|w, cx| w.draw(cx).clear(cx));
    drive_card(&rt, vcx, &link_key);
    drive_card(&rt, vcx, &inline_key);

    let reqs = intercept.state.preview_reqs.lock();
    assert_eq!(reqs.len(), 2);
    for req in reqs.iter() {
        assert_eq!(req.project_id, "project-beta");
        let t = req.target.as_ref().expect("target present");
        assert_eq!(t.mission_id.as_deref(), Some("mission-beta"));
        assert_eq!(t.project_id.as_deref(), Some("project-beta"));
        assert_ne!(req.project_id, PROJECT_ATLAS);
    }
}

#[gpui::test]
fn design_card_cache_enforces_concurrency_cap_byte_lru_and_scope_keys(cx: &mut TestAppContext) {
    let src = AkDesignSource::Inline {
        title: "Card".into(),
        source: "rect {}".into(),
        pill: ".akdesign",
    };
    assert_ne!(
        src.cache_key("env-a", "m-1", "p-1"),
        src.cache_key("env-b", "m-1", "p-1")
    );
    assert_ne!(
        src.cache_key("env-a", "m-1", "p-1"),
        src.cache_key("env-a", "m-2", "p-1")
    );
    assert_ne!(
        src.cache_key("env-a", "m-1", "p-1"),
        src.cache_key("env-a", "m-1", "p-2")
    );

    // Byte-cap LRU eviction: 3 x 16 MiB > 32 MiB cap evicts oldest entry.
    cx.update(|app| {
        clear_design_card_cache(app);
        let cache = app.default_global::<AkDesignCardCache>();
        let half = MAX_CACHED_DESIGN_CARD_DECODED_BYTES / 2;
        for name in ["k1", "k2", "k3"] {
            cache.insert_cached_for_bytes(
                name.into(),
                AkDesignCardStatus::Ready {
                    response: Box::default(),
                    image: None,
                    image_error: None,
                },
                half,
                None,
            );
        }
        assert!(cache.cached_decoded_bytes() <= MAX_CACHED_DESIGN_CARD_DECODED_BYTES);
        assert!(cached_card_status("k1", app).is_none());
        assert!(cached_card_status("k2", app).is_some());
        assert!(cached_card_status("k3", app).is_some());
    });

    // Concurrency cap: 6 inline blocks spawn at most MAX_CONCURRENT_DESIGN_CARD_LOADS (4) at once.
    let (rt, session, _store, intercept) = boot(cx);
    let mut senders = Vec::new();
    for _ in 0..6 {
        senders.push(intercept.push_deferred_preview());
    }
    let body = (0..6)
        .map(|i| format!("```akdesign\nframe \"Card {i}\" {{}}\n```"))
        .collect::<Vec<_>>()
        .join("\n");
    cx.update(clear_design_card_cache);
    let (_, vcx) = cx.add_window_view(|_, _| ChatBodyHost {
        session: session.clone(),
        target: None,
        message_key: "msg-cap".into(),
        body,
    });
    vcx.run_until_parked();
    vcx.update(|w, cx| w.draw(cx).clear(cx));

    assert_eq!(
        intercept.state.preview_reqs.lock().len(),
        MAX_CONCURRENT_DESIGN_CARD_LOADS
    );
    vcx.read(|app| {
        assert_eq!(
            app.try_global::<AkDesignCardCache>()
                .unwrap()
                .in_flight_count(),
            MAX_CONCURRENT_DESIGN_CARD_LOADS
        );
    });

    // Release all deferred responses and redraw so the queued 2 cards finish too.
    for (idx, tx) in senders.into_iter().enumerate() {
        let _ = tx.send(Ok(v1::RenderDesignPreviewResponse {
            title: format!("Card {idx}"),
            unavailable_reason: "stub".into(),
            ..Default::default()
        }));
    }
    for _ in 0..200 {
        rt.block_on(async { tokio::task::yield_now().await });
        vcx.run_until_parked();
        vcx.update(|w, cx| w.draw(cx).clear(cx));
        if intercept.state.preview_reqs.lock().len() == 6
            && vcx.read(|app| {
                app.try_global::<AkDesignCardCache>()
                    .unwrap()
                    .in_flight_count()
                    == 0
            })
        {
            break;
        }
    }
    assert_eq!(intercept.state.preview_reqs.lock().len(), 6);
    vcx.read(|app| {
        assert_eq!(
            app.try_global::<AkDesignCardCache>()
                .unwrap()
                .in_flight_count(),
            0
        );
    });
}

#[gpui::test]
fn refresh_design_card_invalidates_ready_workspace_card_and_reissues_preview(
    cx: &mut TestAppContext,
) {
    let (rt, session, _store, intercept) = boot(cx);
    for rev in 1..=2 {
        intercept.push_preview(v1::RenderDesignPreviewResponse {
            title: format!("Dashboard rev {rev}"),
            png_artifact_id: format!("akd-dash-{rev}"),
            png_sha256: sha('a'),
            png_byte_len: PNG_4X3.len() as u32,
            width: 4,
            height: 3,
            check_passed: true,
            ..Default::default()
        });
        intercept.push_png(PNG_4X3);
    }

    let source = AkDesignSource::WorkspaceFile {
        project_id: PROJECT_ATLAS.into(),
        rel_path: "design/dashboard.akdesign".into(),
    };
    let (target, scope, cache_key) = session.read_with(cx, |s, _| {
        let (target, pid) = s.build_preview_target_for_agent(None);
        let scope = AkDesignScopeKey::from_target(&target, &pid);
        let key = source_card_cache_key(s, None, &source);
        (target, scope, key)
    });

    cx.update(clear_design_card_cache);
    let (_, vcx) = cx.add_window_view(|_, _| ChatBodyHost {
        session: session.clone(),
        target: None,
        message_key: "msg-refresh".into(),
        body: "See design/dashboard.akdesign".into(),
    });
    vcx.run_until_parked();
    vcx.update(|w, cx| w.draw(cx).clear(cx));
    drive_card(&rt, vcx, &cache_key);
    vcx.update(|w, cx| w.draw(cx).clear(cx));

    assert_eq!(intercept.state.preview_reqs.lock().len(), 1);
    assert!(
        vcx.debug_bounds("akd-refresh-link-msg-refresh-0-0")
            .is_some()
    );
    vcx.read(|app| match cached_card_status(&cache_key, app) {
        Some(AkDesignCardStatus::Ready { response, .. }) => {
            assert_eq!(response.title, "Dashboard rev 1");
        }
        other => panic!("expected Ready rev 1, got {other:?}"),
    });

    session.update(vcx, |s, cx| {
        refresh_design_card(s, source.clone(), &scope, target.clone(), cx);
        assert!(matches!(
            cached_card_status(&cache_key, cx),
            Some(AkDesignCardStatus::Loading { .. })
        ));
    });
    drive_card(&rt, vcx, &cache_key);

    assert_eq!(intercept.state.preview_reqs.lock().len(), 2);
    vcx.read(|app| match cached_card_status(&cache_key, app) {
        Some(AkDesignCardStatus::Ready { response, .. }) => {
            assert_eq!(response.title, "Dashboard rev 2");
        }
        other => panic!("expected Ready rev 2, got {other:?}"),
    });
}

#[gpui::test]
fn absolute_in_workspace_akdesign_path_is_discovered_while_outside_path_is_rejected(
    cx: &mut TestAppContext,
) {
    let (rt, session, _store, intercept) = boot(cx);
    let ws = PathBuf::from("/workspace/project");
    let tokens = extract_design_file_tokens_for_root(
        "Check /workspace/project/design/hero.akdesign and /etc/outside.akdesign",
        Some(&ws),
    );
    assert_eq!(tokens.len(), 1);
    assert_eq!(
        normalize_design_rel_path_for_root(Some(&ws), &tokens[0].1).as_deref(),
        Some("design/hero.akdesign")
    );
    assert_eq!(
        normalize_design_rel_path_for_root(Some(&ws), "/etc/outside.akdesign"),
        None
    );

    intercept.push_preview(v1::RenderDesignPreviewResponse {
        title: "Hero Absolute".into(),
        png_artifact_id: "akd-abs-1".into(),
        png_sha256: sha('e'),
        png_byte_len: PNG_4X3.len() as u32,
        width: 4,
        height: 3,
        check_passed: true,
        ..Default::default()
    });
    intercept.push_png(PNG_4X3);

    let expected_src = AkDesignSource::WorkspaceFile {
        project_id: PROJECT_ATLAS.into(),
        rel_path: "design/hero.akdesign".into(),
    };
    let cache_key = session.read_with(cx, |s, _| source_card_cache_key(s, None, &expected_src));

    cx.update(|app| {
        clear_design_card_cache(app);
        set_workspace_root_for_test(Some(ws.clone()), app);
    });

    // Single-line message without markdown syntax must still discover the in-workspace absolute path.
    let (_, vcx) = cx.add_window_view(|_, _| ChatBodyHost {
        session: session.clone(),
        target: None,
        message_key: "msg-abs".into(),
        body: "See /workspace/project/design/hero.akdesign and /etc/outside.akdesign".into(),
    });
    vcx.run_until_parked();
    vcx.update(|w, cx| w.draw(cx).clear(cx));
    drive_card(&rt, vcx, &cache_key);

    let reqs = intercept.state.preview_reqs.lock();
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        reqs[0].source,
        Some(v1::render_design_preview_request::Source::WorkspacePath(
            "design/hero.akdesign".into()
        ))
    );
    drop(reqs);

    vcx.update(|_, app| set_workspace_root_for_test(None, app));
}

#[gpui::test]
fn absolute_link_uses_transcript_target_workspace_root_not_foreground(cx: &mut TestAppContext) {
    let (rt, session, _store, intercept) = boot(cx);
    let fg_ws = PathBuf::from("/workspace/foreground-only");
    let store_only_ws = PathBuf::from("/workspace/store-only-atlas");

    // Put a different foreground mission in `session.snapshot` and remove the store's real
    // bootstrapped mission from `session.snapshot` so the detached transcript mission exists
    // ONLY in `session.store.snapshot()`.
    let detached_mission_id = session.update(cx, |s, cx| {
        let store_mission_id = s.active_mission_id.clone();
        let env_id = s.store.scope().environment_id.clone();
        let snap = Arc::make_mut(&mut s.snapshot);
        Arc::make_mut(&mut snap.missions).remove(&store_mission_id);
        Arc::make_mut(&mut snap.missions).insert(
            "mission-fg".into(),
            v1::Mission {
                r#ref: Some(v1::Ref {
                    id: "mission-fg".into(),
                    ..Default::default()
                }),
                project_id: "proj-fg".into(),
                ..Default::default()
            },
        );
        s.active_mission_id = "mission-fg".into();
        akort_gpui::views::agent_chat::links::cache_project_roots(
            &env_id,
            &[
                v1::Project {
                    r#ref: Some(v1::Ref {
                        id: "proj-fg".into(),
                        ..Default::default()
                    }),
                    workspace_ref: Some(v1::Ref {
                        id: fg_ws.to_string_lossy().into_owned(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                v1::Project {
                    r#ref: Some(v1::Ref {
                        id: PROJECT_ATLAS.into(),
                        ..Default::default()
                    }),
                    workspace_ref: Some(v1::Ref {
                        id: store_only_ws.to_string_lossy().into_owned(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ],
            cx,
        );
        set_workspace_root_for_test(None, cx);
        clear_design_card_cache(cx);
        store_mission_id
    });

    let detached_target = AgentTarget {
        agent_id: "agent-detached".into(),
        mission_id: detached_mission_id.clone(),
        thread_id: "thread-detached".into(),
    };

    intercept.push_preview(v1::RenderDesignPreviewResponse {
        title: "Store-Only Detached Screen".into(),
        png_artifact_id: "akd-detached-abs".into(),
        png_sha256: sha('f'),
        png_byte_len: PNG_4X3.len() as u32,
        width: 4,
        height: 3,
        check_passed: true,
        ..Default::default()
    });
    intercept.push_png(PNG_4X3);

    let expected_src = AkDesignSource::WorkspaceFile {
        project_id: PROJECT_ATLAS.into(),
        rel_path: "design/detached.akdesign".into(),
    };
    let cache_key = session.read_with(cx, |s, _| {
        source_card_cache_key(s, Some(&detached_target), &expected_src)
    });

    let (_, vcx) = cx.add_window_view(|_, _| ChatBodyHost {
        session: session.clone(),
        target: Some(detached_target.clone()),
        message_key: "msg-detached-abs".into(),
        body: "See /workspace/store-only-atlas/design/detached.akdesign".into(),
    });
    vcx.run_until_parked();
    vcx.update(|w, cx| w.draw(cx).clear(cx));
    drive_card(&rt, vcx, &cache_key);

    let reqs = intercept.state.preview_reqs.lock();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].project_id, PROJECT_ATLAS);
    assert_eq!(
        reqs[0].source,
        Some(v1::render_design_preview_request::Source::WorkspacePath(
            "design/detached.akdesign".into()
        ))
    );
}
