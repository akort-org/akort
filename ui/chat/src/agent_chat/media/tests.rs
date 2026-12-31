use super::*;
use std::sync::Arc;

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{AkortStore, BackendMode, DeviceScope, connect};
use akort_ui_session::session::{AgentPresentation, bootstrap_store};

fn chunk(offset: u64, data: &[u8], total: u64, final_chunk: bool) -> v1::ArtifactChunk {
    v1::ArtifactChunk {
        offset,
        data: data.to_vec(),
        final_chunk,
        total_bytes: total,
        sha256: "a".repeat(64),
    }
}

fn stream_of(
    chunks: Vec<Result<v1::ArtifactChunk, akort_client::ClientError>>,
) -> akort_client::ArtifactStream {
    Box::pin(tokio_stream::iter(chunks))
}

#[tokio::test]
async fn bounded_stream_collects_and_rejects_caps_and_errors() {
    let ok = collect_bounded_artifact_stream(
        stream_of(vec![
            Ok(chunk(0, b"abc", 6, false)),
            Ok(chunk(3, b"def", 6, true)),
        ]),
        6,
    )
    .await
    .expect("collect ok");
    assert_eq!(ok, b"abcdef");

    let total_cap =
        collect_bounded_artifact_stream(stream_of(vec![Ok(chunk(0, b"ab", 100, true))]), 10)
            .await
            .unwrap_err();
    assert!(matches!(total_cap, DecodeError::ByteCapExceeded { .. }));

    let accumulated_cap = collect_bounded_artifact_stream(
        stream_of(vec![
            Ok(chunk(0, b"abcdef", 0, false)),
            Ok(chunk(6, b"ghij", 0, true)),
        ]),
        8,
    )
    .await
    .unwrap_err();
    assert_eq!(
        accumulated_cap,
        DecodeError::ByteCapExceeded { actual: 10, max: 8 }
    );

    let stream_err = collect_bounded_artifact_stream(
        stream_of(vec![Err(akort_client::ClientError::Closed)]),
        16,
    )
    .await
    .unwrap_err();
    assert!(matches!(stream_err, DecodeError::DecodeFailed(_)));
}

#[gpui::test]
fn cache_is_bounded_with_lru_eviction(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        let cache = cx.default_global::<MediaArtifactCache>();
        for i in 0..MAX_CACHED_MEDIA_ENTRIES {
            cache.begin_frame();
            cache.insert(
                format!("k-{i}"),
                MediaLoadState::Blocked {
                    name: "x".to_owned(),
                    reason: "r".to_owned(),
                },
            );
        }
        cache.begin_frame();
        for i in 0..5 {
            cache.insert(
                format!("k-{}", MAX_CACHED_MEDIA_ENTRIES + i),
                MediaLoadState::Blocked {
                    name: "x".to_owned(),
                    reason: "r".to_owned(),
                },
            );
        }
        assert_eq!(cache.cached_entry_count(), MAX_CACHED_MEDIA_ENTRIES);
        assert!(cache.get("k-0").is_none());
        assert!(cache.get("k-5").is_some());
        cache.begin_frame();
        cache.insert(
            "k-new".to_owned(),
            MediaLoadState::Blocked {
                name: "n".to_owned(),
                reason: "r".to_owned(),
            },
        );
        assert_eq!(cache.cached_entry_count(), MAX_CACHED_MEDIA_ENTRIES);
        assert!(cache.get("k-5").is_some());
    });
}

#[gpui::test]
fn attachment_byte_cap_blocks_before_fetch_and_inline_svg_decodes(cx: &mut gpui::TestAppContext) {
    use gpui::AppContext as _;

    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime"),
    );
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
    let session =
        cx.new(|cx| DesktopSession::new(rt, store, shadow, "shadow", mission_id, false, cx));

    let target = AgentTarget {
        mission_id: "mission-live".to_owned(),
        agent_id: "agent-client".to_owned(),
        thread_id: "thread-live".to_owned(),
    };
    let item = v1::TranscriptItem {
        thread_id: "thread-live".to_owned(),
        turn_id: "turn-1".to_owned(),
        ..Default::default()
    };
    let oversize = v1::Attachment {
        id: "att-big".to_owned(),
        media_type: "image/png".to_owned(),
        byte_size: (MAX_IMAGE_BYTES + 1) as u64,
        sha256: "a".repeat(64),
        name: "big.png".to_owned(),
        artifact: Some(v1::Ref {
            kind: "artifact".to_owned(),
            id: "art-big".to_owned(),
            revision: 1,
            environment_id: ENV_LOCAL.to_owned(),
        }),
        ..Default::default()
    };
    let built = cx.update(|cx| {
        build_transcript_attachment_target(session.read(cx), &target, &item, &oversize)
    });
    assert_eq!(built.environment_id, ENV_LOCAL);
    assert_eq!(built.mission_id.as_deref(), Some("mission-live"));
    assert_eq!(built.thread_id.as_deref(), Some("thread-live"));
    assert_eq!(built.entity_id.as_deref(), Some("agent-client"));

    session.update(cx, |session, cx| {
        let state = ensure_attachment_loaded(session, &target, &item, &oversize, cx);
        assert!(matches!(
            state,
            MediaLoadState::Blocked { ref reason, .. } if reason.contains("exceeding")
        ));
    });

    let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="24"><rect width="32" height="24" /></svg>"#.to_vec();
    let key = inline_svg_cache_key(&svg);
    let first = session.update(cx, |_, cx| {
        ensure_inline_svg_decoded(&key, "Inline SVG", svg.clone(), cx)
    });
    assert!(first.is_none());
    cx.run_until_parked();
    session.update(cx, |_, cx| {
        let cached = ensure_inline_svg_decoded(&key, "Inline SVG", svg, cx);
        let Some(MediaLoadState::Ready(item)) = cached else {
            panic!("expected decoded inline svg, got missing");
        };
        assert_eq!((item.width, item.height), (32, 24));
        assert!(item.image.is_some());
    });

    let _ = AgentPresentation::Inline;
}
