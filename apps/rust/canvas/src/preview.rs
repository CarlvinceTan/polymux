use crate::scan::expand_home;
use image::{ExtendedColorType, GenericImageView, ImageReader, codecs::jpeg::JpegEncoder};
use std::fs;
use std::path::Path;

pub(crate) fn thumbnail(path: &str) -> Option<Vec<u8>> {
    let expanded = expand_home(path, false);
    let path = Path::new(&expanded);
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    if !matches!(extension.as_str(), "png" | "jpg" | "jpeg" | "gif") || !path.is_absolute() {
        return None;
    }
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > 40 << 20 {
        return None;
    }
    let source = ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?
        .decode()
        .ok()?;
    let (width, height) = source.dimensions();
    let scale = width.max(height).div_ceil(481).max(1);
    // Go picks the first scale whose integer quotient is at most 480.
    let scale = if width.max(height) / scale > 480 {
        scale + 1
    } else {
        scale
    };
    let (small_width, small_height) = (width / scale, height / scale);
    if small_width == 0 || small_height == 0 {
        return None;
    }
    let mut rgb = Vec::with_capacity((small_width * small_height * 3) as usize);
    for y in 0..small_height {
        for x in 0..small_width {
            let [r, g, b, alpha] = source
                .get_pixel(x * scale + scale / 2, y * scale + scale / 2)
                .0;
            rgb.extend([r, g, b].map(|value| (u16::from(value) * u16::from(alpha) / 255) as u8));
        }
    }
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, 82)
        .encode(&rgb, small_width, small_height, ExtendedColorType::Rgb8)
        .ok()?;
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumbnails_shrink_and_refuse_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let picture = dir.path().join("frame.png");
        let image = image::RgbaImage::from_fn(1600, 900, |x, y| {
            image::Rgba([(x % 256) as u8, (y % 256) as u8, 40, 255])
        });
        image.save(&picture).unwrap();
        let data = thumbnail(picture.to_str().unwrap()).unwrap();
        let small = image::load_from_memory(&data).unwrap();
        assert!(small.width().max(small.height()) <= 480);
        assert!(small.width() >= 240);

        let text = dir.path().join("notes.txt");
        std::fs::write(&text, "private").unwrap();
        for path in [
            text.to_str().unwrap(),
            "frame.png",
            dir.path().join("missing.png").to_str().unwrap(),
        ] {
            assert!(thumbnail(path).is_none(), "{path}");
        }
    }
}
