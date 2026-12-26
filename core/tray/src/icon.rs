/// `brand/app-icon.svg`, rendered with `rsvg-convert -w <size> -h <size>`.
const PNGS: [(u32, &[u8]); 8] = [
    (16, include_bytes!("../assets/icon-16.png")),
    (20, include_bytes!("../assets/icon-20.png")),
    (22, include_bytes!("../assets/icon-22.png")),
    (24, include_bytes!("../assets/icon-24.png")),
    (32, include_bytes!("../assets/icon-32.png")),
    (44, include_bytes!("../assets/icon-44.png")),
    (48, include_bytes!("../assets/icon-48.png")),
    (64, include_bytes!("../assets/icon-64.png")),
];

/// A square image, straight alpha, four bytes per pixel, top row first.
#[cfg(any(target_os = "linux", windows, test))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Rgba {
    pub(crate) size: u32,
    pub(crate) pixels: Vec<u8>,
}

#[cfg(any(target_os = "linux", windows, test))]
#[derive(Debug, thiserror::Error)]
pub(crate) enum IconError {
    #[error("the icon is not a readable PNG: {0}")]
    Decode(#[from] png::DecodingError),
    #[error("the icon is {width}x{height} {color:?} {depth:?}, not {size}x{size} RGBA8")]
    Format {
        size: u32,
        width: u32,
        height: u32,
        color: png::ColorType,
        depth: png::BitDepth,
    },
}

/// The premade PNG for `size` pixels: the smallest that is large enough, else the largest.
#[cfg(any(windows, target_os = "macos", test))]
pub(crate) fn png_for(size: u32) -> (u32, &'static [u8]) {
    let fitting = PNGS.iter().find(|(premade, _)| *premade >= size);
    *fitting.unwrap_or(&PNGS[PNGS.len() - 1])
}

/// The bitmap for `size` pixels, chosen as [`png_for`] does; the caller scales it if the sizes differ.
#[cfg(any(windows, test))]
pub(crate) fn bitmap_for(size: u32) -> Result<Rgba, IconError> {
    let (size, png) = png_for(size);
    decode(size, png)
}

/// Every premade size, smallest first.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn bitmaps() -> impl Iterator<Item = Result<Rgba, IconError>> {
    PNGS.iter().map(|(size, png)| decode(*size, png))
}

#[cfg(any(target_os = "linux", windows, test))]
fn decode(size: u32, png: &[u8]) -> Result<Rgba, IconError> {
    let mut reader = png::Decoder::new(std::io::Cursor::new(png)).read_info()?;
    let info = reader.info();
    let (width, height, color, depth) = (info.width, info.height, info.color_type, info.bit_depth);
    if (width, height, color, depth) != (size, size, png::ColorType::Rgba, png::BitDepth::Eight) {
        return Err(IconError::Format {
            size,
            width,
            height,
            color,
            depth,
        });
    }
    let mut pixels = vec![0; size as usize * size as usize * 4];
    reader.next_frame(&mut pixels)?;
    Ok(Rgba { size, pixels })
}

/// StatusNotifierItem pixmaps: ARGB32 in network byte order, straight alpha.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn argb32_be(image: &Rgba) -> Vec<u8> {
    per_pixel(image, |[r, g, b, a]| [a, r, g, b])
}

/// 32-bit Win32 bitmaps: BGRA in memory, colors multiplied by alpha.
#[cfg(any(windows, test))]
pub(crate) fn bgra_premultiplied(image: &Rgba) -> Vec<u8> {
    per_pixel(image, |[r, g, b, a]| {
        let scale = |color: u8| ((u16::from(color) * u16::from(a) + 127) / 255) as u8;
        [scale(b), scale(g), scale(r), a]
    })
}

#[cfg(any(target_os = "linux", windows, test))]
fn per_pixel(image: &Rgba, convert: impl Fn([u8; 4]) -> [u8; 4]) -> Vec<u8> {
    let (pixels, _) = image.pixels.as_chunks::<4>();
    pixels.iter().flat_map(|pixel| convert(*pixel)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn four_pixels() -> Rgba {
        Rgba {
            size: 2,
            #[rustfmt::skip]
            pixels: vec![
                0x11, 0x22, 0x33, 0xFF,
                0xFF, 0x80, 0x01, 0x80,
                0xFF, 0xFF, 0xFF, 0x00,
                0xC8, 0x64, 0x32, 0x01,
            ],
        }
    }

    #[test]
    fn the_notifier_pixmap_is_big_endian_argb_with_straight_alpha() {
        #[rustfmt::skip]
        let expected = [
            0xFF, 0x11, 0x22, 0x33,
            0x80, 0xFF, 0x80, 0x01,
            0x00, 0xFF, 0xFF, 0xFF,
            0x01, 0xC8, 0x64, 0x32,
        ];
        assert_eq!(argb32_be(&four_pixels()), expected);
    }

    #[test]
    fn the_win32_bitmap_is_bgra_with_premultiplied_alpha() {
        #[rustfmt::skip]
        let expected = [
            0x33, 0x22, 0x11, 0xFF,
            0x01, 0x40, 0x80, 0x80,
            0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x01, 0x01,
        ];
        assert_eq!(bgra_premultiplied(&four_pixels()), expected);
    }

    #[test]
    fn every_premade_icon_has_its_size_and_a_transparent_corner() {
        let bitmaps: Vec<Rgba> = bitmaps().map(Result::unwrap).collect();
        let sizes: Vec<u32> = bitmaps.iter().map(|image| image.size).collect();
        assert_eq!(sizes, [16, 20, 22, 24, 32, 44, 48, 64]);
        for image in bitmaps {
            let size = image.size as usize;
            assert_eq!(image.pixels.len(), size * size * 4);
            assert!(image.pixels[3] < 0x80, "{size}: the corner is not round");
            let center = size / 2 * size + size / 2;
            let [r, g, b, a] = image.pixels.as_chunks::<4>().0[center];
            assert!(
                r > g && g > b && a == 0xFF,
                "{size}: the center is not amber"
            );
            // The amber square covers a whole pixel only from here on.
            if size >= 32 {
                assert_eq!([r, g, b], [0xE5, 0xA9, 0x3B]);
            }
        }
    }

    #[test]
    fn a_size_in_between_takes_the_next_larger_icon() {
        for (asked, chosen) in [(1, 16), (16, 16), (17, 20), (40, 44), (64, 64), (256, 64)] {
            assert_eq!(png_for(asked).0, chosen);
            assert_eq!(bitmap_for(asked).unwrap().size, chosen);
        }
    }

    #[test]
    fn a_wrong_icon_is_an_error() {
        let (_, png) = PNGS[0];
        assert!(matches!(decode(17, png), Err(IconError::Format { .. })));
        assert!(matches!(decode(16, &png[..40]), Err(IconError::Decode(_))));
    }
}
