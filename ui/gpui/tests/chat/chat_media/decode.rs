use akort_client::ClientError;
use akort_gpui::v1 as wire_v1;
use akort_gpui::views::agent_chat::media;
use akort_ui_kit::images::{decode, sanitize};
use gpui::TestAppContext;

use super::{PNG_4X3, SAFE_SVG, mk_png, mk_vp8x};

const PNG_1X1: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0,
    0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 240, 31, 0,
    5, 0, 1, 255, 137, 153, 61, 29, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

fn mk_jpeg(width: u16, height: u16) -> Vec<u8> {
    let mut out = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00];
    out.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 0x08]);
    out.extend_from_slice(&height.to_be_bytes());
    out.extend_from_slice(&width.to_be_bytes());
    out.extend_from_slice(&[0x03, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1, 0xFF, 0xD9]);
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
