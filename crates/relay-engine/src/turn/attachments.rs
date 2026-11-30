//! Reading user attachments into message content.
//!
//! One set of rules for every front end: images (detected by magic bytes,
//! falling back to the extension) become image blocks, UTF-8 text files become
//! `--- name ---` text blocks, files over [`MAX_ATTACHMENT_BYTES`] and other
//! binary files are rejected, and a message carries at most
//! [`MAX_ATTACHMENTS`] attachments.

use std::fmt;
use std::path::Path;

use relay_core::{ContentBlock, ImageAttachment};

/// Most attachments one message may carry.
pub const MAX_ATTACHMENTS: usize = 8;

/// Largest attachment file, in bytes.
pub const MAX_ATTACHMENT_BYTES: usize = 2 * 1024 * 1024;

/// Why a file could not be attached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachmentError {
    /// The file could not be read.
    Io(String),
    /// The file has no bytes.
    Empty,
    /// The file is over [`MAX_ATTACHMENT_BYTES`].
    TooLarge,
    /// The file is not an image and not valid UTF-8 text.
    UnsupportedBinary,
    /// The message already has [`MAX_ATTACHMENTS`] attachments.
    TooMany,
    /// A content block that is neither an image nor a text file.
    UnsupportedBlock,
}

impl fmt::Display for AttachmentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => f.write_str(error),
            Self::Empty => f.write_str("empty file"),
            Self::TooLarge => write!(
                f,
                "file too large (max {} MB)",
                MAX_ATTACHMENT_BYTES / (1024 * 1024)
            ),
            Self::UnsupportedBinary => f.write_str("unsupported binary file"),
            Self::TooMany => write!(f, "too many attachments (max {MAX_ATTACHMENTS})"),
            Self::UnsupportedBlock => {
                f.write_str("unsupported attachment (expected image or text)")
            }
        }
    }
}

impl std::error::Error for AttachmentError {}

/// One file ready to go on a user message.
#[derive(Debug, Clone, PartialEq)]
pub enum Attachment {
    /// An image.
    Image(ImageAttachment),
    /// A text file, already framed as `--- name ---\n<contents>`.
    Text {
        /// File name.
        name: String,
        /// Framed text, as sent to the model.
        text: String,
    },
}

impl Attachment {
    /// The file name, when known.
    pub fn name(&self) -> Option<&str> {
        match self {
            Self::Image(image) => image.name.as_deref(),
            Self::Text { name, .. } => Some(name),
        }
    }

    /// Whether this attachment is an image.
    pub fn is_image(&self) -> bool {
        matches!(self, Self::Image(_))
    }

    /// Interpret a content block a client sent as an attachment.
    ///
    /// Images and text blocks are accepted, subject to the same size cap as
    /// files ([`MAX_ATTACHMENT_BYTES`] of decoded image data or text). Text
    /// is kept as sent; a leading `--- name ---` line supplies the name.
    pub fn from_block(block: ContentBlock) -> Result<Self, AttachmentError> {
        match block {
            ContentBlock::Image(image) => {
                if image.data.is_empty() {
                    return Err(AttachmentError::Empty);
                }
                if image.data.len() > MAX_ATTACHMENT_BYTES.div_ceil(3) * 4 {
                    return Err(AttachmentError::TooLarge);
                }
                Ok(Self::Image(image))
            }
            ContentBlock::Text { text } => {
                if text.trim().is_empty() {
                    return Err(AttachmentError::Empty);
                }
                if text.len() > MAX_ATTACHMENT_BYTES {
                    return Err(AttachmentError::TooLarge);
                }
                let name = text
                    .lines()
                    .next()
                    .and_then(|line| line.strip_prefix("--- "))
                    .and_then(|line| line.strip_suffix(" ---"))
                    .filter(|name| !name.is_empty())
                    .unwrap_or("attachment")
                    .to_owned();
                Ok(Self::Text { name, text })
            }
            _ => Err(AttachmentError::UnsupportedBlock),
        }
    }

    /// The content block for a user message.
    pub fn into_block(self) -> ContentBlock {
        match self {
            Self::Image(image) => ContentBlock::image(image),
            Self::Text { text, .. } => ContentBlock::text(text),
        }
    }
}

/// Read one file as an attachment.
pub fn read_attachment(path: &Path) -> Result<Attachment, AttachmentError> {
    let bytes = std::fs::read(path).map_err(|error| AttachmentError::Io(error.to_string()))?;
    if bytes.is_empty() {
        return Err(AttachmentError::Empty);
    }
    if bytes.len() > MAX_ATTACHMENT_BYTES {
        return Err(AttachmentError::TooLarge);
    }
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .map(str::to_owned)
        .unwrap_or_else(|| "attachment".to_owned());
    if let Some(media_type) = detect_image_media_type(&bytes, path) {
        return Ok(Attachment::Image(ImageAttachment::from_bytes(
            media_type,
            &bytes,
            Some(name),
        )));
    }
    match String::from_utf8(bytes) {
        Ok(text) => Ok(Attachment::Text {
            text: format!("--- {name} ---\n{text}"),
            name,
        }),
        Err(_) => Err(AttachmentError::UnsupportedBinary),
    }
}

/// Detect an image's media type from its magic bytes, falling back to the
/// file extension. `None` means "not a recognized image".
pub fn detect_image_media_type(bytes: &[u8], path: &Path) -> Option<String> {
    if bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47]) {
        return Some("image/png".to_owned());
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg".to_owned());
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif".to_owned());
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp".to_owned());
    }
    match path
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| value.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => Some("image/png".to_owned()),
        Some("jpg") | Some("jpeg") => Some("image/jpeg".to_owned()),
        Some("gif") => Some("image/gif".to_owned()),
        Some("webp") => Some("image/webp".to_owned()),
        _ => None,
    }
}

/// Interpret the blocks a client sent as attachments, enforcing
/// [`MAX_ATTACHMENTS`] and the per-attachment size cap.
pub fn attachments_from_blocks(
    blocks: impl IntoIterator<Item = ContentBlock>,
) -> Result<Vec<Attachment>, AttachmentError> {
    let mut pending = PendingAttachments::new();
    for block in blocks {
        pending.push(Attachment::from_block(block)?)?;
    }
    Ok(pending.take())
}

/// Attachments waiting to go on the next user message. Enforces
/// [`MAX_ATTACHMENTS`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PendingAttachments {
    items: Vec<Attachment>,
}

impl PendingAttachments {
    /// An empty list.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of attachments.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Whether there are none.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Whether another attachment can be added.
    pub fn has_room(&self) -> bool {
        self.items.len() < MAX_ATTACHMENTS
    }

    /// The attachments, oldest first.
    pub fn items(&self) -> &[Attachment] {
        &self.items
    }

    /// Add an already-read attachment.
    pub fn push(&mut self, attachment: Attachment) -> Result<(), AttachmentError> {
        if !self.has_room() {
            return Err(AttachmentError::TooMany);
        }
        self.items.push(attachment);
        Ok(())
    }

    /// Read and add a file. The cap is checked first, so a full list never
    /// reads the file.
    pub fn add_path(&mut self, path: &Path) -> Result<(), AttachmentError> {
        if !self.has_room() {
            return Err(AttachmentError::TooMany);
        }
        self.push(read_attachment(path)?)
    }

    /// Remove the attachment at `index`, if there is one.
    pub fn remove(&mut self, index: usize) -> Option<Attachment> {
        (index < self.items.len()).then(|| self.items.remove(index))
    }

    /// Take everything, leaving the list empty.
    pub fn take(&mut self) -> Vec<Attachment> {
        std::mem::take(&mut self.items)
    }
}

/// Content blocks for a user message: the prompt text (when not blank)
/// followed by every attachment, images and text files alike.
pub fn user_blocks(
    prompt: &str,
    attachments: impl IntoIterator<Item = Attachment>,
) -> Vec<ContentBlock> {
    let mut blocks = Vec::new();
    if !prompt.trim().is_empty() {
        blocks.push(ContentBlock::text(prompt));
    }
    blocks.extend(attachments.into_iter().map(Attachment::into_block));
    blocks
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    fn write(dir: &tempfile::TempDir, name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).expect("write");
        path
    }

    fn media_type(attachment: Attachment) -> String {
        match attachment {
            Attachment::Image(image) => image.media_type,
            other => panic!("expected image, got {other:?}"),
        }
    }

    #[test]
    fn detects_images_by_magic_bytes_even_with_a_wrong_extension() {
        let dir = tempfile::tempdir().expect("dir");
        let mut webp = b"RIFF\x00\x00\x00\x00WEBPVP8 ".to_vec();
        webp.extend_from_slice(&[0; 8]);
        let cases: [(&str, Vec<u8>, &str); 4] = [
            ("a.dat", vec![0x89, b'P', b'N', b'G', 1, 2], "image/png"),
            ("b.dat", vec![0xFF, 0xD8, 0xFF, 0xE0, 1], "image/jpeg"),
            ("c.dat", b"GIF89a\x01\x00".to_vec(), "image/gif"),
            ("d.dat", webp, "image/webp"),
        ];
        for (name, bytes, expected) in cases {
            let attachment = read_attachment(&write(&dir, name, &bytes)).expect("image");
            assert!(attachment.is_image());
            assert_eq!(attachment.name(), Some(name));
            assert_eq!(media_type(attachment), expected);
        }
        let gif87 = read_attachment(&write(&dir, "e.dat", b"GIF87a\x01\x00")).expect("gif87");
        assert_eq!(media_type(gif87), "image/gif");
    }

    #[test]
    fn falls_back_to_the_extension_for_images() {
        let png = detect_image_media_type(b"nope", Path::new("x.PNG"));
        assert_eq!(png.as_deref(), Some("image/png"));
        let jpeg = detect_image_media_type(b"nope", Path::new("x.jpeg"));
        assert_eq!(jpeg.as_deref(), Some("image/jpeg"));
        assert_eq!(detect_image_media_type(b"nope", Path::new("x.txt")), None);
    }

    #[test]
    fn text_files_become_framed_text_blocks() {
        let dir = tempfile::tempdir().expect("dir");
        let attachment = read_attachment(&write(&dir, "notes.txt", b"hello\nworld")).expect("text");
        assert!(!attachment.is_image());
        assert_eq!(attachment.name(), Some("notes.txt"));
        assert_eq!(
            attachment.into_block(),
            ContentBlock::text("--- notes.txt ---\nhello\nworld")
        );
    }

    #[test]
    fn rejects_empty_oversized_binary_and_missing_files() {
        let dir = tempfile::tempdir().expect("dir");
        assert_eq!(
            read_attachment(&write(&dir, "empty.txt", b"")),
            Err(AttachmentError::Empty)
        );
        let big = vec![b'a'; MAX_ATTACHMENT_BYTES + 1];
        let error = read_attachment(&write(&dir, "big.txt", &big)).expect_err("too large");
        assert_eq!(error, AttachmentError::TooLarge);
        assert_eq!(error.to_string(), "file too large (max 2 MB)");
        let exact = vec![b'a'; MAX_ATTACHMENT_BYTES];
        assert!(read_attachment(&write(&dir, "exact.txt", &exact)).is_ok());
        let error =
            read_attachment(&write(&dir, "bin.dat", &[0xC3, 0x28, 0x00, 0xFF])).expect_err("bin");
        assert_eq!(error, AttachmentError::UnsupportedBinary);
        assert_eq!(error.to_string(), "unsupported binary file");
        let missing = read_attachment(&dir.path().join("missing.txt")).expect_err("missing");
        assert!(matches!(missing, AttachmentError::Io(_)));
    }

    #[test]
    fn pending_list_enforces_the_cap_without_reading() {
        let dir = tempfile::tempdir().expect("dir");
        let path = write(&dir, "a.txt", b"x");
        let mut pending = PendingAttachments::new();
        for _ in 0..MAX_ATTACHMENTS {
            pending.add_path(&path).expect("room");
        }
        assert_eq!(pending.len(), MAX_ATTACHMENTS);
        assert!(!pending.has_room());
        // A full list refuses before touching the file, so even a missing
        // path reports the cap.
        let error = pending
            .add_path(&dir.path().join("missing.txt"))
            .expect_err("full");
        assert_eq!(error, AttachmentError::TooMany);
        assert_eq!(error.to_string(), "too many attachments (max 8)");
        assert_eq!(
            pending.push(Attachment::Text {
                name: "n".into(),
                text: "t".into()
            }),
            Err(AttachmentError::TooMany)
        );
        assert!(pending.remove(0).is_some());
        assert!(pending.remove(99).is_none());
        assert!(pending.has_room());
        assert_eq!(pending.take().len(), MAX_ATTACHMENTS - 1);
        assert!(pending.is_empty());
    }

    #[test]
    fn user_blocks_keep_images_and_text_in_order() {
        let dir = tempfile::tempdir().expect("dir");
        let png = read_attachment(&write(&dir, "p.png", &[0x89, b'P', b'N', b'G', 0])).unwrap();
        let text = read_attachment(&write(&dir, "t.txt", b"body")).unwrap();
        let blocks = user_blocks("look", [png, text]);
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0].as_text(), Some("look"));
        assert!(blocks[1].as_image().is_some());
        assert_eq!(blocks[2].as_text(), Some("--- t.txt ---\nbody"));
    }

    #[test]
    fn blank_prompt_adds_no_text_block() {
        let text = Attachment::Text {
            name: "t.txt".into(),
            text: "--- t.txt ---\nx".into(),
        };
        let blocks = user_blocks("   \n", [text]);
        assert_eq!(blocks.len(), 1);
        assert!(user_blocks("", []).is_empty());
    }

    #[test]
    fn client_blocks_become_attachments_with_the_same_caps() {
        let image = ContentBlock::image(ImageAttachment::from_bytes("image/png", b"png", None));
        let text = ContentBlock::text("--- notes.md ---\nhi");
        let list = attachments_from_blocks([image, text]).expect("ok");
        assert_eq!(list.len(), 2);
        assert!(list[0].is_image());
        assert_eq!(list[1].name(), Some("notes.md"));
        assert_eq!(
            Attachment::from_block(ContentBlock::text("plain"))
                .unwrap()
                .name(),
            Some("attachment")
        );

        let too_many = (0..=MAX_ATTACHMENTS).map(|_| ContentBlock::text("x"));
        assert_eq!(
            attachments_from_blocks(too_many),
            Err(AttachmentError::TooMany)
        );
        assert_eq!(
            Attachment::from_block(ContentBlock::text("  ")),
            Err(AttachmentError::Empty)
        );
        let big = ContentBlock::text("a".repeat(MAX_ATTACHMENT_BYTES + 1));
        assert_eq!(Attachment::from_block(big), Err(AttachmentError::TooLarge));
        let big_image = ContentBlock::image(ImageAttachment::from_bytes(
            "image/png",
            &vec![0u8; MAX_ATTACHMENT_BYTES + 3],
            None,
        ));
        assert_eq!(
            Attachment::from_block(big_image),
            Err(AttachmentError::TooLarge)
        );
        let call = ContentBlock::ToolResult {
            id: "1".into(),
            output: "o".into(),
            is_error: false,
        };
        assert_eq!(
            Attachment::from_block(call),
            Err(AttachmentError::UnsupportedBlock)
        );
    }
}
