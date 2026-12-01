//! Tray icon pixels, decoded from the PNGs in `packaging/icons`.

use std::io::Cursor;

/// Color icon sizes for the Linux StatusNotifierItem (hosts pick the closest).
#[cfg(target_os = "linux")]
pub(crate) const LINUX_PNGS: [&[u8]; 3] = [
    include_bytes!("../../../../packaging/icons/tray/relay-tray-22.png"),
    include_bytes!(
        "../../../../packaging/icons/hicolor/32x32/apps/io.github.csemanpeter.Relay.png"
    ),
    include_bytes!(
        "../../../../packaging/icons/hicolor/48x48/apps/io.github.csemanpeter.Relay.png"
    ),
];

/// macOS menu bar template image (black with alpha), 44 px for @2x.
#[cfg(target_os = "macos")]
pub(crate) const MACOS_TEMPLATE_2X: &[u8] =
    include_bytes!("../../../../packaging/icons/tray/relay-tray-template@2x.png");

/// Windows fallback when the executable's icon resource cannot be loaded.
#[cfg(windows)]
pub(crate) const WINDOWS_PNG: &[u8] = include_bytes!(
    "../../../../packaging/icons/hicolor/32x32/apps/io.github.csemanpeter.Relay.png"
);

/// Straight RGBA pixels of a PNG.
pub(crate) struct Rgba {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) pixels: Vec<u8>,
}

/// Decode an 8-bit RGBA PNG.
pub(crate) fn decode_png(bytes: &[u8]) -> Result<Rgba, String> {
    let decoder = png::Decoder::new(Cursor::new(bytes));
    let mut reader = decoder.read_info().map_err(|error| error.to_string())?;
    let (color, depth) = reader.output_color_type();
    if color != png::ColorType::Rgba || depth != png::BitDepth::Eight {
        return Err(format!(
            "expected an 8-bit RGBA icon, got {color:?} {depth:?}"
        ));
    }
    let size = reader
        .output_buffer_size()
        .ok_or_else(|| "icon is too large".to_owned())?;
    let mut pixels = vec![0; size];
    let info = reader
        .next_frame(&mut pixels)
        .map_err(|error| error.to_string())?;
    pixels.truncate(info.buffer_size());
    Ok(Rgba {
        width: info.width,
        height: info.height,
        pixels,
    })
}

/// Reorder straight RGBA into the ARGB32 (network byte order) that
/// StatusNotifierItem pixmaps use.
#[cfg(target_os = "linux")]
pub(crate) fn rgba_to_argb(mut pixels: Vec<u8>) -> Vec<u8> {
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.rotate_right(1);
    }
    pixels
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn argb_puts_alpha_first() {
        assert_eq!(
            rgba_to_argb(vec![1, 2, 3, 4, 5, 6, 7, 8]),
            vec![4, 1, 2, 3, 8, 5, 6, 7]
        );
    }

    #[test]
    fn bundled_icons_decode_to_their_sizes() {
        let template = decode_png(include_bytes!(
            "../../../../packaging/icons/tray/relay-tray-template@2x.png"
        ))
        .expect("template decodes");
        assert_eq!((template.width, template.height), (44, 44));
        assert_eq!(template.pixels.len(), 44 * 44 * 4);
        // A template image is black: every pixel's color channels are zero.
        assert!(
            template
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| p[0] == 0 && p[1] == 0 && p[2] == 0)
        );
        assert!(
            template
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p[3] > 200)
        );

        let small = decode_png(include_bytes!(
            "../../../../packaging/icons/tray/relay-tray-22.png"
        ))
        .expect("22 px icon decodes");
        assert_eq!((small.width, small.height), (22, 22));
        let large = decode_png(include_bytes!(
            "../../../../packaging/icons/hicolor/48x48/apps/io.github.csemanpeter.Relay.png"
        ))
        .expect("48 px icon decodes");
        assert_eq!((large.width, large.height), (48, 48));
    }
}
