//! `@file` argument expansion for the initial prompt, ported from
//! `cli/file-processor.ts` (`processFileArguments`): each argument becomes
//! either a `<file name>` text block or a base64 image attachment.
//!
//! The image path is the `utils/mime.ts` sniff (magic bytes, never the
//! extension) plus the same 4.5MB inline limit TS enforces on the base64
//! payload. TS resizes oversized images through its Photon converter; this
//! build has no resize engine, so an oversized image under the auto-resize
//! setting falls back to the converter-unavailable text TS emits
//! (`[Image omitted: ...]`) instead of attaching an unusable payload. With
//! auto-resize off, TS attaches the raw payload regardless of size, and so
//! does this path.

use std::fmt::Write as _;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

use uh_agent::types::ImageContent;

/// TS `DEFAULT_MAX_BYTES`: 4.5MB of base64 payload, headroom below the
/// provider's 5MB limit.
const DEFAULT_MAX_BYTES: usize = 4_500_000;

/// Aggregate budget for one `@file` expansion: the embedded payload summed
/// across every argument (text bytes, plus base64 image bytes) never
/// exceeds this, however many files are named. A single file at or below
/// the budget keeps the exact per-file behavior above; past it, embedding
/// stops with the same truncation note the per-file cap emits.
const AGGREGATE_MAX_BYTES: usize = DEFAULT_MAX_BYTES;

/// The expanded first prompt: @file text blocks joined into one string,
/// plus the image attachments.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ProcessedFiles {
    pub text: String,
    pub images: Vec<ImageContent>,
}

/// A file-argument failure: the exact stderr line TS prints before
/// `process.exit(1)`.
#[derive(Debug, Clone, PartialEq)]
pub struct FileProcessingError {
    pub message: String,
}

/// The `@file` failure line for an underlying I/O error: a missing file
/// keeps the TS `File not found` wording; every other cause (permission,
/// a directory, a vanished parent) is named instead of discarded.
fn file_processing_error(resolved: &str, error: &std::io::Error) -> FileProcessingError {
    if error.kind() == std::io::ErrorKind::NotFound {
        FileProcessingError {
            message: format!("Error: File not found: {resolved}"),
        }
    } else {
        FileProcessingError {
            message: format!("Error: Could not read file {resolved}: {error}"),
        }
    }
}

/// Expand the `@file` arguments (TS `processFileArguments`): every
/// argument resolves against the cwd (with the TS macOS filename
/// variants), a missing file fails the run, an empty file is skipped, an
/// image attaches as base64, and anything else embeds as a `<file name>`
/// text block.
pub fn process_file_arguments(
    file_args: &[String],
    cwd: &Path,
    auto_resize_images: bool,
) -> Result<ProcessedFiles, FileProcessingError> {
    let mut processed = ProcessedFiles::default();
    let mut embedded_bytes: usize = 0;
    for file_arg in file_args {
        let resolved = uh_core::resolve_read_path(file_arg, &cwd.to_string_lossy());
        let absolute_path = PathBuf::from(&resolved);
        // One open serves the stat, the image sniff, and the text read:
        // the handle's own metadata replaces the path stat + reopen.
        let mut file = std::fs::File::open(&absolute_path)
            .map_err(|error| file_processing_error(&resolved, &error))?;
        let metadata_len = file
            .metadata()
            .map_err(|error| file_processing_error(&resolved, &error))?
            .len();
        if metadata_len == 0 {
            continue;
        }
        // Under auto-resize an oversized image is omitted, never attached:
        // cap the read itself at the largest raw payload whose base64 fits
        // the inline limit (+1 byte to detect overflow), so a huge image
        // is never pulled whole into RAM just to be dropped. With
        // auto-resize off the raw payload attaches regardless of size, so
        // the read stays unbounded on that arm.
        let image_cap = auto_resize_images.then(|| (DEFAULT_MAX_BYTES / 4) * 3);
        match crate::image_load::load_image_from_file_capped(&mut file, image_cap) {
            // An image: attach the payload (the same sniff the paste path
            // uses), with the auto-resize setting gating the size limit.
            Ok(crate::image_load::ImageLoadOutcome::Image(image)) => {
                if auto_resize_images && image.data.len() > DEFAULT_MAX_BYTES {
                    let _ = writeln!(
                    processed.text,
                    "<file name=\"{resolved}\">[Image omitted: could not be resized below the inline image size limit.]</file>"
                );
                    continue;
                }
                if auto_resize_images
                    && embedded_bytes + image.data.len() > AGGREGATE_MAX_BYTES
                {
                    let _ = writeln!(
                    processed.text,
                    "<file name=\"{resolved}\">[Image omitted: aggregate @file size limit reached.]</file>"
                );
                    continue;
                }
                embedded_bytes += image.data.len();
                processed.images.push(ImageContent {
                    data: image.data,
                    mime_type: image.mime_type,
                    rest: uh_types::JsonMap::new(),
                });
                let _ = writeln!(processed.text, "<file name=\"{resolved}\"></file>");
            }
            // Not an image: embed the content in a file block. Node's
            // utf-8 read decodes invalid sequences lossily (U+FFFD), so
            // binary non-image files embed instead of failing the run.
            Ok(crate::image_load::ImageLoadOutcome::OversizedImage) => {
                let _ = writeln!(
                    processed.text,
                    "<file name=\"{resolved}\">[Image omitted: could not be resized below the inline image size limit.]</file>"
                );
                continue;
            }
            Ok(crate::image_load::ImageLoadOutcome::NotImage) => {
                // Bounded read: a multi-GB non-image `@file` must not be
                // pulled whole into RAM (the old `std::fs::read` OOMed).
                // Read at most the per-file cap and at most what remains of
                // the aggregate budget, and note the truncation, keeping
                // this expansion O(cap) instead of O(file size).
                let read_limit = DEFAULT_MAX_BYTES
                    .min(AGGREGATE_MAX_BYTES.saturating_sub(embedded_bytes));
                // The sniff read a prefix of this same handle; rewind it
                // instead of reopening the path for the text arm.
                file.seek(SeekFrom::Start(0))
                    .map_err(|error| file_processing_error(&resolved, &error))?;
                let mut bytes = Vec::new();
                file.take(read_limit as u64)
                    .read_to_end(&mut bytes)
                    .map_err(|error| file_processing_error(&resolved, &error))?;
                let content = String::from_utf8_lossy(&bytes);
                embedded_bytes += content.len();
                let _ = writeln!(
                    processed.text,
                    "<file name=\"{resolved}\">\n{content}\n</file>"
                );
                if metadata_len > read_limit as u64 {
                    let _ = writeln!(
                        processed.text,
                        "[File truncated: {resolved} exceeds {read_limit} bytes; showing the first {read_limit} bytes.]"
                    );
                }
            }
            Err(error) => {
                return Err(file_processing_error(&resolved, &error));
            }
        }
    }
    // The expansion's shape only: how many files landed and the total
    // payload size, never the text itself.
    let total_bytes = processed.text.len()
        + processed
            .images
            .iter()
            .map(|image| image.data.len())
            .sum::<usize>();
    tracing::debug!(
        target: "harness.cli",
        event = "cli_files",
        count = file_args.len(),
        images = processed.images.len(),
        total_bytes,
    );
    Ok(processed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().to_path_buf();
        (dir, path)
    }

    #[test]
    fn text_files_embed_in_file_blocks() {
        let (_guard, dir) = temp_dir();
        let file = dir.join("notes.md");
        std::fs::write(&file, "the content").expect("write fixture");
        let processed = process_file_arguments(&[file.to_string_lossy().to_string()], &dir, true)
            .expect("process");
        assert_eq!(processed.images, Vec::new());
        assert_eq!(
            processed.text,
            format!(
                "<file name=\"{}\">\nthe content\n</file>\n",
                file.to_string_lossy()
            )
        );
    }

    #[test]
    fn relative_paths_resolve_against_the_cwd() {
        let (_guard, dir) = temp_dir();
        std::fs::write(dir.join("a.txt"), "relative").expect("write fixture");
        let processed =
            process_file_arguments(&["a.txt".to_string()], &dir, true).expect("process");
        assert!(processed.text.contains("relative"));
        assert!(processed.text.contains(&format!(
            "<file name=\"{}\">",
            dir.join("a.txt").to_string_lossy()
        )));
    }

    #[test]
    fn missing_file_fails_with_the_ts_error() {
        let (_guard, dir) = temp_dir();
        let missing = dir.join("nope.txt").to_string_lossy().to_string();
        let error = process_file_arguments(std::slice::from_ref(&missing), &dir, true).unwrap_err();
        assert_eq!(error.message, format!("Error: File not found: {missing}"));
    }

    #[test]
    fn empty_files_are_skipped() {
        let (_guard, dir) = temp_dir();
        let file = dir.join("empty.txt");
        std::fs::write(&file, "").expect("write fixture");
        let processed = process_file_arguments(&[file.to_string_lossy().to_string()], &dir, true)
            .expect("process");
        assert_eq!(processed, ProcessedFiles::default());
    }

    #[test]
    fn images_attach_as_base64_content() {
        let (_guard, dir) = temp_dir();
        // A minimal 1x1 PNG (the magic prefix the sniffer matches).
        let png: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D,
        ];
        let file = dir.join("pixel.png");
        std::fs::write(&file, png).expect("write fixture");
        let processed = process_file_arguments(&[file.to_string_lossy().to_string()], &dir, true)
            .expect("process");
        assert_eq!(processed.images.len(), 1);
        assert_eq!(processed.images[0].mime_type, "image/png");
        assert!(processed.text.contains(&format!(
            "<file name=\"{}\"></file>",
            file.to_string_lossy()
        )));
    }

    #[test]
    fn oversized_images_under_auto_resize_get_the_omitted_note() {
        let (_guard, dir) = temp_dir();
        // A PNG-magic payload whose base64 exceeds the 4.5MB limit.
        let mut png = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        png.extend(std::iter::repeat_n(0u8, 4_000_000));
        let file = dir.join("huge.png");
        std::fs::write(&file, &png).expect("write fixture");
        let processed = process_file_arguments(&[file.to_string_lossy().to_string()], &dir, true)
            .expect("process");
        assert_eq!(processed.images, Vec::new());
        assert!(processed
            .text
            .contains("[Image omitted: could not be resized below the inline image size limit.]"));
    }

    #[test]
    fn non_utf8_files_embed_lossily() {
        let (_guard, dir) = temp_dir();
        let file = dir.join("blob.bin");
        std::fs::write(&file, [0xff, 0xfe, b'x']).expect("write fixture");
        let processed = process_file_arguments(&[file.to_string_lossy().to_string()], &dir, true)
            .expect("process");
        assert!(processed.text.contains('x'));
        assert!(processed.text.contains('\u{fffd}'));
        assert_eq!(processed.images, Vec::new());
    }

    #[test]
    fn auto_resize_off_attaches_the_raw_payload() {
        let (_guard, dir) = temp_dir();
        let mut png = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        png.extend(std::iter::repeat_n(0u8, 4_000_000));
        let file = dir.join("huge.png");
        std::fs::write(&file, &png).expect("write fixture");
        let processed = process_file_arguments(&[file.to_string_lossy().to_string()], &dir, false)
            .expect("process");
        assert_eq!(processed.images.len(), 1);
    }
}
