//! Content-type bucket detection. Header is the primary signal; magic bytes
//! confirm or override (servers lie about binary blobs as
//! `application/octet-stream`).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bucket {
    Image,
    Pdf,
    Audio,
    Video,
    Text,
}

impl Bucket {
    /// The dashboard's byte cap for this bucket.
    pub fn cap(self, media: &crate::settings::ai::AiMedia) -> bytesize::ByteSize {
        match self {
            Bucket::Image => media.max_image_size,
            Bucket::Pdf => media.max_pdf_size,
            Bucket::Audio => media.max_audio_size,
            Bucket::Video => media.max_video_size,
            Bucket::Text => media.max_text_size,
        }
    }
}

/// Best-effort bucket selection using `Content-Type` header first, then magic
/// bytes from `infer`. Returns `None` if neither maps to a supported bucket.
pub fn detect(content_type_header: &str, leading_bytes: &[u8]) -> Option<Bucket> {
    let media_type = content_type_header
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    if let Some(b) = bucket_from_media_type(&media_type) {
        return Some(b);
    }

    let kind = infer::get(leading_bytes)?;
    bucket_from_media_type(kind.mime_type())
}

/// The type of an image that every supported provider can show to a model:
/// PNG, JPEG or WebP, by its bytes alone. `None` for the rest: Gemini takes no
/// GIF, and of an animation a model sees one frame at most.
pub fn viewable_image_type(bytes: &[u8]) -> Option<&'static str> {
    let mime = infer::get(bytes)?.mime_type();
    let still = match mime {
        "image/jpeg" => true,
        // An animated PNG has an `acTL` chunk before its image data.
        "image/png" => {
            let mut names = bytes.windows(4).filter(|w| *w == b"acTL" || *w == b"IDAT");
            names.next().is_none_or(|name| name == b"IDAT")
        }
        // The animation flag of an extended header.
        "image/webp" => {
            bytes.get(12..16) != Some(b"VP8X")
                || bytes.get(20).is_none_or(|flags| flags & 0x02 == 0)
        }
        _ => false,
    };
    still.then_some(mime)
}

fn bucket_from_media_type(mime: &str) -> Option<Bucket> {
    match mime {
        "image/png" | "image/jpeg" | "image/jpg" | "image/webp" | "image/gif" => {
            Some(Bucket::Image)
        }
        "application/pdf" => Some(Bucket::Pdf),
        m if m.starts_with("audio/") => Some(Bucket::Audio),
        m if m.starts_with("video/") => Some(Bucket::Video),
        "text/html"
        | "application/xhtml+xml"
        | "application/xml"
        | "text/xml"
        | "text/plain"
        | "application/json" => Some(Bucket::Text),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_still_png_jpeg_and_webp_are_viewable() {
        let webp = |flags: u8| [b"RIFF\x1a\0\0\0WEBPVP8X\x0a\0\0\0".as_slice(), &[flags]].concat();
        for (bytes, expected) in [
            (b"\x89PNG\r\n\x1a\n".to_vec(), Some("image/png")),
            (
                b"\x89PNG\r\n\x1a\n....IHDR....IDAT..acTL".to_vec(),
                Some("image/png"),
            ),
            (b"\x89PNG\r\n\x1a\n....IHDR....acTL....IDAT".to_vec(), None),
            (vec![0xFF, 0xD8, 0xFF, 0xE0], Some("image/jpeg")),
            (b"RIFF\x1a\0\0\0WEBPVP8 ".to_vec(), Some("image/webp")),
            (webp(0x10), Some("image/webp")),
            (webp(0x12), None),
            (b"GIF89a\x01\0\x01\0".to_vec(), None),
            (b"<svg xmlns=\"http://www.w3.org/2000/svg\">".to_vec(), None),
            (b"<html>".to_vec(), None),
        ] {
            assert_eq!(viewable_image_type(&bytes), expected, "{bytes:?}");
        }
    }

    #[test]
    fn header_first_then_magic_bytes() {
        let pdf: &[u8] = b"%PDF-1.7\n%...";
        let png: &[u8] = &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        for (header, bytes, expected) in [
            ("image/jpeg; charset=binary", &[][..], Some(Bucket::Image)),
            ("text/html; charset=utf-8", &[], Some(Bucket::Text)),
            ("audio/mpeg", &[], Some(Bucket::Audio)),
            ("video/mp4", &[], Some(Bucket::Video)),
            // Servers lie about binary blobs; magic bytes correct it.
            ("application/octet-stream", pdf, Some(Bucket::Pdf)),
            ("", png, Some(Bucket::Image)),
            ("application/x-bogus", &[0x00, 0x01], None),
        ] {
            assert_eq!(detect(header, bytes), expected, "{header}");
        }
    }
}
