use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use akort_client::shadow::atlas::{
    AGENT_COORDINATOR, AGENT_MAP_VIEW, ENV_LOCAL, MISSION_LIVE, THREAD_COORDINATOR,
};
use akort_client::{AkortStore, BackendMode, ClientError, DeviceScope, connect};
use akort_gpui::session::{DesktopSession, bootstrap_store};
use akort_gpui::v1 as wire_v1;
use akort_gpui::views::agent_chat::{
    self, decode, links, media, overlays, rich_text, sanitize, stage_clipboard_item,
    stage_dropped_paths, stage_pasted_image, staged_attachments,
};
use akort_gpui::views::coordinator::resolve_composer_target;
use gpui::{
    AppContext as _, ClipboardEntry, ClipboardItem, ExternalPaths, Image, ImageFormat,
    TestAppContext,
};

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

    let bridge_cases: [(&[u8], &str); 6] = [
        (br#"<svg><a href="akort://open">x</a></svg>"#, "akort://"),
        (br#"<svg><a href="t3://open">x</a></svg>"#, "t3://"),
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
    lightbox.pan_by(10_000.0, -10_000.0);
    assert_eq!((lightbox.pan_x, lightbox.pan_y), (240.0, -180.0));
    lightbox.pan_by(f32::NAN, 0.0);
    assert_eq!(lightbox.pan_x, 240.0);
    assert!(lightbox.pan_x.abs() <= 240.0 && lightbox.pan_y.abs() <= 180.0);

    lightbox.reset();
    lightbox.drag_to(50.0, 50.0);
    assert_eq!((lightbox.pan_x, lightbox.pan_y), (0.0, 0.0));
    lightbox.begin_drag(100.0, 100.0);
    lightbox.drag_to(110.0, 90.0);
    assert_eq!((lightbox.pan_x, lightbox.pan_y), (10.0, -10.0));
    lightbox.drag_to(f32::NAN, 0.0);
    assert_eq!(lightbox.pan_x, 10.0);
    lightbox.drag_to(99_999.0, -99_999.0);
    assert_eq!((lightbox.pan_x, lightbox.pan_y), (240.0, -180.0));
    lightbox.end_drag();
    assert!(!lightbox.dragging);
    lightbox.drag_to(0.0, 0.0);
    assert_eq!(lightbox.pan_x, 240.0);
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
        assert_eq!(
            stage_clipboard_item("thread-paste", &clipboard_svg, cx).expect("svg staged"),
            1
        );
        let list = staged_attachments("thread-paste", cx);
        assert_eq!(list.len(), 2);
        assert_eq!(list[1].format, decode::SupportedImageFormat::Svg);
        assert_eq!((list[1].width, list[1].height), (32, 24));

        let plain = ClipboardItem::new_string("just text".to_owned());
        assert_eq!(
            stage_clipboard_item("thread-paste", &plain, cx).expect("plain text ignored"),
            0
        );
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

    cx.update(|cx| {
        let staged = stage_dropped_paths("thread-drop", &[ok_png.clone(), ok_svg.clone()], cx)
            .expect("valid drops staged");
        assert_eq!(staged, 2);
        let list = staged_attachments("thread-drop", cx);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].name, "ok.png");
        assert_eq!(list[1].name, "ok.svg");
        agent_chat::clear_staged_attachments("thread-drop", cx);

        assert_eq!(
            stage_dropped_paths("thread-drop", &[bad_svg], cx),
            Err(decode::DecodeError::SanitizeDenied(
                sanitize::SanitizeViolation::ScriptElement
            ))
        );
        assert!(matches!(
            stage_dropped_paths("thread-drop", &[oversized_png], cx),
            Err(decode::DecodeError::ByteCapExceeded { .. })
        ));
        assert_eq!(
            stage_dropped_paths("thread-drop", &[temp.path().to_path_buf()], cx)
                .expect("dirs ignored"),
            0
        );

        let mut paths = ExternalPaths::default();
        paths.0.push(ok_png);
        let item = ClipboardItem {
            entries: vec![ClipboardEntry::ExternalPaths(paths)],
        };
        assert_eq!(
            stage_clipboard_item("thread-drop-clip", &item, cx).expect("path clipboard staged"),
            1
        );
        assert_eq!(staged_attachments("thread-drop-clip", cx).len(), 1);
        agent_chat::clear_staged_attachments("thread-drop-clip", cx);
    });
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

#[gpui::test]
fn non_image_clipboard_paths_are_ignored_without_error(cx: &mut TestAppContext) {
    let temp = TempDir::new("non-image-clip");
    let txt = temp.path().join("notes.txt");
    std::fs::write(&txt, "plain text").expect("write txt");
    let mut paths = ExternalPaths::default();
    paths.0.push(txt);
    let item = ClipboardItem {
        entries: vec![ClipboardEntry::ExternalPaths(paths)],
    };
    cx.update(|cx| {
        let count = stage_clipboard_item("thread-non-img", &item, cx)
            .expect("non-image clipboard paths must be ignored, not rejected");
        assert_eq!(count, 0);
        assert!(staged_attachments("thread-non-img", cx).is_empty());
    });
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
