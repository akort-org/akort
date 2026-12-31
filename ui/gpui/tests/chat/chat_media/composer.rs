use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use akort_client::ClientError;
use akort_client::shadow::atlas::{
    AGENT_COORDINATOR, AGENT_MAP_VIEW, MISSION_LIVE, THREAD_COORDINATOR,
};
use akort_gpui::session::{AgentPresentation, AgentTarget};
use akort_gpui::v1 as wire_v1;
use akort_gpui::views::agent_chat::{
    self, IncomingAttachment, StagedComposerAttachment, prune_unmounted_composers,
    stage_in_background, stage_pasted_image, staged_attachments,
};
use akort_gpui::views::coordinator::resolve_composer_target;
use akort_ui_kit::images::{decode, sanitize};
use akort_ui_session::composer::attachments::{RefusalReason, StagedKind};
use akort_ui_session::test_support::shadow_session;
use gpui::{ClipboardEntry, ClipboardItem, ExternalPaths, Image, ImageFormat, TestAppContext};

use super::host::{SendOutcome, UploadOutcome, drain_async, intercepted_session};
use super::{PNG_4X3, SAFE_SVG, TempDir, mk_png, mk_vp8x};

const MAX_STAGED_ATTACHMENTS: usize = 8;

#[gpui::test]
fn composer_paste_stages_valid_media_and_rejects_unsafe_or_oversized(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let png_image = Image::from_bytes(ImageFormat::Png, PNG_4X3.to_vec());
        let staged = stage_pasted_image("thread-paste", &png_image, cx).expect("valid png staged");
        let png = StagedKind::Image {
            format: decode::SupportedImageFormat::Png,
            width: 4,
            height: 3,
        };
        assert_eq!(staged.kind, png);
        assert_eq!(staged.byte_size, PNG_4X3.len());
        let list = staged_attachments("thread-paste", cx);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, staged.id);

        let svg_image = Image::from_bytes(ImageFormat::Svg, SAFE_SVG.to_vec());
        let clipboard_svg = ClipboardItem::new_image(&svg_image);
        assert!(matches!(
            IncomingAttachment::from_clipboard(clipboard_svg).as_slice(),
            [IncomingAttachment::Image(_)]
        ));
        stage_pasted_image("thread-paste", &svg_image, cx).expect("svg staged");
        let list = staged_attachments("thread-paste", cx);
        assert_eq!(list.len(), 2);
        let svg = StagedKind::Image {
            format: decode::SupportedImageFormat::Svg,
            width: 32,
            height: 24,
        };
        assert_eq!(list[1].kind, svg);

        let plain = ClipboardItem::new_string("just text".to_owned());
        assert!(IncomingAttachment::from_clipboard(plain).is_empty());
        assert_eq!(staged_attachments("thread-paste", cx).len(), 2);
        agent_chat::clear_staged_attachments("thread-paste", cx);

        let unsafe_svg = Image::from_bytes(
            ImageFormat::Svg,
            br#"<svg><script>alert(1)</script></svg>"#.to_vec(),
        );
        let mut refused = |image: &Image| {
            let refusal = stage_pasted_image("thread-reject", image, cx).expect_err("refused");
            match refusal.reason {
                RefusalReason::Image(error) => error,
                other => panic!("{}: {other}", refusal.name),
            }
        };
        assert_eq!(
            refused(&unsafe_svg),
            decode::DecodeError::SanitizeDenied(sanitize::SanitizeViolation::ScriptElement)
        );

        let pixel_bomb = Image::from_bytes(ImageFormat::Png, mk_png(6000, 6000));
        assert!(matches!(
            refused(&pixel_bomb),
            decode::DecodeError::PixelCapExceeded { .. }
        ));

        let animated = Image::from_bytes(ImageFormat::Webp, mk_vp8x(4, 4, true));
        assert!(matches!(
            refused(&animated),
            decode::DecodeError::AnimatedMediaDisallowed(_)
        ));

        let oversized = Image::from_bytes(ImageFormat::Png, vec![0u8; decode::MAX_IMAGE_BYTES + 1]);
        assert!(matches!(
            refused(&oversized),
            decode::DecodeError::ByteCapExceeded { .. }
        ));
        assert!(staged_attachments("thread-reject", cx).is_empty());

        let valid_png = Image::from_bytes(ImageFormat::Png, PNG_4X3.to_vec());
        for _ in 0..MAX_STAGED_ATTACHMENTS {
            stage_pasted_image("thread-limit", &valid_png, cx).expect("within staged limit");
        }
        assert_eq!(
            staged_attachments("thread-limit", cx).len(),
            MAX_STAGED_ATTACHMENTS
        );
        let over_limit = stage_pasted_image("thread-limit", &valid_png, cx).expect_err("limit");
        assert_eq!(over_limit.reason, RefusalReason::LimitReached);
        assert_eq!(over_limit.name, "pasted-image.png");
        agent_chat::clear_staged_attachments("thread-limit", cx);
    });
}

#[gpui::test]
fn composer_drop_reads_bounded_files_and_rejects_unsafe_or_oversized(cx: &mut TestAppContext) {
    let temp = TempDir::new("drop");
    let ok_png = temp.path().join("ok.png");
    let ok_svg = temp.path().join("ok.svg");
    let bad_svg = temp.path().join("bad.svg");
    let oversized_png = temp.path().join("huge.png");
    std::fs::write(&ok_png, PNG_4X3).expect("write png");
    std::fs::write(&ok_svg, SAFE_SVG).expect("write svg");
    std::fs::write(&bad_svg, br#"<svg><script>x()</script></svg>"#).expect("write bad svg");
    let huge = File::create(&oversized_png).expect("create huge");
    huge.set_len((decode::MAX_IMAGE_BYTES + 1) as u64)
        .expect("sparse huge");

    let (_rt, session, _intercept, _store) = intercepted_session(cx);
    let target = AgentTarget {
        mission_id: MISSION_LIVE.to_owned(),
        agent_id: AGENT_COORDINATOR.to_owned(),
        thread_id: "thread-drop".to_owned(),
    };
    let mut stage = |items: Vec<IncomingAttachment>| {
        cx.update(|cx| agent_chat::clear_staged_attachments("thread-drop", cx));
        session.update(cx, |s, cx| {
            s.toasts.clear();
            stage_in_background(&target, items, "Rejected", cx);
        });
        cx.run_until_parked();
        let staged = cx.read(|cx| staged_attachments("thread-drop", cx));
        let rejected = session.read_with(cx, |s, _| {
            s.toasts
                .iter()
                .find(|toast| toast.title.as_ref() == "Rejected")
                .and_then(|toast| toast.detail.as_ref().map(ToString::to_string))
        });
        (
            staged
                .into_iter()
                .map(|entry| entry.name)
                .collect::<Vec<_>>(),
            rejected,
        )
    };
    let dropped = |path: &Path| vec![IncomingAttachment::File(path.to_path_buf())];

    let both = [dropped(&ok_png), dropped(&ok_svg)].concat();
    assert_eq!(
        stage(both),
        (vec!["ok.png".to_owned(), "ok.svg".to_owned()], None)
    );
    let denied = decode::DecodeError::SanitizeDenied(sanitize::SanitizeViolation::ScriptElement);
    assert_eq!(
        stage(dropped(&bad_svg)),
        (vec![], Some(format!("bad.svg: {denied}")))
    );
    assert_eq!(
        stage(dropped(&oversized_png)),
        (vec![], Some("huge.png: larger than 16 MB".to_owned()))
    );
    let folder = temp.path().file_name().expect("name").to_string_lossy();
    assert_eq!(
        stage(dropped(temp.path())),
        (
            vec![],
            Some(format!("{folder}: folders cannot be attached"))
        )
    );

    let mut paths = ExternalPaths::default();
    paths.0.push(ok_png);
    let item = ClipboardItem {
        entries: vec![ClipboardEntry::ExternalPaths(paths)],
    };
    assert_eq!(
        stage(IncomingAttachment::from_clipboard(item)),
        (vec!["ok.png".to_owned()], None)
    );
}

#[gpui::test]
fn coordinator_composer_target_stays_on_coordinator_under_selection_and_inline(
    cx: &mut TestAppContext,
) {
    let (.., session) = shadow_session(cx);

    let initial = cx.read(|cx| {
        let s = session.read(cx);
        resolve_composer_target(s, AGENT_COORDINATOR)
    });
    assert_eq!(initial.agent_id, AGENT_COORDINATOR);
    assert_eq!(initial.thread_id, THREAD_COORDINATOR);
    assert_eq!(initial.mission_id, MISSION_LIVE);

    session.update(cx, |s, cx| {
        s.select_agent(Some(AGENT_MAP_VIEW.to_owned()), cx);
        assert_eq!(s.selected_agent_id.as_deref(), Some(AGENT_MAP_VIEW));
    });
    let after_select = cx.read(|cx| {
        let s = session.read(cx);
        resolve_composer_target(s, AGENT_COORDINATOR)
    });
    assert_eq!(after_select.agent_id, AGENT_COORDINATOR);
    assert_eq!(after_select.thread_id, THREAD_COORDINATOR);
    assert_eq!(after_select.mission_id, MISSION_LIVE);

    session.update(cx, |s, cx| {
        assert!(s.open_agent_inline_by_id(AGENT_MAP_VIEW, cx));
        assert!(s.inline_agent.is_some());
        assert_eq!(s.selected_agent_id.as_deref(), Some(AGENT_MAP_VIEW));
    });
    let after_inline = cx.read(|cx| {
        let s = session.read(cx);
        resolve_composer_target(s, AGENT_COORDINATOR)
    });
    assert_eq!(after_inline.agent_id, AGENT_COORDINATOR);
    assert_eq!(after_inline.thread_id, THREAD_COORDINATOR);
    assert_eq!(after_inline.mission_id, MISSION_LIVE);
    let expected = cx.read(|cx| {
        session
            .read(cx)
            .resolve_agent_target(AGENT_COORDINATOR)
            .expect("coordinator target")
    });
    assert_eq!(after_inline, expected);
}

#[gpui::test]
fn a_pasted_file_that_is_refused_says_which_and_why(cx: &mut TestAppContext) {
    let temp = TempDir::new("refused-clip");
    let binary = temp.path().join("tool.bin");
    std::fs::write(&binary, b"\x7fELF\0\0").expect("write binary");
    let mut paths = ExternalPaths::default();
    paths.0.push(binary);
    let item = ClipboardItem {
        entries: vec![ClipboardEntry::ExternalPaths(paths)],
    };
    let items = IncomingAttachment::from_clipboard(item);
    assert_eq!(
        items.len(),
        1,
        "a paste is judged by its content, not its name"
    );

    let (.., session) = shadow_session(cx);
    let target = AgentTarget {
        mission_id: MISSION_LIVE.to_owned(),
        agent_id: AGENT_COORDINATOR.to_owned(),
        thread_id: "thread-refused-clip".to_owned(),
    };
    session.update(cx, |_, cx| {
        stage_in_background(&target, items, "Rejected", cx);
    });
    cx.run_until_parked();
    assert!(cx.read(|cx| staged_attachments(&target.thread_id, cx).is_empty()));
    let details: Vec<String> = session.read_with(cx, |s, _| {
        let details = s.toasts.iter().filter_map(|toast| toast.detail.as_ref());
        details.map(ToString::to_string).collect()
    });
    assert_eq!(
        details,
        ["tool.bin: not an image, PDF, design or text file"]
    );
}

#[gpui::test]
fn composer_upload_and_send_with_attachments_dispatches_real_rpcs_and_clears_chips(
    cx: &mut TestAppContext,
) {
    let (rt, session, intercept, store) = intercepted_session(cx);
    let target = AgentTarget {
        mission_id: MISSION_LIVE.to_owned(),
        agent_id: AGENT_COORDINATOR.to_owned(),
        thread_id: THREAD_COORDINATOR.to_owned(),
    };

    cx.update(|cx| {
        let png = Image::from_bytes(ImageFormat::Png, PNG_4X3.to_vec());
        let svg = Image::from_bytes(ImageFormat::Svg, SAFE_SVG.to_vec());
        let staged_png = stage_pasted_image(&target.thread_id, &png, cx).expect("stage png");
        let staged_svg = stage_pasted_image(&target.thread_id, &svg, cx).expect("stage svg");
        assert_eq!(staged_png.bytes(), PNG_4X3);
        assert_eq!(staged_svg.bytes(), SAFE_SVG);
        assert!(staged_png.is_pending());
        assert!(staged_svg.is_pending());
    });

    session.update(cx, |s, cx| {
        s.set_thread_draft(&target.thread_id, "  review these two  ".to_owned(), cx);
        StagedComposerAttachment::start_uploads_for_target(s, &target, cx);
    });
    drain_async(&rt, cx);

    let uploads = intercept.uploads();
    assert_eq!(uploads.len(), 2, "must call UploadArtifact for each chip");
    assert_eq!(uploads[0].media_type, "image/png");
    assert_eq!(uploads[0].data, PNG_4X3);
    assert_eq!(uploads[0].thread_id.as_deref(), Some(THREAD_COORDINATOR));
    assert_eq!(uploads[0].mission_id.as_deref(), Some(MISSION_LIVE));
    assert_eq!(uploads[1].media_type, "image/svg+xml");
    assert_eq!(uploads[1].data, SAFE_SVG);

    let uploaded_refs: Vec<wire_v1::Ref> = cx.read(|cx| {
        let list = staged_attachments(&target.thread_id, cx);
        assert_eq!(list.len(), 2);
        assert!(list.iter().all(StagedComposerAttachment::is_uploaded));
        assert!(
            list.iter().all(|a| a.bytes().is_empty()),
            "raw bytes should be released after upload succeeds"
        );
        list.iter()
            .map(|a| a.artifact_ref().expect("artifact ref").clone())
            .collect()
    });

    session.update(cx, |s, cx| {
        StagedComposerAttachment::submit_for_target(s, &target, "  review these two  ", cx);
    });
    drain_async(&rt, cx);

    let sends = intercept.sends();
    assert_eq!(sends.len(), 1, "must dispatch a real Send with attachments");
    assert_eq!(sends[0].attachment_refs, uploaded_refs);
    let batch_id = sends[0]
        .message_ref
        .as_ref()
        .map(|r| r.id.as_str())
        .expect("staged message_ref");
    let body = intercept
        .staged_body_for(batch_id)
        .expect("staged message body");
    assert_eq!(
        body, "review these two",
        "text must be trimmed with no fake prefix"
    );
    assert!(!body.contains("Attached:"));

    cx.read(|cx| {
        assert!(
            staged_attachments(&target.thread_id, cx).is_empty(),
            "staged chips clear once the send succeeds"
        );
        assert!(
            session.read(cx).thread_draft(&target.thread_id).is_empty(),
            "draft clears once the send succeeds"
        );
    });
    store.close();
}

#[gpui::test]
fn composer_upload_and_send_failures_preserve_staged_chips_and_surface_errors(
    cx: &mut TestAppContext,
) {
    let (rt, session, intercept, store) = intercepted_session(cx);
    let target = AgentTarget {
        mission_id: MISSION_LIVE.to_owned(),
        agent_id: AGENT_COORDINATOR.to_owned(),
        thread_id: THREAD_COORDINATOR.to_owned(),
    };

    intercept.queue_upload(UploadOutcome::Error(ClientError::Transport(
        "storage full".to_owned(),
    )));

    let staged_id = cx.update(|cx| {
        let png = Image::from_bytes(ImageFormat::Png, PNG_4X3.to_vec());
        stage_pasted_image(&target.thread_id, &png, cx)
            .expect("stage png")
            .id
    });

    session.update(cx, |s, cx| {
        s.set_thread_draft(&target.thread_id, "keep this draft".to_owned(), cx);
        StagedComposerAttachment::start_uploads_for_target(s, &target, cx);
    });
    drain_async(&rt, cx);

    cx.read(|cx| {
        let list = staged_attachments(&target.thread_id, cx);
        assert_eq!(list.len(), 1, "failed upload must preserve staged chip");
        assert!(list[0].is_failed());
        assert!(
            list[0]
                .upload_error()
                .is_some_and(|e| e.contains("storage full"))
        );
        assert!(
            session
                .read(cx)
                .last_error
                .as_deref()
                .is_some_and(|e| e.contains("storage full"))
        );
    });

    // Submitting while a chip is failed must NOT send or wipe chips.
    session.update(cx, |s, cx| {
        StagedComposerAttachment::submit_for_target(s, &target, "keep this draft", cx);
    });
    drain_async(&rt, cx);
    assert!(intercept.sends().is_empty());
    assert_eq!(
        cx.read(|cx| staged_attachments(&target.thread_id, cx).len()),
        1
    );

    // Retry succeeds -> chip transitions to Uploaded.
    intercept.queue_upload(UploadOutcome::Ok);
    session.update(cx, |s, cx| {
        StagedComposerAttachment::retry_failed_upload(s, &target, &staged_id, cx);
    });
    drain_async(&rt, cx);
    cx.read(|cx| {
        let list = staged_attachments(&target.thread_id, cx);
        assert_eq!(list.len(), 1);
        assert!(list[0].is_uploaded());
    });

    // Send rejection preserves staged chip + draft and surfaces error.
    intercept.queue_send(SendOutcome::Rejected);
    session.update(cx, |s, cx| {
        StagedComposerAttachment::submit_for_target(s, &target, "keep this draft", cx);
    });
    drain_async(&rt, cx);
    assert_eq!(intercept.sends().len(), 1);
    cx.read(|cx| {
        assert_eq!(
            staged_attachments(&target.thread_id, cx).len(),
            1,
            "a rejected send must preserve staged chips"
        );
        assert_eq!(
            session.read(cx).thread_draft(&target.thread_id),
            "keep this draft"
        );
        assert!(
            session
                .read(cx)
                .last_error
                .as_deref()
                .is_some_and(|e| e.contains("send with attachments"))
        );
    });

    cx.update(|cx| agent_chat::clear_staged_attachments(&target.thread_id, cx));
    store.close();
}

#[gpui::test]
fn composer_thread_switch_cancels_stale_uploads_and_ignores_late_results(cx: &mut TestAppContext) {
    let (rt, session, intercept, store) = intercepted_session(cx);
    let target = AgentTarget {
        mission_id: MISSION_LIVE.to_owned(),
        agent_id: AGENT_COORDINATOR.to_owned(),
        thread_id: "thread-stale-a".to_owned(),
    };
    let gate = Arc::new(tokio::sync::Notify::new());
    intercept.queue_upload(UploadOutcome::Gated(gate.clone()));

    cx.update(|cx| {
        let png = Image::from_bytes(ImageFormat::Png, PNG_4X3.to_vec());
        stage_pasted_image(&target.thread_id, &png, cx).expect("stage png");
    });
    session.update(cx, |s, cx| {
        StagedComposerAttachment::start_uploads_for_target(s, &target, cx);
    });
    rt.block_on(tokio::task::yield_now());
    assert!(cx.read(|cx| staged_attachments(&target.thread_id, cx)[0].is_uploading()));
    assert_eq!(intercept.uploads().len(), 1);

    // Switch away to thread-b: cancels active upload and resets chip from Uploading -> Pending.
    cx.update(|cx| {
        prune_unmounted_composers(AgentPresentation::Inline, Some("thread-stale-b"), cx);
    });
    gate.notify_one();
    drain_async(&rt, cx);

    cx.read(|cx| {
        let list = staged_attachments(&target.thread_id, cx);
        assert_eq!(list.len(), 1);
        assert!(
            list[0].is_pending(),
            "stale upload must be cancelled and ignored, not stay uploading or mark uploaded"
        );
        assert!(session.read(cx).last_error.is_none());
    });

    cx.update(|cx| agent_chat::clear_staged_attachments(&target.thread_id, cx));
    store.close();
}

#[gpui::test]
fn blank_enter_with_staged_chips_never_silently_clears_chips_f894(cx: &mut TestAppContext) {
    let (rt, session, intercept, store) = intercepted_session(cx);
    let target = AgentTarget {
        mission_id: MISSION_LIVE.to_owned(),
        agent_id: AGENT_COORDINATOR.to_owned(),
        thread_id: THREAD_COORDINATOR.to_owned(),
    };

    // 1. Blank Enter while upload is in-flight must preserve chip and not send.
    let gate = Arc::new(tokio::sync::Notify::new());
    intercept.queue_upload(UploadOutcome::Gated(gate.clone()));
    cx.update(|cx| {
        let png = Image::from_bytes(ImageFormat::Png, PNG_4X3.to_vec());
        stage_pasted_image(&target.thread_id, &png, cx).expect("stage png");
    });
    session.update(cx, |s, cx| {
        StagedComposerAttachment::start_uploads_for_target(s, &target, cx);
    });
    rt.block_on(tokio::task::yield_now());
    session.update(cx, |s, cx| {
        StagedComposerAttachment::submit_for_target(s, &target, "   ", cx);
    });
    assert_eq!(
        cx.read(|cx| staged_attachments(&target.thread_id, cx).len()),
        1
    );
    assert!(intercept.sends().is_empty());

    // Let upload finish.
    gate.notify_one();
    drain_async(&rt, cx);
    assert!(cx.read(|cx| staged_attachments(&target.thread_id, cx)[0].is_uploaded()));

    // 2. Steer with staged chips must NOT silently clear chips.
    session.update(cx, |s, cx| {
        StagedComposerAttachment::steer_for_target(s, &target, "steer text", cx);
    });
    assert_eq!(
        cx.read(|cx| staged_attachments(&target.thread_id, cx).len()),
        1,
        "Steer must not silently clear staged chips"
    );

    // 3. Blank Enter whose send got no reply keeps the attachment on the message shown as sent.
    intercept.queue_send(SendOutcome::Error(ClientError::Transport(
        "daemon offline".to_owned(),
    )));
    session.update(cx, |s, cx| {
        StagedComposerAttachment::submit_for_target(s, &target, "  ", cx);
    });
    drain_async(&rt, cx);
    assert!(cx.read(|cx| staged_attachments(&target.thread_id, cx).is_empty()));
    let kept = session.read_with(cx, |s, _| {
        let sent = s.outgoing_in(&target.thread_id);
        sent.map(|message| message.attachments.len())
            .collect::<Vec<_>>()
    });
    assert_eq!(kept, [1], "an unanswered send must not lose its attachment");

    // 4. Blank Enter when daemon accepts an attachment-only send dispatches real RPC and clears on receipt.
    intercept.queue_send(SendOutcome::Accepted);
    session.update(cx, |s, cx| {
        StagedComposerAttachment::submit_for_target(s, &target, "   ", cx);
    });
    drain_async(&rt, cx);
    let sends = intercept.sends();
    assert_eq!(sends.len(), 2);
    assert_eq!(sends[1].attachment_refs.len(), 1);
    let batch_id = sends[1]
        .message_ref
        .as_ref()
        .map(|r| r.id.as_str())
        .expect("staged message_ref");
    assert_eq!(intercept.staged_body_for(batch_id).as_deref(), Some(""));
    assert!(
        cx.read(|cx| staged_attachments(&target.thread_id, cx).is_empty()),
        "the retry of an attachment-only message leaves no chip behind"
    );
    store.close();
}
