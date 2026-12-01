//! HEIC 魔数嗅探与 JPEG 转码。

use heic_rs::PixelLayout;

/// 长边上限：视觉模型看细节够用，且把 9MB HEIC 压到 ~256KB。
pub const MAX_EDGE: u32 = 2048;

const HEIC_BRANDS: &[&[u8]] = &[
    b"heic", b"heix", b"hevc", b"hevx", b"heim", b"heis", b"hevm", b"hevs", b"mif1", b"msf1",
];

/// 魔数判定：偏移 [4..8] == b"ftyp" 且 [8..12] 是 HEIC 品牌。
pub fn is_heic(bytes: &[u8]) -> bool {
    if bytes.len() < 12 || &bytes[4..8] != b"ftyp" {
        return false;
    }
    HEIC_BRANDS.iter().any(|brand| *brand == &bytes[8..12])
}

/// HEIC → JPEG（缩到长边 <= MAX_EDGE）。
pub fn to_jpeg(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let decoded = heic_rs::decode(bytes, &heic_rs::DecodeOptions::default())
        .map_err(|e| format!("HEIC 解码失败：{e}"))?;
    let rgb = to_rgb_image(decoded.layout, decoded.width, decoded.height, decoded.data)?;

    let fitted = fit_within(rgb, MAX_EDGE);
    let mut out = Vec::new();
    fitted
        .write_to(
            &mut std::io::Cursor::new(&mut out),
            image::ImageFormat::Jpeg,
        )
        .map_err(|e| format!("JPEG 编码失败：{e}"))?;
    Ok(out)
}

/// 只在超出上限时缩放；小图原样返回，不放大。
fn fit_within(img: image::RgbImage, max_edge: u32) -> image::DynamicImage {
    if img.width() <= max_edge && img.height() <= max_edge {
        return image::DynamicImage::ImageRgb8(img);
    }
    image::DynamicImage::ImageRgb8(img).thumbnail(max_edge, max_edge)
}

fn to_rgb_image(
    layout: PixelLayout,
    width: u32,
    height: u32,
    data: Vec<u8>,
) -> Result<image::RgbImage, String> {
    let mismatch = || pixels_mismatch(width, height, layout);
    match layout {
        PixelLayout::Rgb8 => image::RgbImage::from_raw(width, height, data).ok_or_else(mismatch),
        PixelLayout::Rgba8 => {
            let rgba = image::RgbaImage::from_raw(width, height, data).ok_or_else(mismatch)?;
            Ok(image::DynamicImage::ImageRgba8(rgba).to_rgb8())
        }
        PixelLayout::Bgr8 => {
            let mut data = data;
            for px in data.as_chunks_mut::<3>().0 {
                px.swap(0, 2);
            }
            image::RgbImage::from_raw(width, height, data).ok_or_else(mismatch)
        }
        PixelLayout::Bgra8 => {
            let mut data = data;
            for px in data.as_chunks_mut::<4>().0 {
                px.swap(0, 2);
            }
            let rgba = image::RgbaImage::from_raw(width, height, data).ok_or_else(mismatch)?;
            Ok(image::DynamicImage::ImageRgba8(rgba).to_rgb8())
        }
        PixelLayout::Gray8 => {
            if data.len() != pixel_count(width, height) {
                return Err(mismatch());
            }
            let rgb = data.iter().flat_map(|&v| [v; 3]).collect();
            image::RgbImage::from_raw(width, height, rgb).ok_or_else(mismatch)
        }
        PixelLayout::Rgb16 => {
            let narrowed = narrow_16(&data, 3).ok_or_else(mismatch)?;
            image::RgbImage::from_raw(width, height, narrowed).ok_or_else(mismatch)
        }
        PixelLayout::Rgba16 => {
            let narrowed = narrow_16(&data, 4).ok_or_else(mismatch)?;
            let rgba = image::RgbaImage::from_raw(width, height, narrowed).ok_or_else(mismatch)?;
            Ok(image::DynamicImage::ImageRgba8(rgba).to_rgb8())
        }
    }
}

/// 16bit 本机字节序样本取高字节，按 `channels` 保留通道。
fn narrow_16(data: &[u8], channels: usize) -> Option<Vec<u8>> {
    let stride = channels * 2;
    if !data.len().is_multiple_of(stride) {
        return None;
    }
    let mut out = Vec::with_capacity(data.len() / 2);
    for px in data.chunks_exact(stride) {
        for c in 0..channels {
            out.push((u16::from_ne_bytes([px[c * 2], px[c * 2 + 1]]) >> 8) as u8);
        }
    }
    Some(out)
}

fn pixel_count(width: u32, height: u32) -> usize {
    width as usize * height as usize
}

fn pixels_mismatch(width: u32, height: u32, layout: PixelLayout) -> String {
    format!("HEIC 像素数与尺寸不符：{width}x{height} {layout:?}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ftyp(brand: &[u8; 4]) -> Vec<u8> {
        let mut buf = vec![0, 0, 0, 24];
        buf.extend_from_slice(b"ftyp");
        buf.extend_from_slice(brand);
        buf.extend_from_slice(&[0, 0, 0, 0]);
        buf
    }

    #[test]
    fn is_heic_detects_heic_brand() {
        let mut buf = vec![0, 0, 0, 24];
        buf.extend_from_slice(b"ftyp");
        buf.extend_from_slice(b"heic");
        buf.extend_from_slice(&[0, 0, 0, 0]);
        assert!(is_heic(&buf));
    }

    #[test]
    fn is_heic_detects_other_brands() {
        for brand in [
            b"heix", b"hevc", b"hevx", b"heim", b"heis", b"hevm", b"hevs", b"mif1", b"msf1",
        ] {
            assert!(is_heic(&ftyp(brand)), "{:?}", std::str::from_utf8(brand));
        }
    }

    #[test]
    fn is_heic_rejects_non_ftyp() {
        let mut buf = ftyp(b"heic");
        buf[4..8].copy_from_slice(b"mif2");
        assert!(!is_heic(&buf));
    }

    #[test]
    fn is_heic_rejects_unknown_brand() {
        assert!(!is_heic(&ftyp(b"avif")));
    }

    #[test]
    fn is_heic_short_input_does_not_panic() {
        for len in [0usize, 1, 4, 11] {
            assert!(!is_heic(&vec![0u8; len]), "{len}");
        }
    }

    #[test]
    fn is_heic_rejects_png() {
        let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR\x00\x00\x00\x01";
        assert!(!is_heic(png));
    }

    #[test]
    fn to_jpeg_rejects_garbage() {
        let got = to_jpeg(&[0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46]);
        assert!(got.is_err(), "{got:?}");
    }

    #[test]
    fn to_jpeg_rejects_truncated_heic() {
        let mut buf = ftyp(b"heic");
        buf.extend_from_slice(&[0x01, 0x02, 0x03, 0x04, 0x05]);
        let got = to_jpeg(&buf);
        assert!(got.is_err(), "{got:?}");
    }

    #[test]
    fn to_rgb_image_bgr8_swaps_red_and_blue() {
        let bgr = vec![10, 20, 200, 30, 40, 250];
        let img = to_rgb_image(PixelLayout::Bgr8, 2, 1, bgr).expect("尺寸合法");
        assert_eq!(img.into_raw(), vec![200, 20, 10, 250, 40, 30]);
    }

    #[test]
    fn to_rgb_image_bgra8_swaps_and_drops_alpha() {
        let bgra = vec![10, 20, 200, 7];
        let img = to_rgb_image(PixelLayout::Bgra8, 1, 1, bgra).expect("尺寸合法");
        assert_eq!(img.into_raw(), vec![200, 20, 10]);
    }

    #[test]
    fn to_rgb_image_rgba8_drops_alpha() {
        let img = to_rgb_image(PixelLayout::Rgba8, 1, 1, vec![1, 2, 3, 4]).expect("尺寸合法");
        assert_eq!(img.into_raw(), vec![1, 2, 3]);
    }

    #[test]
    fn to_rgb_image_gray8_expands_channels() {
        let img = to_rgb_image(PixelLayout::Gray8, 2, 1, vec![5, 9]).expect("尺寸合法");
        assert_eq!(img.into_raw(), vec![5, 5, 5, 9, 9, 9]);
    }

    #[test]
    fn to_rgb_image_rgb16_takes_high_byte() {
        let data: Vec<u8> = [0x1234u16, 0x5678, 0x9abcu16]
            .iter()
            .flat_map(|v| v.to_ne_bytes())
            .collect();
        let img = to_rgb_image(PixelLayout::Rgb16, 1, 1, data).expect("尺寸合法");
        assert_eq!(img.into_raw(), vec![0x12, 0x56, 0x9a]);
    }

    #[test]
    fn to_rgb_image_rgba16_takes_high_byte_and_drops_alpha() {
        let data: Vec<u8> = [0x1234u16, 0x5678, 0x9abc, 0xdef0u16]
            .iter()
            .flat_map(|v| v.to_ne_bytes())
            .collect();
        let img = to_rgb_image(PixelLayout::Rgba16, 1, 1, data).expect("尺寸合法");
        assert_eq!(img.into_raw(), vec![0x12, 0x56, 0x9a]);
    }

    #[test]
    fn to_rgb_image_rejects_size_mismatch() {
        for layout in [PixelLayout::Rgb8, PixelLayout::Bgr8, PixelLayout::Gray8] {
            let got = to_rgb_image(layout, 2, 2, vec![0u8; 3]);
            assert!(got.is_err(), "{layout:?}");
        }
        assert!(to_rgb_image(PixelLayout::Rgb16, 1, 1, vec![0u8; 5]).is_err());
        assert!(to_rgb_image(PixelLayout::Rgba16, 1, 1, vec![0u8; 7]).is_err());
    }

    #[test]
    fn fit_within_keeps_small_image() {
        let small = image::RgbImage::new(16, 16);
        let got = fit_within(small, MAX_EDGE);
        assert_eq!((got.width(), got.height()), (16, 16));
    }

    #[test]
    fn fit_within_shrinks_large_image_keeping_aspect() {
        let large = image::RgbImage::new(3000, 2000);
        let got = fit_within(large, MAX_EDGE);
        assert_eq!((got.width(), got.height()), (2048, 1365));
    }

    #[test]
    fn to_jpeg_does_not_upscale_small_image() {
        let img =
            to_rgb_image(PixelLayout::Rgb8, 16, 16, vec![0x80; 16 * 16 * 3]).expect("尺寸合法");
        let mut out = Vec::new();
        fit_within(img, MAX_EDGE)
            .write_to(
                &mut std::io::Cursor::new(&mut out),
                image::ImageFormat::Jpeg,
            )
            .expect("编码成功");
        let decoded =
            image::load_from_memory_with_format(&out, image::ImageFormat::Jpeg).expect("回读成功");
        assert_eq!((decoded.width(), decoded.height()), (16, 16));
        assert!(decoded.width() <= 16 && decoded.height() <= 16);
    }
}
