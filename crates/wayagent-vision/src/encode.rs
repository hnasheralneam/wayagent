use std::io::Cursor;

use anyhow::{anyhow, Context, Result};
use image::{ImageFormat as ImgFmt, RgbaImage};
use wayagent_proto::ImageFormat;

/// Encode an RGBA8888 buffer into PNG or WebP bytes.
pub fn encode_rgba(rgba: Vec<u8>, width: u32, height: u32, format: ImageFormat) -> Result<Vec<u8>> {
    if width == 0 || height == 0 {
        return Err(anyhow!("cannot encode empty image {width}x{height}"));
    }
    let img = RgbaImage::from_raw(width, height, rgba)
        .ok_or_else(|| anyhow!("RGBA buffer length mismatch for {width}x{height}"))?;

    let mut out = Cursor::new(Vec::new());
    let img_fmt = match format {
        ImageFormat::Png => ImgFmt::Png,
        ImageFormat::Webp => ImgFmt::WebP,
    };
    img.write_to(&mut out, img_fmt)
        .with_context(|| format!("encode {width}x{height} as {format:?}"))?;
    Ok(out.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_png_and_webp() {
        let rgba = vec![255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255];
        let png = encode_rgba(rgba.clone(), 2, 2, ImageFormat::Png).unwrap();
        assert!(png.starts_with(&[0x89, 0x50, 0x4E, 0x47]));

        let webp = encode_rgba(rgba, 2, 2, ImageFormat::Webp).unwrap();
        assert!(webp.starts_with(b"RIFF"));
        assert_eq!(&webp[8..12], b"WEBP");
    }

    #[test]
    fn encodes_odd_dimensions_and_rejects_invalid() {
        for (w, h) in [(1u32, 1u32), (3, 5), (17, 13)] {
            let rgba = vec![0x80u8; (w * h * 4) as usize];
            let png = encode_rgba(rgba.clone(), w, h, ImageFormat::Png).unwrap();
            assert!(png.starts_with(&[0x89, 0x50, 0x4E, 0x47]));
            let webp = encode_rgba(rgba, w, h, ImageFormat::Webp).unwrap();
            assert!(webp.starts_with(b"RIFF"));
            assert_eq!(&webp[8..12], b"WEBP");
        }
        assert!(encode_rgba(Vec::new(), 0, 10, ImageFormat::Png).is_err());
        assert!(encode_rgba(Vec::new(), 10, 0, ImageFormat::Webp).is_err());
        assert!(encode_rgba(vec![0u8; 12], 2, 2, ImageFormat::Png).is_err());
    }
}
