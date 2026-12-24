//! Checks an uploaded profile photo and drops its metadata, without decoding it.

/// Largest upload, in bytes.
pub const MAX_PHOTO_BYTES: usize = 512 * 1024;
/// Longest side, in pixels.
pub const MAX_PHOTO_SIDE: u32 = 512;

/// A square photo without EXIF, XMP or comments, ready to store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Photo {
    pub bytes: Vec<u8>,
    pub content_type: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PhotoError {
    #[error("the photo must be WebP or JPEG")]
    Format,
    #[error("the photo is damaged")]
    Damaged,
    #[error("the photo must not move")]
    Animated,
    #[error("the photo must be square, at most {MAX_PHOTO_SIDE} pixels a side")]
    Size,
}

impl Photo {
    /// The type comes from the bytes, never from what the client says.
    pub fn parse(bytes: &[u8]) -> Result<Self, PhotoError> {
        if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
            return Ok(Self {
                bytes: clean_jpeg(bytes)?,
                content_type: "image/jpeg",
            });
        }
        if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
            return Ok(Self {
                bytes: clean_webp(bytes)?,
                content_type: "image/webp",
            });
        }
        Err(PhotoError::Format)
    }
}

fn check_size(width: u32, height: u32) -> Result<(), PhotoError> {
    if width == height && (1..=MAX_PHOTO_SIDE).contains(&width) {
        Ok(())
    } else {
        Err(PhotoError::Size)
    }
}

const JPEG_END: u8 = 0xD9;
const JPEG_SCAN: u8 = 0xDA;

/// Copies the segments a decoder needs; whatever follows the image is left out.
fn clean_jpeg(bytes: &[u8]) -> Result<Vec<u8>, PhotoError> {
    let mut out = vec![0xFF, 0xD8];
    let mut at = 2;
    let mut sized = false;
    loop {
        let (marker, start) = jpeg_marker(bytes, at)?;
        if marker == JPEG_END {
            out.extend([0xFF, JPEG_END]);
            return sized.then_some(out).ok_or(PhotoError::Damaged);
        }
        let body = jpeg_body(bytes, start)?;
        at = start + 2 + body.len();
        // Start of frame; C4, C8 and CC are other segments.
        if matches!(marker, 0xC0..=0xCF) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
            check_frame(body)?;
            sized = true;
        }
        if let Some(kept) = kept_jpeg_body(marker, body) {
            let length = u16::try_from(kept.len() + 2).map_err(|_| PhotoError::Damaged)?;
            out.extend([0xFF, marker]);
            out.extend(length.to_be_bytes());
            out.extend(kept);
        }
        if marker == JPEG_SCAN {
            let data = scan_length(&bytes[at..]).ok_or(PhotoError::Damaged)?;
            out.extend(&bytes[at..at + data]);
            at += data;
        }
    }
}

/// The marker at `at` and where its segment starts.
fn jpeg_marker(bytes: &[u8], mut at: usize) -> Result<(u8, usize), PhotoError> {
    if bytes.get(at) != Some(&0xFF) {
        return Err(PhotoError::Damaged);
    }
    // Any number of 0xFF fill bytes may come before a marker.
    while bytes.get(at + 1) == Some(&0xFF) {
        at += 1;
    }
    match bytes.get(at + 1) {
        // These have no segment and no place between segments.
        None | Some(0x00..=0xBF | 0xD0..=0xD8) => Err(PhotoError::Damaged),
        Some(marker) => Ok((*marker, at + 2)),
    }
}

/// The segment at `start` without its length.
fn jpeg_body(bytes: &[u8], start: usize) -> Result<&[u8], PhotoError> {
    bytes
        .get(start..start + 2)
        .map(|b| usize::from(u16::from_be_bytes([b[0], b[1]])))
        .filter(|length| *length >= 2)
        .and_then(|length| bytes.get(start + 2..start + length))
        .ok_or(PhotoError::Damaged)
}

fn check_frame(body: &[u8]) -> Result<(), PhotoError> {
    let [_, h1, h2, w1, w2, ..] = *body else {
        return Err(PhotoError::Damaged);
    };
    check_size(
        u16::from_be_bytes([w1, w2]).into(),
        u16::from_be_bytes([h1, h2]).into(),
    )
}

/// What a decoder needs of a segment; nothing for metadata and unknown ones.
fn kept_jpeg_body(marker: u8, body: &[u8]) -> Option<Vec<u8>> {
    /// JFIF up to its thumbnail, whose width and height come last.
    const JFIF_LEN: usize = 14;
    match marker {
        // Frames, Huffman and quantization tables, scans, restart interval.
        0xC8 => None,
        0xC0..=0xCF | JPEG_SCAN | 0xDB | 0xDD => Some(body.to_vec()),
        // JFIF and Adobe say how to read the colors, APP2 may hold the ICC profile.
        0xE0 if body.starts_with(b"JFIF\0") => {
            let mut head = body.get(..JFIF_LEN)?.to_vec();
            head[JFIF_LEN - 2..].fill(0);
            Some(head)
        }
        0xE2 if body.starts_with(b"ICC_PROFILE\0") => Some(body.to_vec()),
        0xEE if body.starts_with(b"Adobe") => Some(body.to_vec()),
        _ => None,
    }
}

/// Length of the compressed data up to the next marker that is not a restart.
fn scan_length(data: &[u8]) -> Option<usize> {
    data.windows(2)
        .position(|w| w[0] == 0xFF && !matches!(w[1], 0x00 | 0xD0..=0xD7 | 0xFF))
}

fn clean_webp(bytes: &[u8]) -> Result<Vec<u8>, PhotoError> {
    /// Alpha and ICC profile, the flags whose chunks are kept.
    const KEPT_FLAGS: u8 = 0x10 | 0x20;
    let mut chunks = Vec::with_capacity(bytes.len());
    let mut at = 12;
    let mut sized = false;
    while at < bytes.len() {
        let header = bytes.get(at..at + 8).ok_or(PhotoError::Damaged)?;
        let name = &header[..4];
        let length = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
        let length = usize::try_from(length).map_err(|_| PhotoError::Damaged)?;
        let body = (at + 8)
            .checked_add(length)
            .and_then(|end| bytes.get(at + 8..end))
            .ok_or(PhotoError::Damaged)?;
        let mut body = body.to_vec();
        let keep = match name {
            b"VP8X" => {
                let [flags, _, _, _, w1, w2, w3, h1, h2, h3] = body[..] else {
                    return Err(PhotoError::Damaged);
                };
                check_size(
                    u32::from_le_bytes([w1, w2, w3, 0]) + 1,
                    u32::from_le_bytes([h1, h2, h3, 0]) + 1,
                )?;
                body[0] = flags & KEPT_FLAGS;
                true
            }
            b"VP8 " => {
                let Some([0x9D, 0x01, 0x2A, w1, w2, h1, h2]) = body.get(3..10) else {
                    return Err(PhotoError::Damaged);
                };
                // The two high bits are a scaling hint.
                check_size(
                    u32::from(u16::from_le_bytes([*w1, *w2]) & 0x3FFF),
                    u32::from(u16::from_le_bytes([*h1, *h2]) & 0x3FFF),
                )?;
                sized = true;
                true
            }
            b"VP8L" => {
                let Some([0x2F, b1, b2, b3, b4]) = body.get(..5) else {
                    return Err(PhotoError::Damaged);
                };
                let bits = u32::from_le_bytes([*b1, *b2, *b3, *b4]);
                check_size((bits & 0x3FFF) + 1, ((bits >> 14) & 0x3FFF) + 1)?;
                sized = true;
                true
            }
            b"ANIM" | b"ANMF" => return Err(PhotoError::Animated),
            b"ALPH" | b"ICCP" => true,
            _ => false,
        };
        // Chunks are padded to an even length.
        at += 8 + length + length % 2;
        if at > bytes.len() {
            return Err(PhotoError::Damaged);
        }
        if keep {
            chunks.extend(header);
            chunks.extend(&body);
            chunks.resize(chunks.len() + length % 2, 0);
        }
    }
    if !sized {
        return Err(PhotoError::Damaged);
    }
    let size = u32::try_from(chunks.len() + 4).map_err(|_| PhotoError::Damaged)?;
    let mut out = Vec::with_capacity(chunks.len() + 12);
    out.extend(b"RIFF");
    out.extend(size.to_le_bytes());
    out.extend(b"WEBP");
    out.extend(chunks);
    Ok(out)
}

#[cfg(any(test, feature = "testing"))]
pub mod samples {
    //! Header-only images: enough for the checks, not for a decoder.

    fn segment(marker: u8, body: &[u8]) -> Vec<u8> {
        let mut s = vec![0xFF, marker];
        s.extend(u16::try_from(body.len() + 2).unwrap_or(2).to_be_bytes());
        s.extend(body);
        s
    }

    /// A progressive JPEG as WebKit writes it, with EXIF, a comment between
    /// its scans and bytes after its end.
    pub fn jpeg(width: u16, height: u16) -> Vec<u8> {
        let mut frame = vec![8];
        frame.extend(height.to_be_bytes());
        frame.extend(width.to_be_bytes());
        frame.push(3);
        [
            vec![0xFF, 0xD8],
            segment(0xE0, b"JFIF\0\x01\x01\0\0\x01\0\x01\x01\x01THUMB-SECRET"),
            segment(0xE1, b"Exif\0\0GPS-SECRET"),
            segment(0xE2, b"ICC_PROFILE\0p"),
            segment(0xF0, b"UNKNOWN-SECRET"),
            segment(0xC2, &frame),
            segment(0xDA, b"\x01"),
            vec![0x11, 0xFF, 0x00, 0x22, 0xFF, 0xD0, 0x33],
            segment(0xFE, b"COMMENT-SECRET"),
            segment(0xDA, b"\x02"),
            vec![0x44, 0xFF, 0xD9],
            b"TRAILER-SECRET".to_vec(),
        ]
        .concat()
    }

    fn chunk(name: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut c = name.to_vec();
        c.extend(u32::try_from(body.len()).unwrap_or(0).to_le_bytes());
        c.extend(body);
        c.resize(c.len() + body.len() % 2, 0);
        c
    }

    fn riff(chunks: &[Vec<u8>]) -> Vec<u8> {
        let body = chunks.concat();
        let mut out = b"RIFF".to_vec();
        out.extend(u32::try_from(body.len() + 4).unwrap_or(0).to_le_bytes());
        out.extend(b"WEBP");
        out.extend(body);
        out
    }

    fn vp8x(flags: u8, side: u16) -> Vec<u8> {
        let [lo, hi] = (side - 1).to_le_bytes();
        chunk(b"VP8X", &[flags, 0, 0, 0, lo, hi, 0, lo, hi, 0])
    }

    fn vp8(width: u16, height: u16) -> Vec<u8> {
        let mut body = vec![0, 0, 0, 0x9D, 0x01, 0x2A];
        body.extend(width.to_le_bytes());
        body.extend(height.to_le_bytes());
        body.push(7);
        chunk(b"VP8 ", &body)
    }

    /// The simple form a canvas writes.
    pub fn webp(width: u16, height: u16) -> Vec<u8> {
        riff(&[vp8(width, height)])
    }

    /// The extended form with EXIF and XMP.
    pub fn webp_with_metadata(side: u16) -> Vec<u8> {
        riff(&[
            vp8x(0x3C, side),
            chunk(b"ICCP", b"p"),
            vp8(side, side),
            chunk(b"EXIF", b"GPS-SECRET"),
            chunk(b"XMP ", b"XMP-SECRET"),
        ])
    }

    pub fn lossless_webp(side: u16) -> Vec<u8> {
        let side = u32::from(side - 1);
        let mut body = vec![0x2F];
        body.extend((side | side << 14).to_le_bytes());
        riff(&[chunk(b"VP8L", &body)])
    }

    pub fn animated_webp(side: u16) -> Vec<u8> {
        riff(&[vp8x(0x02, side), chunk(b"ANIM", &[0; 6])])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has(bytes: &[u8], text: &[u8]) -> bool {
        bytes.windows(text.len()).any(|w| w == text)
    }

    #[test]
    fn a_jpeg_keeps_its_scans_and_loses_its_metadata() {
        let photo = Photo::parse(&samples::jpeg(512, 512)).unwrap();
        assert_eq!(photo.content_type, "image/jpeg");
        for gone in [&b"Exif"[..], b"SECRET"] {
            assert!(!has(&photo.bytes, gone));
        }
        for kept in [
            &b"\xFF\xE0\0\x10JFIF\0\x01\x01\0\0\x01\0\x01\0\0\xFF"[..],
            b"ICC_PROFILE",
            &[0x11, 0xFF, 0x00, 0x22, 0xFF, 0xD0, 0x33, 0xFF, 0xDA],
        ] {
            assert!(has(&photo.bytes, kept));
        }
        assert!(photo.bytes.ends_with(&[0x44, 0xFF, 0xD9]));
        assert_eq!(Photo::parse(&photo.bytes).unwrap(), photo);
    }

    #[test]
    fn a_webp_loses_its_metadata_and_the_flags_for_it() {
        let photo = Photo::parse(&samples::webp_with_metadata(256)).unwrap();
        assert_eq!(photo.content_type, "image/webp");
        assert!(!has(&photo.bytes, b"SECRET"));
        assert_eq!(photo.bytes[20], 0x30);
        let size = u32::from_le_bytes(photo.bytes[4..8].try_into().unwrap());
        assert_eq!(size as usize, photo.bytes.len() - 8);
        assert_eq!(Photo::parse(&photo.bytes).unwrap(), photo);

        for simple in [samples::webp(512, 512), samples::lossless_webp(512)] {
            assert_eq!(Photo::parse(&simple).unwrap().bytes, simple);
        }
    }

    #[test]
    fn only_a_small_square_still_photo_passes() {
        let cases = [
            (samples::jpeg(512, 256), PhotoError::Size),
            (samples::jpeg(513, 513), PhotoError::Size),
            (samples::webp(512, 511), PhotoError::Size),
            (samples::webp(0, 0), PhotoError::Size),
            (samples::lossless_webp(1024), PhotoError::Size),
            (samples::animated_webp(256), PhotoError::Animated),
            (b"\x89PNG\r\n\x1a\n".to_vec(), PhotoError::Format),
            (Vec::new(), PhotoError::Format),
            (b"RIFF\0\0\0\0WEBP".to_vec(), PhotoError::Damaged),
            (vec![0xFF, 0xD8, 0xFF, 0xD9], PhotoError::Damaged),
            (vec![0xFF, 0xD8, 0xFF, 0x01, 0, 2], PhotoError::Damaged),
        ];
        for (bytes, expected) in cases {
            assert_eq!(Photo::parse(&bytes), Err(expected));
        }
    }

    #[test]
    fn a_cut_photo_is_refused_without_a_panic() {
        for whole in [
            samples::jpeg(512, 512),
            samples::webp_with_metadata(256),
            samples::lossless_webp(512),
        ] {
            let clean = Photo::parse(&whole).unwrap().bytes;
            for end in 0..clean.len() {
                assert!(Photo::parse(&clean[..end]).is_err(), "cut at {end}");
            }
        }
    }
}
