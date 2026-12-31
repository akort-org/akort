use std::sync::Arc;

use akort_client::ClientError;
use akort_client::shadow::atlas::{AGENT_COORDINATOR, ENV_LOCAL, MISSION_LIVE, THREAD_COORDINATOR};
use akort_gpui::session::AgentTarget;
use akort_gpui::v1 as wire_v1;
use akort_gpui::views::agent_chat::media;
use gpui::TestAppContext;

use super::host::{FetchOutcome, drain_async, intercepted_session};
use super::{PNG_4X3, SAFE_SVG};

#[gpui::test]
fn real_daemon_transcript_item_attachments_fetch_decode_and_render_in_media(
    cx: &mut TestAppContext,
) {
    let (rt, session, intercept, store) = intercepted_session(cx);
    let target = AgentTarget {
        mission_id: MISSION_LIVE.to_owned(),
        agent_id: AGENT_COORDINATOR.to_owned(),
        thread_id: THREAD_COORDINATOR.to_owned(),
    };
    let sha_png = "1".repeat(64);
    let sha_svg = "2".repeat(64);
    let sha_html = "3".repeat(64);
    let sha_fail = "4".repeat(64);

    intercept.queue_fetch("art-real-png", FetchOutcome::Bytes(PNG_4X3.to_vec()));
    intercept.queue_fetch("art-real-svg", FetchOutcome::Bytes(SAFE_SVG.to_vec()));
    intercept.queue_fetch(
        "art-real-html",
        FetchOutcome::Bytes(b"<p>Live report</p><script>bad()</script>".to_vec()),
    );
    intercept.queue_fetch(
        "art-real-fail",
        FetchOutcome::Error(ClientError::Transport("artifact missing".to_owned())),
    );

    let mk_att = |id: &str, art_id: &str, media_type: &str, size: usize, sha: &str, name: &str| {
        wire_v1::Attachment {
            id: id.to_owned(),
            media_type: media_type.to_owned(),
            byte_size: size as u64,
            sha256: sha.to_owned(),
            name: name.to_owned(),
            artifact: Some(wire_v1::Ref {
                kind: "artifacts".to_owned(),
                id: art_id.to_owned(),
                revision: 1,
                environment_id: ENV_LOCAL.to_owned(),
            }),
            ..Default::default()
        }
    };

    let item = wire_v1::TranscriptItem {
        r#ref: Some(wire_v1::Ref {
            kind: "transcript".to_owned(),
            id: "tr-real-att-1".to_owned(),
            revision: 1,
            environment_id: ENV_LOCAL.to_owned(),
        }),
        thread_id: THREAD_COORDINATOR.to_owned(),
        turn_id: "turn-real-1".to_owned(),
        ordinal: 99,
        attachments: vec![
            mk_att(
                "att-png",
                "art-real-png",
                "image/png",
                PNG_4X3.len(),
                &sha_png,
                "shot.png",
            ),
            mk_att(
                "att-svg",
                "art-real-svg",
                "image/svg+xml",
                SAFE_SVG.len(),
                &sha_svg,
                "diagram.svg",
            ),
            mk_att(
                "att-html",
                "art-real-html",
                "text/html",
                40,
                &sha_html,
                "report.html",
            ),
            mk_att(
                "att-fail",
                "art-real-fail",
                "image/png",
                128,
                &sha_fail,
                "broken.png",
            ),
        ],
        ..Default::default()
    };

    session.update(cx, |s, cx| {
        let snap = Arc::make_mut(&mut s.snapshot);
        Arc::make_mut(&mut snap.transcript).insert("tr-real-att-1".to_owned(), item.clone());
        let listed = media::thread_attachments(s, THREAD_COORDINATOR);
        assert_eq!(listed.len(), 4);
        assert!(
            media::render_item_attachments_for_window(
                s,
                &target,
                &item,
                "tr-real-att-1",
                0.0,
                None,
                cx
            )
            .is_some()
        );
    });
    drain_async(&rt, cx);

    let fetches = intercept.fetches();
    assert_eq!(fetches.len(), 4);
    assert_eq!(fetches[0].artifact_id, "art-real-png");
    assert_eq!(fetches[0].expected_sha256, sha_png);
    let fetch_target = fetches[0].target.as_ref().expect("target");
    assert_eq!(fetch_target.mission_id.as_deref(), Some(MISSION_LIVE));
    assert_eq!(fetch_target.thread_id.as_deref(), Some(THREAD_COORDINATOR));
    assert_eq!(fetch_target.entity_id.as_deref(), Some(AGENT_COORDINATOR));

    session.update(cx, |s, cx| {
        let png_state =
            media::ensure_attachment_loaded(s, &target, &item, &item.attachments[0], cx);
        let media::MediaLoadState::Ready(png_preview) = png_state else {
            panic!("expected Ready PNG attachment");
        };
        assert_eq!((png_preview.width, png_preview.height), (4, 3));
        assert_eq!(png_preview.byte_size, PNG_4X3.len());
        assert!(png_preview.image.is_some());

        let svg_state =
            media::ensure_attachment_loaded(s, &target, &item, &item.attachments[1], cx);
        let media::MediaLoadState::Ready(svg_preview) = svg_state else {
            panic!("expected Ready sanitized SVG attachment");
        };
        assert_eq!((svg_preview.width, svg_preview.height), (32, 24));
        assert!(svg_preview.image.is_some());

        let html_state =
            media::ensure_attachment_loaded(s, &target, &item, &item.attachments[2], cx);
        let media::MediaLoadState::InertHtml { preview, .. } = html_state else {
            panic!("expected InertHtml attachment");
        };
        assert!(preview.plain_preview.contains("Live report"));
        assert!(!preview.violations.is_empty());

        let fail_state =
            media::ensure_attachment_loaded(s, &target, &item, &item.attachments[3], cx);
        assert!(matches!(
            fail_state,
            media::MediaLoadState::Failed { ref reason, .. } if reason.contains("artifact missing")
        ));

        // Rendering with two ready images + inert html + failed card produces a clean element tree.
        assert!(
            media::render_item_attachments_for_window(
                s,
                &target,
                &item,
                "tr-real-att-1",
                0.0,
                None,
                cx
            )
            .is_some()
        );
    });
    store.close();
}
