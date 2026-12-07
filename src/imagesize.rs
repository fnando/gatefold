//! Pixel dimensions of a JPEG or PNG, read from its headers (as lofty does for
//! FLAC picture blocks): enough to tell a 600px cover from a 1500px one without
//! decoding either.

use lofty::picture::PictureInformation;

/// `(width, height)` of a JPEG or PNG, `None` for anything else (or a
/// truncated file).
pub fn dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    PictureInformation::from_png(bytes)
        .or_else(|_| PictureInformation::from_jpeg(bytes))
        .ok()
        .map(|info| (info.width, info.height))
        .filter(|&(width, height)| width > 0 && height > 0)
}

/// The larger side of a JPEG or PNG: what "a 1500px cover" means for one that
/// isn't square.
pub fn largest_side(bytes: &[u8]) -> Option<u32> {
    dimensions(bytes).map(|(w, h)| w.max(h))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/").to_string() + name)
            .unwrap()
    }

    #[test]
    fn reads_the_fixtures() {
        let jpg = fixture("sample.jpg");
        let png = fixture("sample.png");
        assert!(
            dimensions(&jpg).is_some_and(|(w, h)| w > 0 && h > 0),
            "{:?}",
            dimensions(&jpg)
        );
        assert!(
            dimensions(&png).is_some_and(|(w, h)| w > 0 && h > 0),
            "{:?}",
            dimensions(&png)
        );
    }

    #[test]
    fn reads_a_handmade_jpeg_header() {
        // SOI, APP0 (empty), SOF0 with height 480 and width 640.
        let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x02];
        bytes.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 0x08, 0x01, 0xE0, 0x02, 0x80, 0x03]);
        assert_eq!(dimensions(&bytes), Some((640, 480)));
        assert_eq!(largest_side(&bytes), Some(640));
        // Truncated before the frame header.
        assert_eq!(dimensions(&bytes[..6]), None);
    }

    #[test]
    fn reads_a_handmade_png_header() {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(&[0, 0, 0, 13]);
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&1500u32.to_be_bytes());
        bytes.extend_from_slice(&1200u32.to_be_bytes());
        bytes.extend_from_slice(&[8, 2, 0, 0, 0]);
        assert_eq!(dimensions(&bytes), Some((1500, 1200)));
        assert_eq!(largest_side(&bytes), Some(1500));
    }

    #[test]
    fn rejects_other_data() {
        assert_eq!(dimensions(b""), None);
        assert_eq!(dimensions(b"GIF89a"), None);
        assert_eq!(dimensions(&[0xFF, 0xD8, 0xFF, 0xD9]), None);
    }
}
