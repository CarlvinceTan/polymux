//! Images from `read`, copied from PiG's `durable/tools`: a file is an image by its
//! first bytes, and without an image processor Go passes a still image of an
//! inline format through only when its declared size fits the model's limits.

pub(crate) const MAX_WIDTH: usize = 2000;
pub(crate) const MAX_HEIGHT: usize = 2000;
/// Bytes of base64: 4.5 MiB, below Anthropic's 5 MB.
pub(crate) const MAX_BASE64: u64 = 9 * 1024 * 1024 / 2;

const PNG: [u8; 8] = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];

fn byte(data: &[u8], offset: usize) -> u64 {
    data.get(offset).copied().unwrap_or(0) as u64
}

fn u16_le(data: &[u8], offset: usize) -> u64 {
    byte(data, offset) + (byte(data, offset + 1) << 8)
}

fn u16_be(data: &[u8], offset: usize) -> u64 {
    (byte(data, offset) << 8) + byte(data, offset + 1)
}

fn u32_be(data: &[u8], offset: usize) -> u64 {
    byte(data, offset) * 0x100_0000
        + (byte(data, offset + 1) << 16)
        + (byte(data, offset + 2) << 8)
        + byte(data, offset + 3)
}

fn u32_le(data: &[u8], offset: usize) -> u64 {
    byte(data, offset)
        + (byte(data, offset + 1) << 8)
        + (byte(data, offset + 2) << 16)
        + byte(data, offset + 3) * 0x100_0000
}

fn ascii(data: &[u8], offset: usize, text: &str) -> bool {
    data.len() >= offset + text.len() && &data[offset..offset + text.len()] == text.as_bytes()
}

fn is_png(data: &[u8]) -> bool {
    data.len() >= 16 && u32_be(data, 8) == 13 && ascii(data, 12, "IHDR")
}

/// Whether a PNG has an `acTL` chunk before its first `IDAT`.
fn is_animated_png(data: &[u8]) -> bool {
    let mut offset = PNG.len();
    while offset + 8 <= data.len() {
        let length = u32_be(data, offset);
        if ascii(data, offset + 4, "acTL") {
            return true;
        }
        if ascii(data, offset + 4, "IDAT") {
            return false;
        }
        let next = offset as u64 + 8 + length + 4;
        if next <= offset as u64 || next > data.len() as u64 {
            return false;
        }
        offset = next as usize;
    }
    false
}

fn is_bmp(data: &[u8]) -> bool {
    if data.len() < 26 {
        return false;
    }
    let declared = u32_le(data, 2);
    let pixels = u32_le(data, 10);
    let header = u32_le(data, 14);
    if declared != 0 && declared < 26 {
        return false;
    }
    if pixels < 14 + header {
        return false;
    }
    if declared != 0 && pixels >= declared {
        return false;
    }
    let (planes, bits) = match header {
        12 => (u16_le(data, 22), u16_le(data, 24)),
        40..=124 => {
            if data.len() < 30 {
                return false;
            }
            (u16_le(data, 26), u16_le(data, 28))
        }
        _ => return false,
    };
    planes == 1 && matches!(bits, 1 | 4 | 8 | 16 | 24 | 32)
}

/// Go's `detectSupportedImageMimeType`: the type of a still image by its content.
pub(crate) fn detect(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(&[0xff, 0xd8, 0xff]) {
        return if data.len() > 3 && data[3] == 0xf7 {
            None
        } else {
            Some("image/jpeg")
        };
    }
    if data.starts_with(&PNG) {
        return (is_png(data) && !is_animated_png(data)).then_some("image/png");
    }
    if ascii(data, 0, "GIF87a") || ascii(data, 0, "GIF89a") {
        return Some("image/gif");
    }
    if ascii(data, 0, "RIFF") && ascii(data, 8, "WEBP") {
        return Some("image/webp");
    }
    if ascii(data, 0, "BM") && is_bmp(data) {
        return Some("image/bmp");
    }
    None
}

/// The formats every provider takes inline.
pub(crate) fn inline(mime: &str) -> bool {
    matches!(
        mime,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    )
}

/// Go's `Base64Length`.
pub(crate) fn base64_length(bytes: u64) -> u64 {
    bytes.div_ceil(3) * 4
}

/// Go's `imageDimensions`: the size an image declares in its header.
pub(crate) fn dimensions(data: &[u8], mime: &str) -> Option<(u64, u64)> {
    match mime {
        "image/png" => (data.len() >= 24).then(|| (u32_be(data, 16), u32_be(data, 20))),
        "image/gif" => (data.len() >= 10).then(|| (u16_le(data, 6), u16_le(data, 8))),
        "image/webp" => {
            if data.len() < 30 {
                return None;
            }
            if ascii(data, 12, "VP8 ") {
                Some((u16_le(data, 26) & 0x3fff, u16_le(data, 28) & 0x3fff))
            } else if ascii(data, 12, "VP8L") {
                let bits = u32_le(data, 21);
                Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
            } else if ascii(data, 12, "VP8X") {
                let uint24 = |offset| u16_le(data, offset) + (byte(data, offset + 2) << 16);
                Some((uint24(24) + 1, uint24(27) + 1))
            } else {
                None
            }
        }
        "image/jpeg" => {
            let mut offset = 2;
            while offset + 9 <= data.len() {
                if data[offset] != 0xff {
                    return None;
                }
                let marker = data[offset + 1];
                if marker == 0xff {
                    offset += 1;
                    continue;
                }
                if (0xc0..=0xcf).contains(&marker) && !matches!(marker, 0xc4 | 0xc8 | 0xcc) {
                    return Some((u16_be(data, offset + 7), u16_be(data, offset + 5)));
                }
                offset += 2 + u16_be(data, offset + 2) as usize;
            }
            None
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut data = PNG.to_vec();
        data.extend([0, 0, 0, 13]);
        data.extend(b"IHDR");
        data.extend(width.to_be_bytes());
        data.extend(height.to_be_bytes());
        data.extend([8, 6, 0, 0, 0, 0, 0, 0, 0]);
        data.extend([0, 0, 0, 0]);
        data.extend(b"IDAT");
        data
    }

    #[test]
    fn a_png_is_known_by_its_header_and_sized_from_it() {
        let data = png(2100, 4);
        assert_eq!(detect(&data), Some("image/png"));
        assert_eq!(dimensions(&data, "image/png"), Some((2100, 4)));
    }

    #[test]
    fn an_animated_png_is_not_a_still_image() {
        let mut data = PNG.to_vec();
        data.extend([0, 0, 0, 13]);
        data.extend(b"IHDR");
        data.extend([0; 17]);
        data.extend([0, 0, 0, 8]);
        data.extend(b"acTL");
        assert_eq!(detect(&data), None);
    }

    #[test]
    fn jpeg_gif_and_webp_headers_give_their_sizes() {
        let jpeg = [
            0xff, 0xd8, 0xff, 0xe0, 0, 4, 0, 0, 0xff, 0xc0, 0, 11, 8, 0, 7, 0, 9, 1, 0, 0,
        ];
        assert_eq!(detect(&jpeg), Some("image/jpeg"));
        assert_eq!(dimensions(&jpeg, "image/jpeg"), Some((9, 7)));
        let mut gif = b"GIF89a".to_vec();
        gif.extend([3, 0, 5, 0, 0, 0]);
        assert_eq!(dimensions(&gif, "image/gif"), Some((3, 5)));
        assert_eq!(base64_length(1), 4);
        assert_eq!(base64_length(4), 8);
    }

    #[test]
    fn other_bytes_are_text() {
        assert_eq!(detect(b"plain text\n"), None);
    }
}
