//! The prompt's image admissibility check: the live `images.*` settings read
//! against the prompt's blocks (they act on the next prompt, like the other
//! live settings).

use super::super::AcpModeState;

/// The base64 payload an image may carry under `images.autoResize`: the
/// CLI's `@file` limit, under the providers' 5 MB.
const MAX_IMAGE_BASE64_BYTES: usize = 4_500_000;

/// Why the prompt's images cannot go, under the image settings read now
/// (they act on the next prompt, like the other live settings):
/// `images.blockImages` refuses them all; under `images.autoResize` an
/// image past the limit is refused, the agent having nothing to shrink it
/// with (the client shrinks it first).
pub(crate) fn image_refusal(
    mode: &AcpModeState,
    images: &[super::super::types::ImageBlock],
) -> Option<String> {
    if images.is_empty() {
        return None;
    }
    let settings = uh_core::settings::SettingsManager::create(
        mode.actual_cwd.as_path(),
        mode.agent_dir.as_path(),
    );
    if settings.get_block_images() {
        return Some(
            "Images are blocked: turn off \"Block images\" in the settings to send them."
                .to_string(),
        );
    }
    let largest = images.iter().map(|image| image.data.len()).max()?;
    if settings.get_image_auto_resize() && largest > MAX_IMAGE_BASE64_BYTES {
        return Some(format!(
            "An image is {:.1} MB once encoded, over the {:.1} MB limit: shrink it, or turn off \"Shrink large images\" in the settings to send it as it is.",
            megabytes(largest),
            megabytes(MAX_IMAGE_BASE64_BYTES)
        ));
    }
    None
}

#[allow(clippy::cast_precision_loss)]
fn megabytes(bytes: usize) -> f64 {
    bytes as f64 / 1_000_000.0
}
