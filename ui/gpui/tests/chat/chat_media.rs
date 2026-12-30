use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use akort_client::shadow::atlas::{
    AGENT_COORDINATOR, AGENT_MAP_VIEW, ENV_LOCAL, MISSION_LIVE, PROJECT_ATLAS, THREAD_COORDINATOR,
};
use akort_client::{
    AkortClient, AkortStore, ArtifactStream, BackendMode, ClientError, DeviceScope, Inbound, Rpc,
    connect,
};
use akort_gpui::session::{AgentPresentation, AgentTarget, DesktopSession, bootstrap_store};
use akort_gpui::v1 as wire_v1;
use akort_gpui::views::agent_chat::{
    self, IncomingAttachment, StagedComposerAttachment, links, media, overlays,
    prune_unmounted_composers, rich_text, stage_in_background, stage_pasted_image,
    staged_attachments,
};
use akort_gpui::views::coordinator::resolve_composer_target;
use akort_ui_kit::images::{decode, sanitize};
use gpui::{
    AppContext as _, ClipboardEntry, ClipboardItem, ExternalPaths, Image, ImageFormat,
    TestAppContext,
};
use parking_lot::Mutex;
use tokio_stream::wrappers::ReceiverStream;

const PNG_1X1: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0,
    0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 240, 31, 0,
    5, 0, 1, 255, 137, 153, 61, 29, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

const PNG_4X3: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 4, 0, 0, 0, 3, 8, 2, 0,
    0, 0, 59, 150, 57, 145, 0, 0, 0, 17, 73, 68, 65, 84, 120, 156, 99, 252, 207, 128, 0, 76, 72,
    108, 84, 14, 0, 38, 118, 1, 5, 147, 94, 205, 58, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

const SAFE_SVG: &[u8] =
    br#"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="24"><rect width="32" height="24" /></svg>"#;

const MAX_STAGED_ATTACHMENTS: usize = 8;

fn mk_png(width: u32, height: u32) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    out.extend_from_slice(&13u32.to_be_bytes());
    out.extend_from_slice(b"IHDR");
    out.extend_from_slice(&width.to_be_bytes());
    out.extend_from_slice(&height.to_be_bytes());
    out.extend_from_slice(&[8, 2, 0, 0, 0]);
    out.extend_from_slice(&0u32.to_be_bytes());
    out
}

fn mk_jpeg(width: u16, height: u16) -> Vec<u8> {
    let mut out = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00];
    out.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 0x08]);
    out.extend_from_slice(&height.to_be_bytes());
    out.extend_from_slice(&width.to_be_bytes());
    out.extend_from_slice(&[0x03, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1, 0xFF, 0xD9]);
    out
}

fn mk_vp8x(width: u32, height: u32, animated: bool) -> Vec<u8> {
    let w = width - 1;
    let h = height - 1;
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&22u32.to_le_bytes());
    out.extend_from_slice(b"WEBP");
    out.extend_from_slice(b"VP8X");
    out.extend_from_slice(&10u32.to_le_bytes());
    out.push(if animated { 0x02 } else { 0x00 });
    out.extend_from_slice(&[0, 0, 0]);
    out.extend_from_slice(&[w as u8, (w >> 8) as u8, (w >> 16) as u8]);
    out.extend_from_slice(&[h as u8, (h >> 8) as u8, (h >> 16) as u8]);
    out
}

fn apng_with_actl() -> Vec<u8> {
    let mut out = PNG_4X3.to_vec();
    let mut chunk = Vec::new();
    chunk.extend_from_slice(&8u32.to_be_bytes());
    chunk.extend_from_slice(b"acTL");
    chunk.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 2]);
    chunk.extend_from_slice(&[0, 0, 0, 0]);
    let splice_at = out.len().saturating_sub(12);
    out.splice(splice_at..splice_at, chunk);
    out
}

fn item(id: &str, width: u32, height: u32) -> overlays::MediaPreviewItem {
    overlays::MediaPreviewItem {
        id: id.to_owned(),
        title: format!("{id}.png"),
        media_type: "image/png".to_owned(),
        width,
        height,
        byte_size: 1024,
        image: None,
    }
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "akort-chat-media-{label}-{}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn shadow_session(cx: &mut TestAppContext) -> gpui::Entity<DesktopSession> {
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
    cx.new(|cx| DesktopSession::new(rt, store, shadow, "shadow", mission_id, false, cx))
}

#[test]
fn svg_and_html_sanitizers_deny_scripts_handlers_and_mixed_case_tags() {
    for svg in [
        br#"<svg><script>alert(1)</script></svg>"#.as_slice(),
        br#"<svg><svg:script>alert(1)</svg:script></svg>"#.as_slice(),
        br#"<svg><ScRiPt>alert(1)</sCrIpT></svg>"#.as_slice(),
    ] {
        assert_eq!(
            sanitize::sanitize_svg(svg),
            Err(sanitize::SanitizeViolation::ScriptElement)
        );
    }
    for (attr, svg) in [
        ("onload", br#"<svg><rect onload="x()" /></svg>"#.as_slice()),
        (
            "onerror",
            br#"<svg><image onerror="x()" /></svg>"#.as_slice(),
        ),
        (
            "onclick",
            br#"<svg><rect onclick="x()" /></svg>"#.as_slice(),
        ),
        (
            "onmouseover",
            br#"<svg><rect onmouseover="x()" /></svg>"#.as_slice(),
        ),
        (
            "onbegin",
            br#"<svg><rect onbegin="x()" /></svg>"#.as_slice(),
        ),
    ] {
        assert_eq!(
            sanitize::sanitize_svg(svg),
            Err(sanitize::SanitizeViolation::EventHandlerAttribute(
                attr.to_owned()
            ))
        );
    }

    assert_eq!(
        sanitize::sanitize_html_inert(r#"<p>hi</p><script>alert(1)</script>"#),
        Err(sanitize::SanitizeViolation::ScriptElement)
    );
    assert_eq!(
        sanitize::sanitize_html_inert(r#"<p onclick="x()">hi</p>"#),
        Err(sanitize::SanitizeViolation::EventHandlerAttribute(
            "onclick".to_owned()
        ))
    );
    let inspected = sanitize::inspect_html_inert(
        r#"<p>Hello <b>world</b></p><script>x()</script><a href="https://x.test" onload="y()">go</a>"#,
    );
    assert!(inspected.plain_preview.contains("Hello world"));
    assert!(
        inspected
            .violations
            .contains(&sanitize::SanitizeViolation::ScriptElement)
    );
    assert!(
        inspected
            .violations
            .contains(&sanitize::SanitizeViolation::EventHandlerAttribute(
                "onload".to_owned()
            ))
    );
}

#[test]
fn svg_sanitizer_denies_dangerous_schemes_and_obfuscated_variants() {
    let cases: [(&[u8], sanitize::SanitizeViolation); 7] = [
        (
            br#"<svg><a href="javascript:alert(1)">x</a></svg>"#,
            sanitize::SanitizeViolation::DangerousUriScheme("javascript:".to_owned()),
        ),
        (
            br#"<svg><a href="java&#x09;script:alert(1)">x</a></svg>"#,
            sanitize::SanitizeViolation::DangerousUriScheme("javascript:".to_owned()),
        ),
        (
            br#"<svg><a href="&#106;avascript:alert(1)">x</a></svg>"#,
            sanitize::SanitizeViolation::DangerousUriScheme("javascript:".to_owned()),
        ),
        (
            br#"<svg><a href="vbscript:msgbox(1)">x</a></svg>"#,
            sanitize::SanitizeViolation::DangerousUriScheme("vbscript:".to_owned()),
        ),
        (
            br#"<svg><a href="data:text/html,<b>x</b>">x</a></svg>"#,
            sanitize::SanitizeViolation::DangerousUriScheme("data:text/html".to_owned()),
        ),
        (
            br#"<svg><a href="data:image/svg+xml,<svg/>">x</a></svg>"#,
            sanitize::SanitizeViolation::DangerousUriScheme("data:image/svg+xml".to_owned()),
        ),
        (
            br#"<svg><a href="data:application/octet-stream;base64,AA==">x</a></svg>"#,
            sanitize::SanitizeViolation::DangerousUriScheme("data:application/".to_owned()),
        ),
    ];
    for (svg, expected) in cases {
        assert_eq!(sanitize::sanitize_svg(svg), Err(expected));
    }
}

#[test]
fn svg_sanitizer_denies_network_host_file_and_app_bridge_access() {
    let network_cases: [(&[u8], &str); 6] = [
        (
            br#"<svg><image href="http://evil.test/a.png" /></svg>"#,
            "http://",
        ),
        (
            br#"<svg><image href="https://evil.test/a.png" /></svg>"#,
            "https://",
        ),
        (br#"<svg><image href="//evil.test/a.png" /></svg>"#, "//"),
        (
            br#"<svg><a href="ws://evil.test/socket">x</a></svg>"#,
            "ws://",
        ),
        (
            br#"<svg><style>@import url(https://x.test/a.css);</style></svg>"#,
            "@import",
        ),
        (
            br#"<svg><style>rect { fill: url(https://x.test/p.svg); }</style></svg>"#,
            "https://",
        ),
    ];
    for (svg, token) in network_cases {
        assert_eq!(
            sanitize::sanitize_svg(svg),
            Err(sanitize::SanitizeViolation::NetworkAccessDenied(
                token.to_owned()
            ))
        );
    }

    for svg in [
        br#"<?xml-stylesheet href="a.css"?><svg />"#.as_slice(),
        br#"<!ENTITY xxe SYSTEM "http://evil.test/x"><svg />"#.as_slice(),
    ] {
        assert_eq!(
            sanitize::sanitize_svg(svg),
            Err(sanitize::SanitizeViolation::ExternalEntityOrStylesheet)
        );
    }

    let host_file_cases: [(&[u8], &str); 3] = [
        (
            br#"<svg><image xlink:href="file:///etc/passwd" /></svg>"#,
            "file://",
        ),
        (
            br#"<svg><a href="filesystem:https://x.test/temporary">x</a></svg>"#,
            "filesystem:",
        ),
        (
            br#"<svg><image href="blob:https://x.test/1" /></svg>"#,
            "blob:",
        ),
    ];
    for (svg, token) in host_file_cases {
        assert_eq!(
            sanitize::sanitize_svg(svg),
            Err(sanitize::SanitizeViolation::HostFileAccessDenied(
                token.to_owned()
            ))
        );
    }

    let bridge_cases: [(&[u8], &str); 5] = [
        (br#"<svg><a href="akort://open">x</a></svg>"#, "akort://"),
        (br#"<svg><a href="app://open">x</a></svg>"#, "app://"),
        (br#"<svg><a href="ipc://open">x</a></svg>"#, "ipc://"),
        (
            br#"<svg><a href="window.akort.open()">x</a></svg>"#,
            "window.akort",
        ),
        (
            br#"<svg><a href="postMessage('x')">x</a></svg>"#,
            "postmessage(",
        ),
    ];
    for (svg, token) in bridge_cases {
        assert_eq!(
            sanitize::sanitize_svg(svg),
            Err(sanitize::SanitizeViolation::AppBridgeAccessDenied(
                token.to_owned()
            ))
        );
    }
}

#[test]
fn svg_sanitizer_denies_active_and_animation_elements() {
    for (tag, svg) in [
        (
            "foreignobject",
            br#"<svg><foreignObject><div>x</div></foreignObject></svg>"#.as_slice(),
        ),
        (
            "iframe",
            br#"<svg><iframe src="x"></iframe></svg>"#.as_slice(),
        ),
        (
            "object",
            br#"<svg><object data="x"></object></svg>"#.as_slice(),
        ),
        ("embed", br#"<svg><embed src="x" /></svg>"#.as_slice()),
    ] {
        assert_eq!(
            sanitize::sanitize_svg(svg),
            Err(sanitize::SanitizeViolation::ActiveElementDenied(
                tag.to_owned()
            ))
        );
    }
    for (tag, svg) in [
        (
            "animate",
            br#"<svg><animate attributeName="x" /></svg>"#.as_slice(),
        ),
        (
            "animatetransform",
            br#"<svg><animateTransform attributeName="transform" /></svg>"#.as_slice(),
        ),
        (
            "set",
            br#"<svg><set attributeName="x" to="1" /></svg>"#.as_slice(),
        ),
    ] {
        assert_eq!(
            sanitize::sanitize_svg(svg),
            Err(sanitize::SanitizeViolation::AnimationElementDenied(
                tag.to_owned()
            ))
        );
    }
    assert_eq!(
        sanitize::sanitize_svg(
            br#"<svg><style>@keyframes spin { from { opacity: 0; } to { opacity: 1; } }</style></svg>"#
        ),
        Err(sanitize::SanitizeViolation::AnimationElementDenied(
            "@keyframes".to_owned()
        ))
    );
    assert_eq!(
        sanitize::sanitize_svg(
            br#"<svg><style>rect { animation: spin 1s infinite; }</style></svg>"#
        ),
        Err(sanitize::SanitizeViolation::AnimationElementDenied(
            "animation:".to_owned()
        ))
    );
}

#[test]
fn svg_external_use_and_image_denied_but_safe_fragment_use_allowed() {
    assert_eq!(
        sanitize::sanitize_svg(br#"<svg><use href="https://evil.test/sprite.svg#r" /></svg>"#),
        Err(sanitize::SanitizeViolation::NetworkAccessDenied(
            "https://".to_owned()
        ))
    );
    assert_eq!(
        sanitize::sanitize_svg(br#"<svg><image xlink:href="file:///etc/passwd" /></svg>"#),
        Err(sanitize::SanitizeViolation::HostFileAccessDenied(
            "file://".to_owned()
        ))
    );
    let safe = br##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64"><defs><rect id="r" width="10" height="10"/></defs><use href="#r"/></svg>"##;
    let sanitized = sanitize::sanitize_svg(safe).expect("safe fragment reference allowed");
    assert_eq!(sanitized.width, Some(64));
    assert_eq!(sanitized.height, Some(64));
    assert_eq!(sanitized.bytes, safe.to_vec());
}

type ViolationPredicate = fn(&sanitize::SanitizeViolation) -> bool;

#[test]
fn mermaid_sanitizer_denies_unsafe_directives_and_parser_accepts_valid_diagrams() {
    let denied: [(&str, ViolationPredicate); 6] = [
        ("graph TD\nA[\"<script>x</script>\"]", |v| {
            matches!(v, sanitize::SanitizeViolation::ScriptElement)
        }),
        ("graph TD\nclick A href \"javascript:alert(1)\"", |v| {
            matches!(v, sanitize::SanitizeViolation::DangerousUriScheme(_))
        }),
        ("graph TD\nclick A href \"https://x.test\"", |v| {
            matches!(v, sanitize::SanitizeViolation::NetworkAccessDenied(_))
        }),
        ("graph TD\nclick A href \"file:///etc/passwd\"", |v| {
            matches!(v, sanitize::SanitizeViolation::HostFileAccessDenied(_))
        }),
        ("graph TD\nclick A href \"akort://open\"", |v| {
            matches!(v, sanitize::SanitizeViolation::AppBridgeAccessDenied(_))
        }),
        ("graph TD\nA(onclick=go())", |v| {
            matches!(v, sanitize::SanitizeViolation::EventHandlerAttribute(_))
        }),
    ];
    for (source, predicate) in denied {
        let err = sanitize::sanitize_mermaid_source(source).expect_err("unsafe mermaid denied");
        assert!(predicate(&err), "unexpected violation: {err:?}");
    }

    let flow = rich_text::parse_inert_mermaid("graph TD\nA[Start] -->|go| B(End)").expect("flow");
    let rich_text::MermaidDiagram::Flowchart { edges, nodes, .. } = flow else {
        panic!("expected flowchart");
    };
    assert_eq!(nodes.len(), 2);
    assert_eq!(edges.len(), 1);
    assert_eq!(edges[0].label.as_deref(), Some("go"));

    let seq = rich_text::parse_inert_mermaid(
        "sequenceDiagram\nparticipant A as Alice\nparticipant B as Bob\nA->>B: hi",
    )
    .expect("sequence");
    let rich_text::MermaidDiagram::Sequence { messages, .. } = seq else {
        panic!("expected sequence");
    };
    assert_eq!(messages.len(), 1);

    let state =
        rich_text::parse_inert_mermaid("stateDiagram-v2\nIdle --> Busy : start").expect("state");
    let rich_text::MermaidDiagram::State { transitions } = state else {
        panic!("expected state");
    };
    assert_eq!(transitions.len(), 1);

    let raw = rich_text::parse_inert_mermaid("pie title Pets\n\"Dogs\" : 386").expect("raw inert");
    assert!(matches!(raw, rich_text::MermaidDiagram::RawInert { .. }));
}

#[test]
fn decode_caps_enforce_byte_dimension_pixel_zero_and_animation_limits() {
    let over_png = vec![0u8; decode::MAX_IMAGE_BYTES + 1];
    assert!(matches!(
        decode::validate_image_bytes(decode::SupportedImageFormat::Png, &over_png),
        Err(decode::DecodeError::ByteCapExceeded { actual, max })
            if actual == decode::MAX_IMAGE_BYTES + 1 && max == decode::MAX_IMAGE_BYTES
    ));
    let over_svg = vec![b' '; sanitize::MAX_SVG_BYTES + 1];
    assert!(matches!(
        decode::validate_image_bytes(decode::SupportedImageFormat::Svg, &over_svg),
        Err(decode::DecodeError::ByteCapExceeded { actual, max })
            if actual == sanitize::MAX_SVG_BYTES + 1 && max == sanitize::MAX_SVG_BYTES
    ));

    let over_max = decode::MAX_IMAGE_DIMENSION + 1;
    assert!(matches!(
        decode::validate_image_bytes(decode::SupportedImageFormat::Png, &mk_png(over_max, 10)),
        Err(decode::DecodeError::DimensionCapExceeded { .. })
    ));
    assert!(matches!(
        decode::validate_image_bytes(
            decode::SupportedImageFormat::Jpeg,
            &mk_jpeg(over_max as u16, 10)
        ),
        Err(decode::DecodeError::DimensionCapExceeded { .. })
    ));
    assert!(matches!(
        decode::validate_image_bytes(
            decode::SupportedImageFormat::Webp,
            &mk_vp8x(over_max, 10, false)
        ),
        Err(decode::DecodeError::DimensionCapExceeded { .. })
    ));
    let oversized_svg =
        br#"<svg xmlns="http://www.w3.org/2000/svg" width="8193" height="10"><rect /></svg>"#;
    assert!(matches!(
        decode::validate_image_bytes(decode::SupportedImageFormat::Svg, oversized_svg),
        Err(decode::DecodeError::DimensionCapExceeded { .. })
    ));

    assert!(matches!(
        decode::validate_image_bytes(decode::SupportedImageFormat::Png, &mk_png(6000, 6000)),
        Err(decode::DecodeError::PixelCapExceeded { .. })
    ));
    let pixel_bomb_svg =
        br#"<svg xmlns="http://www.w3.org/2000/svg" width="6000" height="6000"><rect /></svg>"#;
    assert!(matches!(
        decode::validate_image_bytes(decode::SupportedImageFormat::Svg, pixel_bomb_svg),
        Err(decode::DecodeError::PixelCapExceeded { .. })
    ));

    assert!(matches!(
        decode::validate_image_bytes(decode::SupportedImageFormat::Png, &mk_png(0, 10)),
        Err(decode::DecodeError::ZeroDimensions)
    ));
    assert!(matches!(
        decode::validate_image_bytes(decode::SupportedImageFormat::Jpeg, &mk_jpeg(10, 0)),
        Err(decode::DecodeError::ZeroDimensions)
    ));

    assert!(matches!(
        decode::validate_image_bytes(decode::SupportedImageFormat::Png, &apng_with_actl()),
        Err(decode::DecodeError::AnimatedMediaDisallowed(_))
    ));
    assert!(matches!(
        decode::validate_image_bytes(decode::SupportedImageFormat::Webp, &mk_vp8x(4, 4, true)),
        Err(decode::DecodeError::AnimatedMediaDisallowed(_))
    ));
}

fn chunk(offset: u64, data: &[u8], total: u64, final_chunk: bool) -> wire_v1::ArtifactChunk {
    wire_v1::ArtifactChunk {
        offset,
        data: data.to_vec(),
        final_chunk,
        total_bytes: total,
        sha256: "a".repeat(64),
    }
}

fn stream_of(
    chunks: Vec<Result<wire_v1::ArtifactChunk, ClientError>>,
) -> akort_client::ArtifactStream {
    Box::pin(tokio_stream::iter(chunks))
}

#[tokio::test]
async fn bounded_artifact_stream_aborts_on_total_and_cumulative_caps() {
    let collected = media::collect_bounded_artifact_stream(
        stream_of(vec![
            Ok(chunk(0, b"abc", 6, false)),
            Ok(chunk(3, b"def", 6, true)),
        ]),
        6,
    )
    .await
    .expect("collect within cap");
    assert_eq!(collected, b"abcdef");

    let total_cap =
        media::collect_bounded_artifact_stream(stream_of(vec![Ok(chunk(0, b"ab", 100, true))]), 10)
            .await
            .expect_err("total cap exceeded");
    assert_eq!(
        total_cap,
        decode::DecodeError::ByteCapExceeded {
            actual: 100,
            max: 10,
        }
    );

    let cumulative = media::collect_bounded_artifact_stream(
        stream_of(vec![
            Ok(chunk(0, b"abcdef", 0, false)),
            Ok(chunk(6, b"ghij", 0, true)),
        ]),
        8,
    )
    .await
    .expect_err("cumulative cap exceeded");
    assert_eq!(
        cumulative,
        decode::DecodeError::ByteCapExceeded { actual: 10, max: 8 }
    );

    let stream_err =
        media::collect_bounded_artifact_stream(stream_of(vec![Err(ClientError::Closed)]), 16)
            .await
            .expect_err("stream error propagates");
    assert!(matches!(stream_err, decode::DecodeError::DecodeFailed(_)));
}

#[gpui::test]
fn decode_image_off_thread_accepts_minimal_png_and_safe_svg(cx: &mut TestAppContext) {
    let executor = cx.executor();
    let svg_renderer = cx.update(|cx| cx.svg_renderer());

    let png_task = decode::decode_image_off_thread(
        decode::SupportedImageFormat::Png,
        PNG_1X1.to_vec(),
        svg_renderer.clone(),
        &executor,
    );
    let (png_image, png_w, png_h) = cx
        .foreground_executor()
        .block_on(png_task)
        .expect("minimal png decodes");
    assert_eq!(png_image.frame_count(), 1);
    assert_eq!((png_w, png_h), (1, 1));

    let svg_task = decode::decode_image_off_thread(
        decode::SupportedImageFormat::Svg,
        SAFE_SVG.to_vec(),
        svg_renderer,
        &executor,
    );
    let (svg_image, svg_w, svg_h) = cx
        .foreground_executor()
        .block_on(svg_task)
        .expect("safe svg decodes");
    assert_eq!(svg_image.frame_count(), 1);
    assert_eq!((svg_w, svg_h), (32, 24));
    assert_eq!(svg_image.size(0).width.0, 32);
    assert_eq!(svg_image.size(0).height.0, 24);
}

#[test]
fn lightbox_zoom_and_pan_stay_clamped_and_nan_safe() {
    let mut lightbox = overlays::LightboxState::new(item("before", 400, 300));
    assert_eq!(lightbox.zoom, 1.0);
    assert_eq!(lightbox.zoom_percent(), 100);

    assert_eq!(overlays::LightboxState::clamp_zoom(f32::NAN), 1.0);
    assert_eq!(
        overlays::LightboxState::clamp_zoom(-5.0),
        overlays::LIGHTBOX_MIN_ZOOM
    );
    assert_eq!(
        overlays::LightboxState::clamp_zoom(100.0),
        overlays::LIGHTBOX_MAX_ZOOM
    );
    assert_eq!(
        overlays::LightboxState::clamp_zoom(f32::INFINITY),
        overlays::LIGHTBOX_MAX_ZOOM
    );
    assert_eq!(
        overlays::LightboxState::clamp_zoom(f32::NEG_INFINITY),
        overlays::LIGHTBOX_MIN_ZOOM
    );

    lightbox.set_zoom(0.01);
    assert_eq!(lightbox.zoom, 0.25);
    assert_eq!(lightbox.zoom_percent(), 25);
    lightbox.set_zoom(99.0);
    assert_eq!(lightbox.zoom, 8.0);
    assert_eq!(lightbox.zoom_percent(), 800);
    lightbox.set_zoom(f32::NAN);
    assert_eq!(lightbox.zoom, 1.0);
    lightbox.set_zoom(f32::INFINITY);
    assert_eq!(lightbox.zoom, 8.0);
    lightbox.set_zoom(f32::NEG_INFINITY);
    assert_eq!(lightbox.zoom, 0.25);

    lightbox.reset();
    for _ in 0..20 {
        lightbox.zoom_in();
    }
    assert_eq!(lightbox.zoom, overlays::LIGHTBOX_MAX_ZOOM);
    for _ in 0..60 {
        lightbox.zoom_out();
    }
    assert_eq!(lightbox.zoom, overlays::LIGHTBOX_MIN_ZOOM);

    lightbox.reset();
    lightbox.zoom_by_wheel(120.0);
    assert!(lightbox.zoom > 1.0 && lightbox.zoom <= overlays::LIGHTBOX_MAX_ZOOM);
    let before_invalid = lightbox.zoom;
    lightbox.zoom_by_wheel(f32::NAN);
    assert_eq!(lightbox.zoom, before_invalid);
    lightbox.zoom_by_wheel(f32::INFINITY);
    assert_eq!(lightbox.zoom, before_invalid);
    lightbox.zoom_by_wheel(0.0);
    assert_eq!(lightbox.zoom, before_invalid);
    lightbox.zoom_by_wheel(50_000.0);
    assert!(lightbox.zoom <= overlays::LIGHTBOX_MAX_ZOOM);
    lightbox.zoom_by_wheel(5_000.0);
    assert_eq!(lightbox.zoom, overlays::LIGHTBOX_MAX_ZOOM);
    lightbox.zoom_by_wheel(-50_000.0);
    assert_eq!(lightbox.zoom, overlays::LIGHTBOX_MIN_ZOOM);
    lightbox.zoom_by_wheel(5_000.0);
    assert_eq!(lightbox.zoom, overlays::LIGHTBOX_MAX_ZOOM);

    lightbox.reset();
    assert_eq!(lightbox.pan_bounds(), (0.0, 0.0));
    lightbox.pan_by(10_000.0, -10_000.0);
    assert_eq!((lightbox.pan_x, lightbox.pan_y), (0.0, 0.0));

    lightbox.set_zoom(2.0);
    let (max_x, max_y) = lightbox.pan_bounds();
    assert!(max_x > 0.0 && max_y > 0.0);
    lightbox.pan_by(10_000.0, -10_000.0);
    assert_eq!((lightbox.pan_x, lightbox.pan_y), (max_x, -max_y));
    lightbox.pan_by(f32::NAN, 0.0);
    assert_eq!(lightbox.pan_x, max_x);
    assert!(lightbox.pan_x.abs() <= max_x && lightbox.pan_y.abs() <= max_y);

    lightbox.reset();
    lightbox.set_zoom(2.0);
    lightbox.drag_to(50.0, 50.0);
    assert_eq!((lightbox.pan_x, lightbox.pan_y), (0.0, 0.0));
    lightbox.begin_drag(100.0, 100.0);
    lightbox.drag_to(110.0, 90.0);
    assert_eq!((lightbox.pan_x, lightbox.pan_y), (10.0, -10.0));
    lightbox.drag_to(f32::NAN, 0.0);
    assert_eq!(lightbox.pan_x, 10.0);
    lightbox.drag_to(99_999.0, -99_999.0);
    assert_eq!((lightbox.pan_x, lightbox.pan_y), (max_x, -max_y));
    lightbox.end_drag();
    assert!(!lightbox.dragging);
    lightbox.drag_to(0.0, 0.0);
    assert_eq!(lightbox.pan_x, max_x);
}

#[test]
fn swipe_diff_split_is_clamped_nan_safe_and_swaps_sides() {
    let mut swipe = overlays::SwipeDiffState::new(item("before", 10, 10), item("after", 10, 10));
    assert_eq!(swipe.split, 0.5);
    assert_eq!(swipe.split_percent(), 50);
    assert_eq!(overlays::SwipeDiffState::clamp_split(f32::NAN), 0.5);
    assert_eq!(overlays::SwipeDiffState::clamp_split(f32::INFINITY), 1.0);
    assert_eq!(
        overlays::SwipeDiffState::clamp_split(f32::NEG_INFINITY),
        0.0
    );

    swipe.set_split(2.0);
    assert_eq!(swipe.split, 1.0);
    swipe.set_split(-1.0);
    assert_eq!(swipe.split, 0.0);
    swipe.set_split(f32::NAN);
    assert_eq!(swipe.split, 0.5);
    swipe.set_split(f32::INFINITY);
    assert_eq!(swipe.split, 1.0);
    swipe.set_split(f32::NEG_INFINITY);
    assert_eq!(swipe.split, 0.0);

    swipe.set_split(0.5);
    swipe.nudge(0.1);
    assert!((swipe.split - 0.6).abs() < 1e-5);
    swipe.nudge(f32::NAN);
    assert!((swipe.split - 0.6).abs() < 1e-5);
    swipe.nudge(f32::INFINITY);
    assert!((swipe.split - 0.6).abs() < 1e-5);
    swipe.nudge(10.0);
    assert_eq!(swipe.split, 1.0);

    swipe.split_from_pointer(250.0, 1000.0);
    assert!((swipe.split - 0.25).abs() < 1e-5);
    swipe.split_from_pointer(250.0, 0.0);
    assert!((swipe.split - 0.25).abs() < 1e-5);
    swipe.split_from_pointer(250.0, -10.0);
    assert!((swipe.split - 0.25).abs() < 1e-5);
    swipe.split_from_pointer(250.0, f32::NAN);
    assert!((swipe.split - 0.25).abs() < 1e-5);
    swipe.split_from_pointer(2_000.0, 1000.0);
    assert_eq!(swipe.split, 1.0);
    swipe.split_from_pointer(-10.0, 1000.0);
    assert_eq!(swipe.split, 0.0);
    assert_eq!(swipe.split_percent(), 0);

    swipe.swap();
    assert_eq!(swipe.before.id, "after");
    assert_eq!(swipe.after.id, "before");
    swipe.swap();
    assert_eq!(swipe.before.id, "before");
    assert_eq!(swipe.after.id, "after");
}

#[test]
fn rich_markdown_blocks_and_syntax_highlighting_are_multibyte_safe() {
    let text = "Hello `world` at src/lib.rs:12.\n\n```rust\nfn main() {}\n```\n\n```diff\n@@ -1 +1 @@\n-old\n+new\n```\n\n| Name | Count | Note |\n| :--- | :---: | ---: |\n| a | 1 | x |\n\n```mermaid\ngraph TD\nA[Start] -->|go| B(End)\n```\n\n```html\n<p>Hi</p>\n```\n\n```svg\n<svg width=\"10\" height=\"10\"><rect /></svg>\n```";
    let blocks = rich_text::parse_rich_blocks(text);
    assert_eq!(blocks.len(), 7);
    let rich_text::RichBlock::Paragraph(paragraph) = &blocks[0] else {
        panic!("expected paragraph");
    };
    assert!(paragraph.contains("world"));
    let rich_text::RichBlock::CodeBlock { language, code } = &blocks[1] else {
        panic!("expected code block");
    };
    assert_eq!(language.as_deref(), Some("rust"));
    assert_eq!(code, "fn main() {}");
    let rich_text::RichBlock::DiffBlock { lines } = &blocks[2] else {
        panic!("expected diff block");
    };
    assert!(
        lines
            .iter()
            .any(|line| line.kind == rich_text::DiffLineKind::Addition)
    );
    assert!(
        lines
            .iter()
            .any(|line| line.kind == rich_text::DiffLineKind::Deletion)
    );
    let rich_text::RichBlock::TableBlock {
        headers,
        alignments,
        rows,
    } = &blocks[3]
    else {
        panic!("expected table block");
    };
    assert_eq!(headers.len(), 3);
    assert_eq!(
        alignments,
        &vec![
            rich_text::TableAlign::Left,
            rich_text::TableAlign::Center,
            rich_text::TableAlign::Right
        ]
    );
    assert_eq!(rows.len(), 1);
    assert!(matches!(
        blocks[4],
        rich_text::RichBlock::MermaidBlock { .. }
    ));
    assert!(matches!(
        blocks[5],
        rich_text::RichBlock::InertHtmlBlock { .. }
    ));
    assert!(matches!(
        blocks[6],
        rich_text::RichBlock::InertSvgBlock { .. }
    ));

    let standalone_svg =
        rich_text::parse_rich_blocks("<svg width=\"4\" height=\"4\"><rect /></svg>");
    assert!(matches!(
        standalone_svg.first(),
        Some(rich_text::RichBlock::InertSvgBlock { .. })
    ));

    let samples = [
        (Some("rust"), "let s = \"héllo 🚀\"; // ok"),
        (Some("python"), "def café(): return '🚀' # ok"),
        (Some("json"), "{\"clé\": \"🚀\", \"n\": 12}"),
        (Some("sql"), "SELECT 'héllo 🚀' FROM t -- ok"),
        (Some("css"), ".café::after { content: \"🚀\"; }"),
        (None, "plain 🚀 text"),
    ];
    for (language, line) in samples {
        let tokens = rich_text::highlight_code_line(language, line);
        for (range, _) in &tokens {
            assert!(range.start <= range.end);
            assert!(range.end <= line.len());
            assert!(line.is_char_boundary(range.start));
            assert!(line.is_char_boundary(range.end));
        }
    }
    let rust_tokens = rich_text::highlight_code_line(Some("rust"), "let s = \"héllo 🚀\"; // ok");
    assert!(
        rust_tokens
            .iter()
            .any(|(_, kind)| *kind == rich_text::SyntaxTokenKind::Keyword)
    );
    assert!(
        rust_tokens
            .iter()
            .any(|(_, kind)| *kind == rich_text::SyntaxTokenKind::String)
    );
    assert!(
        rust_tokens
            .iter()
            .any(|(_, kind)| *kind == rich_text::SyntaxTokenKind::Comment)
    );
}

#[test]
fn workspace_file_line_links_resolve_and_reject_escapes() {
    let root = PathBuf::from("/workspace/project");

    let single =
        links::resolve_workspace_file_link(&root, "crates/akort-gpui/src/views/coordinator.rs:179")
            .expect("single line link");
    assert_eq!(
        single.relative_path,
        "crates/akort-gpui/src/views/coordinator.rs"
    );
    assert_eq!(
        single.resolved_path,
        root.join(single.relative_path.as_str())
    );
    assert_eq!(
        (single.line, single.end_line, single.column),
        (Some(179), None, None)
    );

    let range = links::resolve_workspace_file_link(
        &root,
        "crates/akort-gpui/src/views/coordinator.rs:179-192",
    )
    .expect("range link");
    assert_eq!((range.line, range.end_line), (Some(179), Some(192)));

    let column = links::resolve_workspace_file_link(
        &root,
        "crates/akort-gpui/src/views/coordinator.rs:179:4",
    )
    .expect("column link");
    assert_eq!(
        (column.line, column.column, column.end_line),
        (Some(179), Some(4), None)
    );

    let hash = links::resolve_workspace_file_link(
        &root,
        "crates/akort-gpui/src/views/coordinator.rs#L179-L192",
    )
    .expect("hash range link");
    assert_eq!((hash.line, hash.end_line), (Some(179), Some(192)));

    assert_eq!(
        links::resolve_workspace_file_link(&root, "../../etc/passwd:1"),
        Err(links::LinkError::TraversalOutsideWorkspace)
    );
    assert_eq!(
        links::resolve_workspace_file_link(&root, "/etc/passwd:1"),
        Err(links::LinkError::AbsoluteOutsideWorkspace)
    );
    for (raw, scheme) in [
        ("file:///etc/passwd:1", "file:"),
        ("https://example.com:443", "https:"),
        ("javascript:alert(1)", "javascript:"),
        ("akort://open", "akort:"),
    ] {
        assert_eq!(
            links::resolve_workspace_file_link(&root, raw),
            Err(links::LinkError::DisallowedScheme(scheme.to_owned()))
        );
    }

    let tokens: Vec<String> = links::extract_file_line_tokens(
        "Patched crates/akort-gpui/src/views/coordinator.rs:179 and README.md#L3-L9 via https://example.com/a.rs:1",
    )
    .into_iter()
    .map(|(_, token)| token)
    .collect();
    assert_eq!(
        tokens,
        vec![
            "crates/akort-gpui/src/views/coordinator.rs:179".to_owned(),
            "README.md#L3-L9".to_owned(),
        ]
    );
}

#[cfg(unix)]
#[test]
fn workspace_file_links_deny_symlink_escape() {
    use std::os::unix::fs::symlink;

    let temp = TempDir::new("symlink");
    let workspace = temp.path().join("ws");
    let outside = temp.path().join("outside");
    std::fs::create_dir_all(workspace.join("src")).expect("workspace dir");
    std::fs::create_dir_all(&outside).expect("outside dir");
    std::fs::write(workspace.join("src/ok.rs"), "fn main() {}").expect("write ok");
    std::fs::write(outside.join("secret.rs"), "secret").expect("write secret");
    symlink(&outside, workspace.join("escape")).expect("create symlink");

    let ok = links::resolve_workspace_file_link(&workspace, "src/ok.rs:1").expect("inside ok");
    assert_eq!(ok.resolved_path, workspace.join("src/ok.rs"));
    assert_eq!(
        links::resolve_workspace_file_link(&workspace, "escape/secret.rs:1"),
        Err(links::LinkError::SymlinkEscape)
    );
}

#[gpui::test]
fn composer_paste_stages_valid_media_and_rejects_unsafe_or_oversized(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let png_image = Image::from_bytes(ImageFormat::Png, PNG_4X3.to_vec());
        let staged = stage_pasted_image("thread-paste", &png_image, cx).expect("valid png staged");
        assert_eq!(staged.format, decode::SupportedImageFormat::Png);
        assert_eq!((staged.width, staged.height), (4, 3));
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
        assert_eq!(list[1].format, decode::SupportedImageFormat::Svg);
        assert_eq!((list[1].width, list[1].height), (32, 24));

        let plain = ClipboardItem::new_string("just text".to_owned());
        assert!(IncomingAttachment::from_clipboard(plain).is_empty());
        assert_eq!(staged_attachments("thread-paste", cx).len(), 2);
        agent_chat::clear_staged_attachments("thread-paste", cx);

        let unsafe_svg = Image::from_bytes(
            ImageFormat::Svg,
            br#"<svg><script>alert(1)</script></svg>"#.to_vec(),
        );
        assert!(matches!(
            stage_pasted_image("thread-reject", &unsafe_svg, cx),
            Err(decode::DecodeError::SanitizeDenied(
                sanitize::SanitizeViolation::ScriptElement
            ))
        ));

        let pixel_bomb = Image::from_bytes(ImageFormat::Png, mk_png(6000, 6000));
        assert!(matches!(
            stage_pasted_image("thread-reject", &pixel_bomb, cx),
            Err(decode::DecodeError::PixelCapExceeded { .. })
        ));

        let animated = Image::from_bytes(ImageFormat::Webp, mk_vp8x(4, 4, true));
        assert!(matches!(
            stage_pasted_image("thread-reject", &animated, cx),
            Err(decode::DecodeError::AnimatedMediaDisallowed(_))
        ));

        let oversized = Image::from_bytes(ImageFormat::Png, vec![0u8; decode::MAX_IMAGE_BYTES + 1]);
        assert!(matches!(
            stage_pasted_image("thread-reject", &oversized, cx),
            Err(decode::DecodeError::ByteCapExceeded { .. })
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
        assert!(matches!(
            over_limit,
            decode::DecodeError::DecodeFailed(ref message) if message.contains("attachment limit")
        ));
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
    assert_eq!(stage(dropped(&bad_svg)), (vec![], Some(denied.to_string())));
    let too_big = decode::DecodeError::ByteCapExceeded {
        actual: decode::MAX_IMAGE_BYTES + 1,
        max: decode::MAX_IMAGE_BYTES,
    };
    assert_eq!(
        stage(dropped(&oversized_png)),
        (vec![], Some(too_big.to_string()))
    );
    assert_eq!(stage(dropped(temp.path())), (vec![], None));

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
    let session = shadow_session(cx);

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

#[test]
fn rich_text_multibyte_line_starts_never_panic() {
    for sample in [
        "Summary:\n日本語のテキスト",
        "——",
        "aПривет",
        "🚀 launch\n中文标题\n— dash",
        "🎉",
    ] {
        let blocks = rich_text::parse_rich_blocks(sample);
        assert!(!blocks.is_empty());
    }
}

#[test]
fn svg_physical_units_and_doctype_rules_are_enforced() {
    let huge_in =
        br#"<svg xmlns="http://www.w3.org/2000/svg" width="86in" height="10in"><rect/></svg>"#;
    assert!(matches!(
        decode::validate_image_bytes(decode::SupportedImageFormat::Svg, huge_in),
        Err(decode::DecodeError::DimensionCapExceeded { .. })
    ));

    let huge_square_in =
        br#"<svg xmlns="http://www.w3.org/2000/svg" width="85in" height="85in"><rect/></svg>"#;
    assert!(matches!(
        decode::validate_image_bytes(decode::SupportedImageFormat::Svg, huge_square_in),
        Err(decode::DecodeError::PixelCapExceeded { .. })
    ));

    let exact_in =
        br#"<svg xmlns="http://www.w3.org/2000/svg" width="85in" height="10in"><rect/></svg>"#;
    let exact_validated = decode::validate_image_bytes(decode::SupportedImageFormat::Svg, exact_in)
        .expect("85in x 10in is 8160x960 within caps");
    assert_eq!((exact_validated.width, exact_validated.height), (8160, 960));

    let huge_cm =
        br#"<svg xmlns="http://www.w3.org/2000/svg" width="300cm" height="10cm"><rect/></svg>"#;
    assert!(matches!(
        decode::validate_image_bytes(decode::SupportedImageFormat::Svg, huge_cm),
        Err(decode::DecodeError::DimensionCapExceeded { .. })
    ));

    let valid_4096 =
        br#"<svg xmlns="http://www.w3.org/2000/svg" width="4096" height="4096"><rect/></svg>"#;
    let validated = decode::validate_image_bytes(decode::SupportedImageFormat::Svg, valid_4096)
        .expect("4096x4096 SVG is within 32MP pixel cap");
    assert_eq!((validated.width, validated.height), (4096, 4096));

    let system_ui_and_w3c_doctype = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd">
<svg xmlns="http://www.w3.org/2000/svg" width="64" height="32">
  <text font-family="system-ui">Hello</text>
</svg>"#;
    let clean = sanitize::sanitize_svg(system_ui_and_w3c_doctype)
        .expect("standard W3C SVG 1.1 doctype + system-ui font should pass");
    assert_eq!((clean.width, clean.height), (Some(64), Some(32)));
    assert!(
        !std::str::from_utf8(&clean.bytes)
            .expect("utf8")
            .contains("<!DOCTYPE")
    );
}

#[test]
fn entity_normalization_is_linear_on_200k_ampersands() {
    let input = format!("{};", "&".repeat(200_000));
    let started = std::time::Instant::now();
    let normalized = sanitize::normalize_for_scheme_check(&input);
    let elapsed = started.elapsed();
    assert_eq!(normalized.len(), 200_001);
    assert!(
        elapsed < std::time::Duration::from_millis(500),
        "entity decode took {elapsed:?}, expected linear time"
    );
}

#[test]
fn mermaid_participant_declarations_do_not_leak_into_messages() {
    let src = "sequenceDiagram\nparticipant Alice\nparticipant Bob\nAlice->>Bob: Ping";
    let parsed = rich_text::parse_inert_mermaid(src).expect("valid sequence diagram");
    let rich_text::MermaidDiagram::Sequence {
        participants,
        messages,
    } = parsed
    else {
        panic!("expected sequence diagram");
    };
    assert_eq!(participants, vec!["Alice".to_owned(), "Bob".to_owned()]);
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].from, "Alice");
    assert_eq!(messages[0].to, "Bob");
    assert_eq!(messages[0].label, "Ping");
}

#[test]
fn non_image_clipboard_paths_are_ignored_without_error() {
    let temp = TempDir::new("non-image-clip");
    let txt = temp.path().join("notes.txt");
    std::fs::write(&txt, "plain text").expect("write txt");
    let mut paths = ExternalPaths::default();
    paths.0.push(txt);
    let item = ClipboardItem {
        entries: vec![ClipboardEntry::ExternalPaths(paths)],
    };
    assert!(IncomingAttachment::from_clipboard(item).is_empty());
}

#[test]
fn lightbox_pan_allows_panning_small_image_at_800_percent() {
    let mut lightbox = overlays::LightboxState::new(item("icon", 64, 64));
    lightbox.set_zoom(overlays::LIGHTBOX_MAX_ZOOM);
    lightbox.pan_by(10_000.0, 10_000.0);
    assert!(
        lightbox.pan_x > 256.0 && lightbox.pan_y > 256.0,
        "small image at 800% must pan across scaled on-screen extent, got ({}, {})",
        lightbox.pan_x,
        lightbox.pan_y
    );
}

#[gpui::test]
fn overlays_are_isolated_per_window_and_clipped_host_handles_scrim_and_close_clicks(
    cx: &mut TestAppContext,
) {
    use gpui::{
        Context, InteractiveElement as _, IntoElement, Modifiers, MouseButton, ParentElement as _,
        Render, StatefulInteractiveElement as _, Styled as _, VisualContext as _, Window, div,
        point, px, size,
    };

    struct ShellLikeHost {
        session: gpui::Entity<DesktopSession>,
        panel_clicks: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Render for ShellLikeHost {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let win_id = Some(window.window_handle().window_id());
            let overlay = self.session.update(cx, |_, cx| {
                overlays::render_active_media_overlay_for_window(win_id, 0.0, cx)
            });
            let panel_clicks = self.panel_clicks.clone();
            div()
                .flex()
                .flex_row()
                .size_full()
                .child(
                    div()
                        .relative()
                        .w(px(600.0))
                        .h_full()
                        .overflow_hidden()
                        .children(overlay),
                )
                .child(div().id("sibling-inline-panel").flex_1().h_full().on_click(
                    move |_, _, _| {
                        panel_clicks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    },
                ))
        }
    }

    let session = shadow_session(cx);
    let panel_clicks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let clicks_for_host = panel_clicks.clone();
    let session_for_host = session.clone();
    let (_host, vcx) = cx.add_window_view(move |_window, cx| {
        cx.observe(&session_for_host, |_, _, cx| cx.notify())
            .detach();
        ShellLikeHost {
            session: session_for_host,
            panel_clicks: clicks_for_host,
        }
    });
    let mut vcx = vcx.clone();
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    vcx.run_until_parked();

    let id_a = Some(vcx.window_handle().window_id());
    let win_b = cx.add_empty_window();
    let id_b = Some(win_b.window_handle().window_id());

    // Open overlay on window A: isolated from window B.
    vcx.update(|_, cx| {
        overlays::open_lightbox_for_window(id_a, item("win-a-shot", 800, 600), cx);
        assert!(overlays::is_media_overlay_open_for_window(id_a, cx));
        assert!(!overlays::is_media_overlay_open_for_window(id_b, cx));
        session.update(cx, |_, cx| cx.notify());
    });
    vcx.refresh().expect("refresh 1");
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        session.update(cx, |_, cx| cx.notify());
    });
    vcx.refresh().expect("refresh 2");
    vcx.run_until_parked();

    // Viewport must stay stable at 1440x900 (no self-shrinking feedback loop).
    let viewport = vcx.update(|_, cx| {
        cx.try_global::<overlays::ChatMediaOverlayState>()
            .and_then(|s| s.by_window.get(&id_a))
            .map(|e| e.viewport_size)
            .expect("viewport cached")
    });
    assert!(
        (viewport.0 - 1440.0).abs() < 1.0 && (viewport.1 - 900.0).abs() < 1.0,
        "expected stable 1440x900 viewport, got {viewport:?}"
    );

    // Clicking the scrim at (5, 5) closes the overlay.
    vcx.simulate_click(point(px(5.0), px(5.0)), Modifiers::default());
    vcx.run_until_parked();
    assert!(!vcx.update(|_, cx| overlays::is_media_overlay_open_for_window(id_a, cx)));

    // Re-open and click the close button on the right half (x > 600, over sibling panel).
    vcx.update(|_, cx| {
        overlays::open_lightbox_for_window(id_a, item("win-a-shot", 800, 600), cx);
        session.update(cx, |_, cx| cx.notify());
    });
    vcx.refresh().expect("refresh 3");
    vcx.run_until_parked();
    // Lightbox occupies [24..1416] x [24..876]; header height is 40px, close button is at far right (px(12) padding, 24px button -> center ~(1392, 44)).
    vcx.simulate_mouse_down(
        point(px(1392.0), px(44.0)),
        MouseButton::Left,
        Modifiers::default(),
    );
    vcx.simulate_mouse_up(
        point(px(1392.0), px(44.0)),
        MouseButton::Left,
        Modifiers::default(),
    );
    vcx.run_until_parked();
    assert!(
        !vcx.update(|_, cx| overlays::is_media_overlay_open_for_window(id_a, cx)),
        "close button on right half of clipped 600px host must close the overlay"
    );
    assert_eq!(
        panel_clicks.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "clicks on the overlay must not bleed through to the sibling panel underneath"
    );
}

#[test]
fn lightbox_pan_bounds_track_viewport_not_raw_image_pixels_f894() {
    let mut small = overlays::LightboxState::new(item("small", 400, 300));
    let mut huge = overlays::LightboxState::new(item("huge", 4000, 3000));

    small.pan_by(10_000.0, -10_000.0);
    huge.pan_by(10_000.0, -10_000.0);
    assert_eq!(
        (small.pan_x, small.pan_y),
        (0.0, 0.0),
        "at 100% fit zoom the whole image fits inside the stage so pan must clamp to zero"
    );
    assert_eq!(
        (huge.pan_x, huge.pan_y),
        (0.0, 0.0),
        "large image at 100% fit zoom must not allow panning off-screen by raw image pixels"
    );

    small.set_zoom(2.0);
    huge.set_zoom(2.0);
    small.pan_by(10_000.0, -10_000.0);
    huge.pan_by(10_000.0, -10_000.0);
    assert!(
        (small.pan_x - huge.pan_x).abs() < 0.01 && (small.pan_y - huge.pan_y).abs() < 0.01,
        "same aspect ratio at same zoom must share viewport-derived pan bounds: small=({}, {}) vs huge=({}, {})",
        small.pan_x,
        small.pan_y,
        huge.pan_x,
        huge.pan_y
    );
    assert!(small.pan_x > 0.0 && small.pan_y < 0.0);

    let prev_bounds = small.pan_bounds();
    small.set_viewport_size(2048.0, 1536.0);
    let larger_bounds = small.pan_bounds();
    assert!(
        larger_bounds.0 > prev_bounds.0 && larger_bounds.1 > prev_bounds.1,
        "proportionally larger viewport scales display dimensions and pan bounds: prev={prev_bounds:?} larger={larger_bounds:?}"
    );
    small.pan_by(10_000.0, 10_000.0);
    small.set_viewport_size(640.0, 480.0);
    let smaller_bounds = small.pan_bounds();
    assert!(
        small.pan_x.abs() <= smaller_bounds.0 + 1e-4
            && small.pan_y.abs() <= smaller_bounds.1 + 1e-4,
        "shrinking viewport must re-clamp pan to the smaller viewport bounds"
    );
}

#[gpui::test]
fn media_overlay_restores_prior_focus_on_close_f894(cx: &mut TestAppContext) {
    use gpui::{
        Context, FocusHandle, InteractiveElement as _, IntoElement, Keystroke, Modifiers,
        ParentElement as _, Render, Styled as _, VisualContext as _, Window, div, point, px, size,
    };

    struct FocusHost {
        session: gpui::Entity<DesktopSession>,
        composer_focus: FocusHandle,
    }

    impl Render for FocusHost {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let win_id = Some(window.window_handle().window_id());
            let overlay = self.session.update(cx, |_, cx| {
                overlays::render_active_media_overlay_for_window(win_id, 0.0, cx)
            });
            div()
                .relative()
                .size_full()
                .child(
                    div()
                        .id("focus-host-composer")
                        .track_focus(&self.composer_focus)
                        .size_full(),
                )
                .children(overlay)
        }
    }

    let session = shadow_session(cx);
    let session_for_host = session.clone();
    let (host, vcx) = cx.add_window_view(move |_window, cx| {
        cx.observe(&session_for_host, |_, _, cx| cx.notify())
            .detach();
        FocusHost {
            session: session_for_host,
            composer_focus: cx.focus_handle(),
        }
    });
    let mut vcx = vcx.clone();
    vcx.simulate_resize(size(px(1200.0), px(800.0)));
    vcx.run_until_parked();

    let win_id = Some(vcx.window_handle().window_id());
    let composer_focus = host.read_with(&vcx, |h, _| h.composer_focus.clone());

    vcx.update(|window, cx| {
        window.focus(&composer_focus, cx);
        assert!(composer_focus.is_focused(window));
        overlays::open_lightbox_for_window(win_id, item("focus-shot", 800, 600), cx);
        session.update(cx, |_, cx| cx.notify());
    });
    vcx.refresh().expect("refresh after open");
    vcx.run_until_parked();

    vcx.update(|window, _| {
        assert!(
            !composer_focus.is_focused(window),
            "lightbox must take focus while open"
        );
    });

    // Close via scrim click -> focus must return to composer.
    vcx.simulate_click(point(px(5.0), px(5.0)), Modifiers::default());
    vcx.run_until_parked();
    vcx.refresh().expect("refresh after scrim close");
    vcx.update(|window, cx| {
        assert!(!overlays::is_media_overlay_open_for_window(win_id, cx));
        assert!(
            composer_focus.is_focused(window),
            "closing lightbox via scrim must restore prior focus"
        );
    });

    // Re-open swipe diff and close via Escape -> focus must return to composer.
    vcx.update(|window, cx| {
        assert!(composer_focus.is_focused(window));
        overlays::open_swipe_diff_for_window(
            win_id,
            item("before", 400, 300),
            item("after", 400, 300),
            cx,
        );
        session.update(cx, |_, cx| cx.notify());
    });
    vcx.refresh().expect("refresh after swipe open");
    vcx.run_until_parked();
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    vcx.refresh().expect("refresh after escape close");
    vcx.update(|window, cx| {
        assert!(!overlays::is_media_overlay_open_for_window(win_id, cx));
        assert!(
            composer_focus.is_focused(window),
            "closing swipe diff via Escape must restore prior focus"
        );
    });
    let _ = Keystroke::parse("escape");
}

#[gpui::test]
fn workspace_link_root_does_not_blindly_pick_first_plan_worktree_f894(cx: &mut TestAppContext) {
    let session = shadow_session(cx);
    session.update(cx, |s, _| {
        let snap = Arc::make_mut(&mut s.snapshot);
        Arc::make_mut(&mut snap.plan_nodes).insert(
            "000-unrelated-lane".to_owned(),
            wire_v1::PlanNode {
                id: "000-unrelated-lane".to_owned(),
                owner: "agent-other-lane".to_owned(),
                worktree_ref: Some(wire_v1::Ref {
                    kind: "worktree".to_owned(),
                    id: "/tmp/unrelated-first-plan-worktree".to_owned(),
                    revision: 1,
                    environment_id: ENV_LOCAL.to_owned(),
                }),
                ..Default::default()
            },
        );
        s.inline_agent = None;
        s.selected_agent_id = None;
    });

    let root = cx.read(|cx| links::workspace_root_for_session(session.read(cx), cx));
    assert_ne!(
        root,
        Some(PathBuf::from("/tmp/unrelated-first-plan-worktree")),
        "workspace_root_for_session must not blindly pick the first plan node's worktree"
    );
}

enum UploadOutcome {
    Ok,
    Error(ClientError),
    Gated(Arc<tokio::sync::Notify>),
}

enum SendOutcome {
    Accepted,
    Rejected,
    Error(ClientError),
}

enum FetchOutcome {
    Bytes(Vec<u8>),
    Error(ClientError),
}

struct MediaInterceptState {
    uploads: Mutex<Vec<wire_v1::UploadArtifactRequest>>,
    upload_outcomes: Mutex<VecDeque<UploadOutcome>>,
    next_artifact_seq: AtomicU64,
    sends: Mutex<Vec<wire_v1::SendWithAttachmentsRequest>>,
    send_outcomes: Mutex<VecDeque<SendOutcome>>,
    staged_bodies: Mutex<HashMap<String, Vec<u8>>>,
    fetches: Mutex<Vec<wire_v1::FetchArtifactRequest>>,
    fetch_outcomes: Mutex<HashMap<String, VecDeque<FetchOutcome>>>,
    projects: Mutex<Option<Vec<wire_v1::Project>>>,
}

struct MediaInterceptClient {
    inner: Arc<dyn AkortClient>,
    state: Arc<MediaInterceptState>,
}

impl MediaInterceptClient {
    fn new(inner: Arc<dyn AkortClient>) -> Self {
        Self {
            inner,
            state: Arc::new(MediaInterceptState {
                uploads: Mutex::new(Vec::new()),
                upload_outcomes: Mutex::new(VecDeque::new()),
                next_artifact_seq: AtomicU64::new(1),
                sends: Mutex::new(Vec::new()),
                send_outcomes: Mutex::new(VecDeque::new()),
                staged_bodies: Mutex::new(HashMap::new()),
                fetches: Mutex::new(Vec::new()),
                fetch_outcomes: Mutex::new(HashMap::new()),
                projects: Mutex::new(None),
            }),
        }
    }

    fn queue_upload(&self, outcome: UploadOutcome) {
        self.state.upload_outcomes.lock().push_back(outcome);
    }

    fn queue_send(&self, outcome: SendOutcome) {
        self.state.send_outcomes.lock().push_back(outcome);
    }

    fn queue_fetch(&self, artifact_id: &str, outcome: FetchOutcome) {
        self.state
            .fetch_outcomes
            .lock()
            .entry(artifact_id.to_owned())
            .or_default()
            .push_back(outcome);
    }

    fn set_projects(&self, rows: Vec<wire_v1::Project>) {
        *self.state.projects.lock() = Some(rows);
    }

    fn uploads(&self) -> Vec<wire_v1::UploadArtifactRequest> {
        self.state.uploads.lock().clone()
    }

    fn sends(&self) -> Vec<wire_v1::SendWithAttachmentsRequest> {
        self.state.sends.lock().clone()
    }

    fn fetches(&self) -> Vec<wire_v1::FetchArtifactRequest> {
        self.state.fetches.lock().clone()
    }

    fn staged_body_for(&self, batch_id: &str) -> Option<String> {
        self.state
            .staged_bodies
            .lock()
            .get(batch_id)
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
    }
}

macro_rules! delegate_media_client {
    ($( $method:ident ( $req:ident ) -> $resp:ident ; )*) => {
        impl AkortClient for MediaInterceptClient {
            $(
                fn $method(&self, request: wire_v1::$req) -> Rpc<wire_v1::$resp> {
                    self.inner.$method(request)
                }
            )*

            fn sync_events(&self, outbound: ReceiverStream<wire_v1::ClientFrame>) -> Rpc<Inbound> {
                self.inner.sync_events(outbound)
            }

            fn list_projects(
                &self,
                request: wire_v1::ListProjectsRequest,
            ) -> Rpc<wire_v1::ListProjectsResponse> {
                if let Some(rows) = self.state.projects.lock().clone() {
                    return Box::pin(async move {
                        Ok(wire_v1::ListProjectsResponse {
                            rows,
                            ..Default::default()
                        })
                    });
                }
                self.inner.list_projects(request)
            }

            fn stage_batch(&self, request: wire_v1::StageBatchRequest) -> Rpc<wire_v1::Receipt> {
                self.state
                    .staged_bodies
                    .lock()
                    .entry(request.batch_id.clone())
                    .or_default()
                    .extend_from_slice(&request.chunk);
                self.inner.stage_batch(request)
            }

            fn upload_artifact(
                &self,
                request: wire_v1::UploadArtifactRequest,
            ) -> Rpc<wire_v1::UploadArtifactResponse> {
                self.state.uploads.lock().push(request.clone());
                let outcome = self
                    .state
                    .upload_outcomes
                    .lock()
                    .pop_front()
                    .unwrap_or(UploadOutcome::Ok);
                let seq = self.state.next_artifact_seq.fetch_add(1, Ordering::SeqCst);
                let size_bytes = request.data.len() as u64;
                Box::pin(async move {
                    match outcome {
                        UploadOutcome::Ok => Ok(wire_v1::UploadArtifactResponse {
                            artifact_ref: Some(wire_v1::Ref {
                                kind: "artifacts".to_owned(),
                                id: format!("art-uploaded-{seq}"),
                                revision: 1,
                                environment_id: ENV_LOCAL.to_owned(),
                            }),
                            sha256: format!("{seq:064x}"),
                            size_bytes,
                        }),
                        UploadOutcome::Error(err) => Err(err),
                        UploadOutcome::Gated(notify) => {
                            notify.notified().await;
                            Ok(wire_v1::UploadArtifactResponse {
                                artifact_ref: Some(wire_v1::Ref {
                                    kind: "artifacts".to_owned(),
                                    id: format!("art-gated-{seq}"),
                                    revision: 1,
                                    environment_id: ENV_LOCAL.to_owned(),
                                }),
                                sha256: format!("{seq:064x}"),
                                size_bytes,
                            })
                        }
                    }
                })
            }

            fn send_with_attachments(
                &self,
                request: wire_v1::SendWithAttachmentsRequest,
            ) -> Rpc<wire_v1::Receipt> {
                self.state.sends.lock().push(request);
                let outcome = self
                    .state
                    .send_outcomes
                    .lock()
                    .pop_front()
                    .unwrap_or(SendOutcome::Accepted);
                Box::pin(async move {
                    match outcome {
                        SendOutcome::Accepted => Ok(wire_v1::Receipt {
                            phase: Some(wire_v1::ReceiptPhase::Accepted as i32),
                            result: Some(wire_v1::Ref {
                                kind: "transcript".to_owned(),
                                id: "transcript-sent-1".to_owned(),
                                revision: 1,
                                environment_id: ENV_LOCAL.to_owned(),
                            }),
                            ..Default::default()
                        }),
                        SendOutcome::Rejected => Ok(wire_v1::Receipt {
                            phase: Some(wire_v1::ReceiptPhase::Rejected as i32),
                            issue: Some(wire_v1::Issue {
                                code: Some(wire_v1::IssueCode::GateBlocked as i32),
                                ..Default::default()
                            }),
                            ..Default::default()
                        }),
                        SendOutcome::Error(err) => Err(err),
                    }
                })
            }

            fn fetch_artifact(
                &self,
                request: wire_v1::FetchArtifactRequest,
            ) -> Rpc<ArtifactStream> {
                self.state.fetches.lock().push(request.clone());
                let outcome = self
                    .state
                    .fetch_outcomes
                    .lock()
                    .get_mut(&request.artifact_id)
                    .and_then(VecDeque::pop_front);
                let sha = request.expected_sha256.clone();
                Box::pin(async move {
                    match outcome {
                        Some(FetchOutcome::Bytes(bytes)) => {
                            let total = bytes.len() as u64;
                            Ok(Box::pin(tokio_stream::iter(vec![Ok(
                                wire_v1::ArtifactChunk {
                                    offset: 0,
                                    data: bytes,
                                    final_chunk: true,
                                    total_bytes: total,
                                    sha256: sha,
                                },
                            )])) as ArtifactStream)
                        }
                        Some(FetchOutcome::Error(err)) => Err(err),
                        None => Err(ClientError::Transport(
                            "no scripted fetch outcome".to_owned(),
                        )),
                    }
                })
            }

            fn shutdown(&self) {
                self.inner.shutdown();
            }
        }
    };
}

delegate_media_client! {
    list_imports(ListImportsRequest) -> ListImportsResponse;
    list_import_items(ListImportItemsRequest) -> ListImportItemsResponse;
    list_missions(ListMissionsRequest) -> ListMissionsResponse;
    list_waves(ListWavesRequest) -> ListWavesResponse;
    list_transcript(ListTranscriptRequest) -> ListTranscriptResponse;
    list_markers(ListMarkersRequest) -> ListMarkersResponse;
    list_queue(ListQueueRequest) -> ListQueueResponse;
    list_stages(ListStagesRequest) -> ListStagesResponse;
    list_checks(ListChecksRequest) -> ListChecksResponse;
    list_todos(ListTodosRequest) -> ListTodosResponse;
    list_requests(ListRequestsRequest) -> ListRequestsResponse;
    list_blockers(ListBlockersRequest) -> ListBlockersResponse;
    list_artifacts(ListArtifactsRequest) -> ListArtifactsResponse;
    list_chunks(ListChunksRequest) -> ListChunksResponse;
    list_thread_read_grants(ListThreadReadGrantsRequest) -> ListThreadReadGrantsResponse;
    get_receipt(ReceiptQuery) -> ReceiptLookup;
    create_project(CreateProjectRequest) -> Receipt;
    preview_import(PreviewImportRequest) -> Receipt;
    stage_import(StageImportRequest) -> Receipt;
    commit_import(CommitImportRequest) -> Receipt;
    cancel_import(CancelImportRequest) -> Receipt;
    remove_import(RemoveImportRequest) -> Receipt;
    create_mission(CreateMissionRequest) -> Receipt;
    archive_mission(ArchiveMissionRequest) -> Receipt;
    send(SendRequest) -> Receipt;
    queue(QueueRequest) -> Receipt;
    edit_queue(EditQueueRequest) -> Receipt;
    steer(SteerRequest) -> Receipt;
    answer_request(AnswerRequestRequest) -> Receipt;
    update_stage(UpdateStageRequest) -> Receipt;
    update_todo(UpdateTodoRequest) -> Receipt;
    ask_parent(AskParentRequest) -> Receipt;
    escalate(EscalateRequest) -> Receipt;
    set_permissions(SetPermissionsRequest) -> Receipt;
    create_thread_read_grant(CreateThreadReadGrantRequest) -> Receipt;
    revoke_thread_read_grant(RevokeThreadReadGrantRequest) -> Receipt;
    list_subtree(ListSubtreeRequest) -> ListSubtreeResponse;
    list_ancestors(ListAncestorsRequest) -> ListAncestorsResponse;
    list_folded_milestones(ListFoldedMilestonesRequest) -> ListFoldedMilestonesResponse;
    list_wave_members(ListWaveMembersRequest) -> ListWaveMembersResponse;
    list_watchers(ListWatchersRequest) -> ListWatchersResponse;
    list_watcher_runs(ListWatcherRunsRequest) -> ListWatcherRunsResponse;
    list_processes(ListProcessesRequest) -> ListProcessesResponse;
    list_logs(ListLogsRequest) -> ListLogsResponse;
    spawn(SpawnRequest) -> Receipt;
    stop_agent(StopAgentRequest) -> Receipt;
    stop_subtree(StopSubtreeRequest) -> Receipt;
    stop_all(StopAllRequest) -> Receipt;
    resume_agent(ResumeAgentRequest) -> Receipt;
    restart_agent(RestartAgentRequest) -> Receipt;
    pause_tree(PauseTreeRequest) -> Receipt;
    resume_tree(ResumeTreeRequest) -> Receipt;
    set_watcher(SetWatcherRequest) -> Receipt;
    kill_process(KillProcessRequest) -> Receipt;
    open_wave(OpenWaveRequest) -> Receipt;
    seal_wave(SealWaveRequest) -> Receipt;
    notify_watcher_parent(NotifyWatcherParentRequest) -> Receipt;
    list_recovery_batches(ListRecoveryBatchesRequest) -> ListRecoveryBatchesResponse;
    list_recovery_leads(ListRecoveryLeadsRequest) -> ListRecoveryLeadsResponse;
    resume_all(ResumeAllRequest) -> ResumeAllResponse;
    list_recovery_outcomes(ListRecoveryOutcomesRequest) -> ResumeAllResponse;
    list_nodes(ListNodesRequest) -> ListNodesResponse;
    list_edges(ListEdgesRequest) -> ListEdgesResponse;
    list_delta(ListDeltaRequest) -> ListDeltaResponse;
    list_findings(ListFindingsRequest) -> ListFindingsResponse;
    list_milestones(ListMilestonesRequest) -> ListMilestonesResponse;
    list_milestone_range(ListMilestoneRangeRequest) -> ListMilestoneRangeResponse;
    list_file_locks(ListFileLocksRequest) -> ListFileLocksResponse;
    list_contracts(ListContractsRequest) -> ListContractsResponse;
    list_landing_stages(ListLandingStagesRequest) -> ListLandingStagesResponse;
    get_lane_gate(Target) -> LaneGate;
    lane_inspect(Target) -> LaneInspection;
    get_scope(Target) -> LeadScope;
    check_scope_criteria(Target) -> ScopeCriteriaReport;
    edit_node(EditNodeRequest) -> Receipt;
    review_delta(ReviewDeltaRequest) -> Receipt;
    run_ready(RunReadyRequest) -> Receipt;
    grant_files(GrantFilesRequest) -> Receipt;
    release_files(ReleaseFilesRequest) -> Receipt;
    publish_contract(PublishContractRequest) -> Receipt;
    plan_verify_lane(PlanVerifyLaneRequest) -> Receipt;
    review_submit(ReviewSubmitRequest) -> Receipt;
    triage_finding(TriageFindingRequest) -> Receipt;
    update_finding(UpdateFindingRequest) -> Receipt;
    mark_done(MarkDoneRequest) -> Receipt;
    land_lane(LandLaneRequest) -> Receipt;
    retry_landing(RetryLandingRequest) -> Receipt;
    compact_plan(CompactPlanRequest) -> Receipt;
    update_scope(UpdateScopeRequest) -> Receipt;
    adopt_agent(AdoptAgentRequest) -> Receipt;
    attach_design(AttachDesignRequest) -> Receipt;
    get_design_gate(Target) -> DesignGate;
    approve_design(ApproveDesignRequest) -> Receipt;
    revise_design(ReviseDesignRequest) -> Receipt;
    waive_design_gate(WaiveDesignGateRequest) -> Receipt;
    list_prs(ListPrsRequest) -> ListPrsResponse;
    list_pr_checks(ListPrChecksRequest) -> ListPrChecksResponse;
    list_review_guide(ListReviewGuideRequest) -> ListReviewGuideResponse;
    list_threads(ListThreadsRequest) -> ListThreadsResponse;
    list_changes(ListChangesRequest) -> ListChangesResponse;
    list_hunks(ListHunksRequest) -> ListHunksResponse;
    link_pr(LinkPrRequest) -> Receipt;
    unlink_pr(UnlinkPrRequest) -> Receipt;
    watch_pr(WatchPrRequest) -> Receipt;
    generate_guide(GenerateGuideRequest) -> Receipt;
    reply(ReplyRequest) -> Receipt;
    resolve_thread(ResolveThreadRequest) -> Receipt;
    approve_pr(ApprovePrRequest) -> Receipt;
    withdraw_merge(WithdrawMergeRequest) -> Receipt;
    list_harnesses(ListHarnessesRequest) -> ListHarnessesResponse;
    list_models(ListModelsRequest) -> ListModelsResponse;
    list_pools(ListPoolsRequest) -> ListPoolsResponse;
    list_accounts(ListAccountsRequest) -> ListAccountsResponse;
    list_pins(ListPinsRequest) -> ListPinsResponse;
    list_quotas(ListQuotasRequest) -> ListQuotasResponse;
    list_usage(ListUsageRequest) -> ListUsageResponse;
    get_mission_roi_summary(Target) -> MissionRoiSummary;
    list_capabilities(ListCapabilitiesRequest) -> ListCapabilitiesResponse;
    list_policies(ListPoliciesRequest) -> ListPoliciesResponse;
    list_fallback_entries(ListFallbackEntriesRequest) -> ListFallbackEntriesResponse;
    list_route_history(ListRouteHistoryRequest) -> ListRouteHistoryResponse;
    list_roles(ListRolesRequest) -> ListRolesResponse;
    list_mcp_servers(ListMcpServersRequest) -> ListMcpServersResponse;
    register_harness(RegisterHarnessRequest) -> Receipt;
    discover_models(DiscoverModelsRequest) -> Receipt;
    connect_account(ConnectAccountRequest) -> Receipt;
    set_fallback_policy(SetFallbackPolicyRequest) -> Receipt;
    failback(FailbackRequest) -> Receipt;
    update_role(UpdateRoleRequest) -> Receipt;
    set_mcp_server(SetMcpServerRequest) -> Receipt;
    set_account_status(SetAccountStatusRequest) -> Receipt;
    set_agent_route(SetAgentRouteRequest) -> Receipt;
    get_model_approval_policy(GetModelApprovalPolicyRequest) -> ModelApprovalPolicy;
    set_model_approval_policy(SetModelApprovalPolicyRequest) -> Receipt;
    approve_model(ApproveModelRequest) -> Receipt;
    deny_model(DenyModelRequest) -> Receipt;
    list_account_sources(ListAccountSourcesRequest) -> ListAccountSourcesResponse;
    add_account_source(AddAccountSourceRequest) -> Receipt;
    update_account_source(UpdateAccountSourceRequest) -> Receipt;
    remove_account_source(RemoveAccountSourceRequest) -> Receipt;
    reorder_account_sources(ReorderAccountSourcesRequest) -> Receipt;
    list_environments(ListEnvironmentsRequest) -> ListEnvironmentsResponse;
    list_routes(ListRoutesRequest) -> ListRoutesResponse;
    list_devices(ListDevicesRequest) -> ListDevicesResponse;
    list_leases(ListLeasesRequest) -> ListLeasesResponse;
    list_waiters(ListWaitersRequest) -> ListWaitersResponse;
    list_host_receipts(ListHostReceiptsRequest) -> ListHostReceiptsResponse;
    list_handoffs(ListHandoffsRequest) -> ListHandoffsResponse;
    begin_pairing(BeginPairingRequest) -> Receipt;
    pair_device(PairDeviceRequest) -> Receipt;
    revoke_device(RevokeDeviceRequest) -> Receipt;
    link_environment(LinkEnvironmentRequest) -> Receipt;
    unlink_environment(UnlinkEnvironmentRequest) -> Receipt;
    dispatch_branch(DispatchBranchRequest) -> Receipt;
    handoff_mission(HandoffMissionRequest) -> Receipt;
    prepare_transfer(PrepareTransferRequest) -> Receipt;
    deliver_peer_message(DeliverPeerMessageRequest) -> Receipt;
    acquire_lease(AcquireLeaseRequest) -> Receipt;
    release_lease(ReleaseLeaseRequest) -> Receipt;
    cancel_wait(CancelWaitRequest) -> Receipt;
    force_release(ForceReleaseRequest) -> Receipt;
    declare_resource(DeclareResourceRequest) -> Receipt;
    search(SearchRequest) -> SearchResponse;
    list_tab_bindings(ListTabBindingsRequest) -> ListTabBindingsResponse;
    bind_tab(BindTabRequest) -> Receipt;
    unbind_tab(UnbindTabRequest) -> Receipt;
    invoke_browser_tool(BrowserToolRequest) -> BrowserToolResponse;
    mint_bridge_token(MintBridgeTokenRequest) -> MintBridgeTokenResponse;
    revoke_bridge_token(RevokeBridgeTokenRequest) -> Receipt;
    get_update_status(GetUpdateStatusRequest) -> UpdateStatus;
    check_for_update(CheckForUpdateRequest) -> Receipt;
    stage_update(StageUpdateRequest) -> Receipt;
    apply_update(ApplyUpdateRequest) -> Receipt;
    cancel_update(CancelUpdateRequest) -> Receipt;
    set_update_policy(SetUpdatePolicyRequest) -> Receipt;
}

fn intercepted_session(
    cx: &mut TestAppContext,
) -> (
    Arc<tokio::runtime::Runtime>,
    gpui::Entity<DesktopSession>,
    Arc<MediaInterceptClient>,
    AkortStore,
) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let (store, intercept, shadow, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let intercept = Arc::new(MediaInterceptClient::new(connected.client.clone()));
        let scope = DeviceScope {
            environment_id: ENV_LOCAL.to_owned(),
            principal_id: "owner-test".to_owned(),
            device_id: "desktop-local".to_owned(),
        };
        let store = AkortStore::new(intercept.clone(), scope);
        let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
        (store, intercept, connected.shadow, mission_id)
    });
    let session = cx.new(|cx| {
        DesktopSession::new(
            rt.clone(),
            store.clone(),
            shadow,
            "shadow-intercept",
            mission_id,
            false,
            cx,
        )
    });
    (rt, session, intercept, store)
}

fn drain_async(rt: &tokio::runtime::Runtime, cx: &mut TestAppContext) {
    for _ in 0..8 {
        rt.block_on(async {
            for _ in 0..4 {
                tokio::task::yield_now().await;
            }
        });
        cx.run_until_parked();
    }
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
    assert_eq!(sends.len(), 1, "must dispatch real SendWithAttachments");
    assert_eq!(sends[0].attachment_refs, uploaded_refs);
    let batch_id = sends[0]
        .send
        .as_ref()
        .and_then(|s| s.message_ref.as_ref())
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
            "staged chips clear once SendWithAttachments succeeds"
        );
        assert!(
            session.read(cx).thread_draft(&target.thread_id).is_empty(),
            "draft clears once SendWithAttachments succeeds"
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
            "rejected SendWithAttachments must preserve staged chips"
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

    // 3. Blank Enter whose SendWithAttachments got no reply keeps the attachment on the message shown as sent.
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

    // 4. Blank Enter when daemon accepts attachment-only SendWithAttachments dispatches real RPC and clears on receipt.
    intercept.queue_send(SendOutcome::Accepted);
    session.update(cx, |s, cx| {
        StagedComposerAttachment::submit_for_target(s, &target, "   ", cx);
    });
    drain_async(&rt, cx);
    let sends = intercept.sends();
    assert_eq!(sends.len(), 2);
    assert_eq!(sends[1].attachment_refs.len(), 1);
    let batch_id = sends[1]
        .send
        .as_ref()
        .and_then(|s| s.message_ref.as_ref())
        .map(|r| r.id.as_str())
        .expect("staged message_ref");
    assert_eq!(intercept.staged_body_for(batch_id).as_deref(), Some(""));
    assert!(
        cx.read(|cx| staged_attachments(&target.thread_id, cx).is_empty()),
        "the retry of an attachment-only message leaves no chip behind"
    );
    store.close();
}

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

#[gpui::test]
fn workspace_link_root_resolves_active_mission_project_root_via_list_projects_f894(
    cx: &mut TestAppContext,
) {
    let (rt, session, intercept, store) = intercepted_session(cx);
    intercept.set_projects(vec![wire_v1::Project {
        r#ref: Some(wire_v1::Ref {
            kind: "projects".to_owned(),
            id: PROJECT_ATLAS.to_owned(),
            revision: 1,
            environment_id: ENV_LOCAL.to_owned(),
        }),
        name: "Active Repo".to_owned(),
        workspace_ref: Some(wire_v1::Ref {
            kind: "local_repo".to_owned(),
            id: "/tmp/active-project-root".to_owned(),
            revision: 1,
            environment_id: ENV_LOCAL.to_owned(),
        }),
        ..Default::default()
    }]);

    session.update(cx, |s, cx| {
        let snap = Arc::make_mut(&mut s.snapshot);
        Arc::make_mut(&mut snap.plan_nodes).insert(
            "000-unrelated-lane".to_owned(),
            wire_v1::PlanNode {
                id: "000-unrelated-lane".to_owned(),
                owner: "agent-other-lane".to_owned(),
                worktree_ref: Some(wire_v1::Ref {
                    kind: "worktree".to_owned(),
                    id: "/tmp/unrelated-first-plan-worktree".to_owned(),
                    revision: 1,
                    environment_id: ENV_LOCAL.to_owned(),
                }),
                ..Default::default()
            },
        );
        links::ensure_project_roots_loaded(s, cx);
    });
    drain_async(&rt, cx);

    let resolved = cx.read(|cx| links::workspace_root_for_session(session.read(cx), cx));
    assert_eq!(
        resolved,
        Some(PathBuf::from("/tmp/active-project-root")),
        "relative links must resolve against the active mission's project root"
    );

    // When active project has no absolute root, active agent's own plan node worktree is used (not another lane's).
    cx.update(|cx| {
        links::cache_project_roots(ENV_LOCAL, &[], cx);
    });
    session.update(cx, |s, _| {
        let snap = Arc::make_mut(&mut s.snapshot);
        Arc::make_mut(&mut snap.plan_nodes).insert(
            "lane-active-agent".to_owned(),
            wire_v1::PlanNode {
                id: "lane-active-agent".to_owned(),
                owner: AGENT_MAP_VIEW.to_owned(),
                worktree_ref: Some(wire_v1::Ref {
                    kind: "worktree".to_owned(),
                    id: "/tmp/active-agent-worktree".to_owned(),
                    revision: 1,
                    environment_id: ENV_LOCAL.to_owned(),
                }),
                ..Default::default()
            },
        );
        s.selected_agent_id = Some(AGENT_MAP_VIEW.to_owned());
    });
    let agent_root = cx.read(|cx| links::workspace_root_for_session(session.read(cx), cx));
    assert_eq!(
        agent_root,
        Some(PathBuf::from("/tmp/active-agent-worktree")),
        "when project root is absent, active agent's own worktree is preferred over unrelated first plan node"
    );
    store.close();
}
