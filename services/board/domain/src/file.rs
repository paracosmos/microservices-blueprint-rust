//! Uploaded files: accepted types, size limit and display names.

/// Largest accepted file, in bytes (10 MB).
pub const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;

/// Leading bytes that are enough to tell every accepted type apart.
pub const SIGNATURE_LENGTH: usize = 12;

const MAX_NAME_CHARS: usize = 255;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FileError {
    #[error("unsupported media type")]
    Unsupported,
    #[error("file is larger than 10 MB")]
    TooLarge,
    #[error("size must be positive")]
    EmptySize,
    #[error("size differs from the presign")]
    SizeMismatch,
}

/// File types board accepts, recognized by their leading bytes, never by the
/// client's Content-Type or name (OWASP File Upload Cheat Sheet).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileType {
    Png,
    Jpeg,
    Gif,
    Webp,
    Pdf,
}

impl FileType {
    pub const ALL: [FileType; 5] = [Self::Png, Self::Jpeg, Self::Gif, Self::Webp, Self::Pdf];

    pub fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::Webp => "image/webp",
            Self::Pdf => "application/pdf",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::Gif => "gif",
            Self::Webp => "webp",
            Self::Pdf => "pdf",
        }
    }

    fn matches(self, b: &[u8]) -> bool {
        match self {
            Self::Png => b.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]),
            Self::Jpeg => b.starts_with(&[0xFF, 0xD8, 0xFF]),
            Self::Gif => b.starts_with(b"GIF8"),
            Self::Webp => b.starts_with(b"RIFF") && b.get(8..12) == Some(b"WEBP".as_slice()),
            Self::Pdf => b.starts_with(b"%PDF-"),
        }
    }

    /// The type the content really has.
    pub fn detect(content: &[u8]) -> Result<Self, FileError> {
        Self::ALL
            .into_iter()
            .find(|t| t.matches(content))
            .ok_or(FileError::Unsupported)
    }

    /// The accepted type a Content-Type names, parameters and case ignored.
    pub fn declared(content_type: &str) -> Result<Self, FileError> {
        let mime = content_type.split(';').next().unwrap_or("").trim();
        Self::ALL
            .into_iter()
            .find(|t| t.mime().eq_ignore_ascii_case(mime))
            .ok_or(FileError::Unsupported)
    }
}

/// A size a client declares for an upload.
pub fn check_size(size: u64) -> Result<(), FileError> {
    match size {
        0 => Err(FileError::EmptySize),
        s if s > MAX_FILE_BYTES => Err(FileError::TooLarge),
        _ => Ok(()),
    }
}

/// The client's name, kept for display only: path parts, control and
/// bidirectional format characters dropped, at most 255 characters.
pub fn display_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let name: String = base
        .chars()
        .filter(|c| !c.is_control() && !is_format(*c))
        .take(MAX_NAME_CHARS)
        .collect();
    if name.trim().is_empty() {
        "file".to_string()
    } else {
        name
    }
}

// Unicode general category Cf (format characters), which can reorder or hide text.
fn is_format(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{0600}'..='\u{0605}'
            | '\u{061C}'
            | '\u{06DD}'
            | '\u{070F}'
            | '\u{0890}'..='\u{0891}'
            | '\u{08E2}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{110BD}'
            | '\u{110CD}'
            | '\u{13430}'..='\u{1343F}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0001}'
            | '\u{E0020}'..='\u{E007F}'
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileStatus {
    /// Signed, not confirmed yet.
    Pending,
    Active,
}

impl FileStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "PENDING",
            Self::Active => "ACTIVE",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredFile {
    pub id: String,
    pub owner_id: String,
    pub storage_key: String,
    /// The storage adapter's name, recorded for operators.
    pub storage: String,
    pub file_name: String,
    pub mime_type: String,
    pub size: u64,
    pub status: FileStatus,
    pub created_at_ms: i64,
}

impl StoredFile {
    pub fn is_owned_by(&self, user_id: &str) -> bool {
        self.owner_id == user_id
    }
}

/// The storage key: the server's id and the detected type only.
pub fn storage_key(id: &str, t: FileType) -> String {
    format!("files/{id}.{}", t.extension())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_come_from_the_leading_bytes() {
        assert_eq!(
            FileType::detect(b"\x89PNG\r\n\x1a\n0000"),
            Ok(FileType::Png)
        );
        assert_eq!(FileType::detect(b"RIFF0000WEBP"), Ok(FileType::Webp));
        assert_eq!(FileType::detect(b"%PDF-1.7"), Ok(FileType::Pdf));
        assert_eq!(FileType::detect(b"\xff\xd8\xff"), Ok(FileType::Jpeg));
        assert_eq!(FileType::detect(b"GIF89a"), Ok(FileType::Gif));
        assert_eq!(FileType::detect(b"<html>"), Err(FileError::Unsupported));
        assert_eq!(
            FileType::detect(b"RIFF0000WAVE"),
            Err(FileError::Unsupported)
        );
    }

    #[test]
    fn a_declared_type_ignores_case_and_parameters() {
        assert_eq!(FileType::declared("Image/PNG; x=1"), Ok(FileType::Png));
        assert_eq!(FileType::declared("text/html"), Err(FileError::Unsupported));
    }

    #[test]
    fn sizes_are_positive_and_at_most_10_mb() {
        assert_eq!(check_size(0), Err(FileError::EmptySize));
        assert_eq!(check_size(MAX_FILE_BYTES), Ok(()));
        assert_eq!(check_size(MAX_FILE_BYTES + 1), Err(FileError::TooLarge));
    }

    #[test]
    fn display_names_lose_paths_and_format_characters() {
        assert_eq!(display_name("../../evil.html"), "evil.html");
        assert_eq!(display_name("C:\\x\\a.png"), "a.png");
        assert_eq!(display_name("invoice\u{202E}fdp.exe"), "invoicefdp.exe");
        assert_eq!(display_name("a\u{E0041}\u{061C}b.png"), "ab.png");
        assert_eq!(display_name("/"), "file");
        assert_eq!(display_name(&"\u{1F600}".repeat(300)).chars().count(), 255);
    }
}
